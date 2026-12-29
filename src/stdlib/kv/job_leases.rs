//! Durable job ownership. Ready removal, primary state, lease and due index
//! share one transaction; expiry never makes executing work replayable.
use super::*;
use crate::stdlib::jobs::outcome::StoreCall;
use conditional::{wait, wait_now, Snapshot};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

mod admission;
pub(crate) mod batch;
mod dispatch;
pub(crate) mod format;
pub(crate) use admission::admit;

pub(crate) mod rate;
mod slots;
pub(crate) use slots::{acquire_slot, release_slot, Slot};

type R<T> = redis::RedisResult<T>;
const DUE: &str = "jobs:lease_due";
const DUE_PREFIX: &str = "jobs:lease_due:";
pub(super) const READY: &str = "jobs:ready";
const READY_INITIALIZED: &str = "jobs:ready:initialized";
const READY_MIGRATION_LOCK: &str = "jobs:ready:migration_lock";
const READY_MIGRATION_TTL: Duration = Duration::from_secs(5);
// A v1 set has the global order but no queue projections. Rebuild it
// under the existing migration lock before trusting scoped lookups.
const READY_SENTINEL: &str = "__ntnt_ready_by_queue_v2__";
/// Ready-index members read per claim attempt, and how many all-stale
/// windows one claim may prune before giving up (bounds work per claim).
const CLAIM_WINDOW: usize = 32;
const MAX_STALE_BATCHES_PER_CLAIM: usize = 32;
const MAX_RECOVERY: usize = 256;
static REDIS_TRANSACTION_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) mod reconciliation;
pub(crate) mod resolution;
pub(crate) mod status;

pub(super) fn is_pending_key(key: &str) -> bool {
    key.starts_with("jobs:pending:") && !key.ends_with(":__type")
}

pub(super) fn add_ready(tx: &mut redis::Pipeline, key: &str) {
    if is_pending_key(key) {
        tx.cmd("ZADD").arg(READY).arg(0).arg(key).ignore();
    }
}

pub(super) fn remove_ready(tx: &mut redis::Pipeline, key: &str) {
    if is_pending_key(key) {
        tx.cmd("ZREM").arg(READY).arg(key).ignore();
    }
}

/// Reject a corrupted ready index before queueing writes. The index is NOT
/// watched: every transaction only adds or removes its own member, claims
/// prune stale members, and fencing on the shared key made every worker
/// process conflict with every other one (#228). Ownership is fenced by the
/// per-job keys each transaction watches instead.
pub(super) fn check_ready_index_type(conn: &mut RedisSocket) -> R<()> {
    let kind: String = redis::cmd("TYPE").arg(READY).query(conn)?;
    if kind != "none" && kind != "zset" {
        return Err(redis::RedisError::from((
            redis::ErrorKind::TypeError,
            "job ready index has the wrong Redis type",
        )));
    }
    Ok(())
}

fn ready_index_initialized(conn: &mut RedisSocket) -> R<bool> {
    // One round trip on the per-claim fast path. The script avoids ZSCORE's
    // WRONGTYPE error so a wrong type reports as TypeError, as before.
    let (exists, kind, sentinel): (bool, String, bool) = redis::Script::new(
        r#"
            local exists = redis.call('EXISTS', KEYS[1])
            local kind = redis.call('TYPE', KEYS[2])
            if type(kind) == 'table' then kind = kind['ok'] end
            local sentinel = 0
            if kind == 'zset' and redis.call('ZSCORE', KEYS[2], ARGV[1]) then sentinel = 1 end
            return {exists, kind, sentinel}
        "#,
    )
    .key(READY_INITIALIZED)
    .key(READY)
    .arg(READY_SENTINEL)
    .invoke(conn)?;
    if !exists {
        return Ok(false);
    }
    if kind != "none" && kind != "zset" {
        return Err(redis::RedisError::from((
            redis::ErrorKind::TypeError,
            "job ready index has the wrong Redis type",
        )));
    }
    if sentinel {
        return Ok(true);
    }
    redis::cmd("DEL").arg(READY_INITIALIZED).query::<()>(conn)?;
    Ok(false)
}

pub(super) fn ensure_ready_index(conn: &mut RedisSocket) -> R<()> {
    migrate_ready(|build| build.step(conn))
}

enum Progress {
    Wait,
    More,
    Done,
}

struct ReadyBuild {
    token: String,
    lock_ms: u64,
    deadline: std::time::Instant,
    cursor: Option<u64>,
    keys: Vec<String>,
    sizes: Vec<usize>,
    start: usize,
}

// Workers sometimes share the control-plane connection. Borrow it for
// only one bounded chunk; never hold its mutex across an election wait.
fn migrate_ready<E>(
    mut step: impl FnMut(&mut ReadyBuild) -> std::result::Result<Progress, E>,
) -> std::result::Result<(), E> {
    let ttl = READY_MIGRATION_TTL;
    #[cfg(test)]
    let ttl = conditional::timing::external_limit(ttl);
    let mut build = ReadyBuild {
        token: uuid::Uuid::new_v4().to_string(),
        lock_ms: ttl.as_millis() as u64,
        deadline: wait_now() + Duration::from_secs(30),
        cursor: None,
        keys: vec![],
        sizes: vec![],
        start: 0,
    };
    loop {
        match step(&mut build)? {
            Progress::Done => return Ok(()),
            Progress::Wait => wait(Duration::from_millis(25)),
            Progress::More => (),
        }
    }
}

impl ReadyBuild {
    fn step(&mut self, conn: &mut RedisSocket) -> R<Progress> {
        if self.cursor.is_none() {
            if ready_index_initialized(conn)? {
                return Ok(Progress::Done);
            }
            if wait_now() >= self.deadline {
                return Err(redis::RedisError::from((
                    redis::ErrorKind::ResponseError,
                    "READY_INDEX_BUSY migration did not finish within 30 seconds",
                )));
            }
            let acquired: Option<String> = redis::cmd("SET")
                .arg(READY_MIGRATION_LOCK)
                .arg(&self.token)
                .arg("NX")
                .arg("PX")
                .arg(self.lock_ms)
                .query(conn)?;
            if acquired.is_none() {
                return Ok(Progress::Wait);
            }
            self.cursor = Some(0);
        }
        let result = self.advance(conn);
        if matches!(result, Ok(Progress::Done)) || result.as_ref().is_err_and(|e| !e.is_io_error())
        {
            // Cleanup is best effort; an abandoned election expires by TTL.
            let _ = redis::Script::new(
                r#"
                if redis.call('GET', KEYS[1]) == ARGV[1] then
                    return redis.call('DEL', KEYS[1])
                end
                return 0
            "#,
            )
            .key(READY_MIGRATION_LOCK)
            .arg(&self.token)
            .invoke::<i32>(conn);
        }
        result
    }

    fn advance(&mut self, conn: &mut RedisSocket) -> R<Progress> {
        let token = self.token.as_str();
        let lock_ms = self.lock_ms;
        let renew_lock = |conn: &mut RedisSocket| -> R<()> {
            // The election avoids duplicate scans. It is not a guard on
            // a job: every backfill commit compares its own pending/primary
            // pair. An oversized read may outlast the election, so reacquire
            // a vacant slot instead of restarting on the same record forever.
            let renewed: i32 = redis::Script::new(
                r#"
                local owner = redis.call('GET', KEYS[1])
                if owner and owner ~= ARGV[1] then return 0 end
                redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
                return 1
            "#,
            )
            .key(READY_MIGRATION_LOCK)
            .arg(token)
            .arg(lock_ms)
            .invoke(conn)?;
            if renewed == 0 {
                return Err(redis::RedisError::from((
                    redis::ErrorKind::ResponseError,
                    "READY_INDEX_BUSY migration lock was lost",
                )));
            }
            Ok(())
        };
        if self.start == self.keys.len() {
            renew_lock(conn)?;
            let (next, mut batch): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(self.cursor.ok_or_else(|| err(()))?)
                .arg("MATCH")
                .arg("jobs:pending:*")
                .arg("COUNT")
                .arg(256)
                .query(conn)?;
            batch.retain(|key| is_pending_key(key));
            self.cursor = Some(next);
            self.keys = batch;
            self.start = 0;
            if !self.keys.is_empty() {
                let add_live = redis::Script::new(
                    r#"
                local kind = redis.call('TYPE', KEYS[1])
                if type(kind) == 'table' then kind = kind['ok'] end
                if kind ~= 'none' and kind ~= 'zset' then
                    return redis.error_reply('WRONGTYPE job ready index must be a sorted set')
                end
                local sizes = {}
                for i = 1, #ARGV do
                    local id = redis.pcall('GET', ARGV[i])
                    if type(id) == 'table' and id.err then
                        if not string.match(id.err, '^WRONGTYPE') then return id end
                        -- Isolate this pointer in the guarded reader below.
                        id = false
                    end
                    sizes[i] = 0
                    if id then
                        redis.call('ZADD', KEYS[1], 0, ARGV[i])
                        -- Existing ACLs need not grant STRLEN. If unavailable,
                        -- size the chunk conservatively at a single record.
                        local size = redis.pcall('STRLEN', 'jobs:data:' .. id)
                        sizes[i] = type(size) == 'number' and size or 1048577
                    end
                end
                return sizes
            "#,
                );
                let mut invocation = add_live.prepare_invoke();
                invocation.key(READY);
                for key in &self.keys {
                    invocation.arg(key);
                }
                self.sizes = invocation.invoke(conn)?;
            }
        }
        if self.start < self.keys.len() {
            self.start += dispatch::redis_chunk(
                conn,
                &self.keys[self.start..],
                &self.sizes[self.start..],
                renew_lock,
            )?;
        }
        if self.start < self.keys.len() || self.cursor != Some(0) {
            return Ok(Progress::More);
        }
        renew_lock(conn)?;
        let published: i32 = redis::Script::new(
            r#"
                if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
                redis.call('ZADD', KEYS[2], 0, ARGV[2])
                redis.call('SET', KEYS[3], '1')
                return 1
            "#,
        )
        .key(READY_MIGRATION_LOCK)
        .key(READY)
        .key(READY_INITIALIZED)
        .arg(token)
        .arg(READY_SENTINEL)
        .invoke(conn)?;
        if published == 0 {
            return Err(redis::RedisError::from((
                redis::ErrorKind::ResponseError,
                "READY_INDEX_BUSY migration lock was lost",
            )));
        }
        Ok(Progress::Done)
    }
}

/// Live ready jobs a contended claim chooses between. Uncontended claims take
/// the oldest job (FIFO). After losing a race, every slot in every process
/// would otherwise retarget the same next-oldest job and lose again (#228), so
/// retries pick at random among the oldest few jobs of the head priority.
/// Priority stays strict; only start order among already-contended jobs of
/// one priority loosens, and those jobs run concurrently anyway.
const CLAIM_SPREAD: usize = 32;
/// While this process has lost a claim race recently, spread first attempts
/// too; other processes are evidently claiming from the same head.
const CLAIM_CONTENTION_WINDOW_MS: i64 = 1_000;
static LAST_CLAIM_CONTENTION_MS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(i64::MIN / 2);

// Within a priority, numeric keys order immediate work; s-prefixed keys
// carry a not-before timestamp. Compare the two heads, not the whole queue.
// The worker also checks scheduled_at for unmarked pre-upgrade jobs.
fn sqlite_ready_candidate(
    conn: &Connection,
    floor: &str,
    ceiling: &str,
    expires_after: i64,
    cutoff: &str,
) -> R<Option<String>> {
    let mut query = conn
        .prepare_cached(
            "SELECT key FROM _kv WHERE key LIKE 'jobs:pending:%' AND key>=? AND key<=?
             AND (expires_at IS NULL OR expires_at>?) ORDER BY key LIMIT 1",
        )
        .map_err(err)?;
    let mut first = |lower: &str, upper: &str| -> R<Option<String>> {
        query
            .query_row(params![lower, upper, expires_after], |r| r.get(0))
            .optional()
            .map_err(err)
    };
    let mut lower = std::borrow::Cow::Borrowed(floor);
    loop {
        let key = first(&lower, ceiling)?;
        let Some(ref candidate) = key else {
            return Ok(None);
        };
        let Some((priority, rest)) = candidate
            .strip_prefix("jobs:pending:")
            .and_then(|s| s.split_once(':'))
        else {
            return Ok(key);
        };
        if priority.len() != 2 || !priority.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(key);
        }
        if let Some(scheduled) = rest.strip_prefix('s') {
            if scheduled.split_once(':').is_none_or(|(ts, _)| ts <= cutoff) {
                return Ok(key);
            }
        } else {
            // A fast writer's enqueue time does not delay immediate work.
            // Only prefer a scheduled job if it is both due and older.
            let prefix = format!("jobs:pending:{priority}:s");
            let last = format!("{prefix}{cutoff};").min(format!("{prefix}{rest}"));
            return Ok(first(&prefix, ceiling.min(&last))?.or(key));
        }
        // ';' immediately follows ':' in the byte ordering used by both stores.
        lower = std::borrow::Cow::Owned(format!("jobs:pending:{priority};"));
    }
}

fn ready_candidate(
    conn: &mut RedisSocket,
    floor: &str,
    ceiling: &str,
    spread: usize,
    cutoff: &str,
) -> R<Option<String>> {
    const RETRY: &str = "__ntnt_ready_retry__";
    let script = redis::Script::new(
        r#"
            -- Seek past whole future priorities inside one round trip. Compare
            -- padded strings: nanosecond timestamps lose precision as Lua numbers.
            local lower, cutoff = ARGV[1], ARGV[7]
            local candidates, band, scheduled
            while true do
                candidates = redis.call('ZRANGEBYLEX', KEYS[1], lower, ARGV[2], 'LIMIT', 0, ARGV[6])
                if #candidates == 0 then return {} end
                local ts
                band, ts = string.match(candidates[1], '^(jobs:pending:%d%d):([^:]*):')
                if not band then break end
                scheduled = string.sub(ts, 1, 1) == 's'
                if not scheduled then
                    -- Numeric keys are always candidates, even when the
                    -- writer's clock is fast. Merge in older due schedules.
                    local prefix = band .. ':s'
                    local last = '[' .. prefix .. cutoff .. ';'
                    local ordered = '[' .. prefix .. string.sub(candidates[1], #band + 2)
                    if ordered < last then last = ordered end
                    if ARGV[2] < last then last = ARGV[2] end
                    local due = redis.call('ZRANGEBYLEX', KEYS[1], '[' .. prefix, last, 'LIMIT', 0, ARGV[6])
                    if #due > 0 then candidates, scheduled = due, true end
                    break
                end
                if string.sub(ts, 2) <= cutoff then break end
                lower = '[' .. band .. ';'
            end
            -- Neither the contention spread nor the stale-member fallback may
            -- select a future key. Keep the old single-key path for legacy keys.
            if tonumber(ARGV[4]) == 1 and redis.call('EXISTS', candidates[1]) == 1 then
                return {candidates[1]}
            end
            local width = 1
            if band then
                for i = 2, #candidates do
                    local priority, ts = string.match(candidates[i], '^(jobs:pending:%d%d):([^:]*):')
                    if priority ~= band or (string.sub(ts, 1, 1) == 's') ~= scheduled then break end
                    if scheduled and string.sub(ts, 2) > cutoff then break end
                    width = i
                end
            end
            local spread = math.min(width, tonumber(ARGV[4]))
            if spread > 1 then
                local pick = candidates[(tonumber(ARGV[5]) % spread) + 1]
                if redis.call('EXISTS', pick) == 1 then return {pick} end
                redis.call('ZREM', KEYS[1], pick)
            end
            for i = 1, width do
                local key = candidates[i]
                if redis.call('EXISTS', key) == 1 then
                    -- A stale immediate head bounded the schedule lookup too
                    -- early. Compare both heads again before taking its successor.
                    if i > 1 and not scheduled then return {ARGV[3]} end
                    return {key}
                end
                redis.call('ZREM', KEYS[1], key)
            end
            -- A stale scheduled head may have hidden immediate work.
            return {ARGV[3]}
        "#,
    );
    for _ in 0..MAX_STALE_BATCHES_PER_CLAIM {
        let result: Vec<String> = script
            .key(READY)
            .arg(format!("[{floor}"))
            .arg(format!("[{ceiling}"))
            .arg(RETRY)
            .arg(spread.max(1))
            .arg(rand::random::<u32>())
            .arg(CLAIM_WINDOW)
            .arg(cutoff)
            .invoke(conn)?;
        match result.first().map(String::as_str) {
            Some(RETRY) => continue,
            candidate => return Ok(candidate.map(str::to_owned)),
        }
    }
    Ok(None)
}

pub(crate) struct Claim {
    pub snapshot: Snapshot,
    pub data: HashMap<String, Value>,
    pub id: String,
    pub token: String,
    pub deadline_ms: i64,
    pub observed_now_ms: i64,
    pub sent: std::time::Instant,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Lease {
    pub owner: String,
    pub token: String,
    pub phase: String,
    pub deadline_ms: i64,
    pub pending_key: String,
    pub ready_status: String,
}
#[derive(Default, Debug)]
pub(crate) struct RecoveryCounts {
    pub requeued: usize,
    pub unknown: usize,
    pub more_due: bool,
}
fn err<E>(_: E) -> redis::RedisError {
    redis::RedisError::from((
        redis::ErrorKind::ResponseError,
        "job lease storage operation failed",
    ))
}
fn lease_key(id: &str) -> String {
    format!("jobs:lease:{id}")
}
fn auth_key(id: &str) -> String {
    format!("jobs:lease_auth:{id}")
}
fn data_key(id: &str) -> String {
    format!("jobs:data:{id}")
}
/// Per-job keys a transition may read, so they can be fetched together.
fn job_keys(id: &str, pending: Option<&str>) -> Vec<String> {
    let mut keys = Vec::with_capacity(7);
    if let Some(pending) = pending {
        keys.extend([pending.to_owned(), format!("{pending}:__type")]);
    }
    let (data, lease) = (data_key(id), lease_key(id));
    keys.extend([
        format!("{data}:__type"),
        data,
        format!("{lease}:__type"),
        lease,
        auth_key(id),
    ]);
    keys
}
fn due_key(id: &str, lease: &Lease) -> String {
    format!("{DUE_PREFIX}{:020}:{id}:{}", lease.deadline_ms, lease.token)
}
fn text<'a>(data: &'a HashMap<String, Value>, key: &str) -> Option<&'a str> {
    match data.get(key) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}
fn set_text(data: &mut HashMap<String, Value>, key: &str, value: &str) {
    data.insert(key.into(), Value::String(value.into()));
}
pub(crate) fn millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
fn deadline(now: i64, duration: i64) -> R<i64> {
    if duration <= 0 {
        return Err(err(()));
    }
    now.checked_add(duration).ok_or_else(|| err(()))
}

/// Redis commit script. Reads happen before it without WATCH; the script
/// then applies every buffered write only if (1) each guarded key still holds
/// exactly the value that was read, (2) each shared index still has a usable
/// type, and (3) the caller's ACL permits every write. All three checks finish
/// before the first write, so a conflict, a corrupt index or a denied command
/// leaves every key unchanged. The shebang makes Redis reject the whole script
/// up front under OOM or on a read-only replica instead of partway through.
/// Script time is frozen at start, so an authorization key that expired after
/// it was read no longer matches its guard: expiry fences a delayed commit.
/// Requires Redis 7.0+ or Valkey 7.2+ (`redis.acl_check_cmd`).
///
/// ARGV: guard count, then (key, present 0/1, value) per guard; index count,
/// then index keys (must be none or zset); write count, ACL-only count,
/// then each command's argument count and arguments (writes first).
/// Returns 1 when committed and 0 when a guard no longer matches (retry).
static COMMIT: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
    redis::Script::new(
        r#"#!lua
local a, i = ARGV, 1
local function nxt() local v = a[i]; i = i + 1; return v end
for _ = 1, tonumber(nxt()) do
    local key, present, value = nxt(), nxt(), nxt()
    local current = redis.call('GET', key)
    if present == '1' then
        if current ~= value then return 0 end
    elseif current then
        return 0
    end
end
for _ = 1, tonumber(nxt()) do
    local key = nxt()
    local kind = redis.call('TYPE', key)
    if type(kind) == 'table' then kind = kind['ok'] end
    if kind ~= 'none' and kind ~= 'zset' then
        return redis.error_reply('WRONGTYPE job index ' .. key .. ' has the wrong Redis type')
    end
end
local writes, count, checks = {}, tonumber(nxt()), tonumber(nxt())
for w = 1, count + checks do
    local n, command = tonumber(nxt()), {}
    for j = 1, n do command[j] = nxt() end
    if not redis.acl_check_cmd(unpack(command)) then
        return redis.error_reply('NOPERM job state command denied: ' .. command[1])
    end
    if w <= count then writes[w] = command end
end
for _, command in ipairs(writes) do redis.call(unpack(command)) end
return 1
"#,
    )
});

/// All Redis writes are buffered until validation completes. Every per-job
/// key read (primary, lease, authorization, pending) becomes a guard that the
/// commit script re-checks; the shared ready/due indexes are type-checked but
/// never guarded, so unrelated jobs never conflict (#228).
struct Store<'a> {
    sql: Option<&'a Connection>,
    expiry_clock: ExpiryClock,
    redis: Option<&'a mut RedisSocket>,
    writes: redis::Pipeline,
    acl_only: redis::Pipeline,
    index_checked: bool,
    ready_checked: bool,
    /// Raw values read this transaction (key -> value), and the order they
    /// were first read in; each becomes a commit guard.
    cache: HashMap<String, Option<String>>,
    guards: Vec<String>,
    /// Shared indexes whose type the commit must validate.
    type_checks: Vec<&'static str>,
    now_ms: Option<i64>,
    /// Run the commit script even with no writes, so a receipt still
    /// validates its guards (expiry, a changed snapshot) at commit time.
    fence: bool,
}
// A Redis conflict replans the guarded writes, never the input identities. A lost
// commit reply must not turn a later absence into permission to republish.
fn guarded_write<T>(
    handle: &Value,
    mut plan: impl FnMut(&mut Store<'_>) -> R<T>,
    uncertain: &mut bool,
) -> Result<T> {
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let db = get_sqlite_kv(handle)?;
            let mut db = db.lock().map_err(conditional::error)?;
            let clock = db.clock;
            let tx = db
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(conditional::error)?;
            let result = plan(&mut Store::sql(&tx, clock)).map_err(conditional::error)?;
            tx.commit().map_err(conditional::error)?;
            Ok(result)
        }
        KVBackend::Redis => conditional::redis_call(handle, |conn| {
            let mut store = Store::redis(conn);
            let result = plan(&mut store)?;
            store.commit_tracking(uncertain)?;
            Ok(result)
        }),
    }
}

impl<'a> Store<'a> {
    fn new(sql: Option<&'a Connection>, redis: Option<&'a mut RedisSocket>) -> Self {
        Self {
            sql,
            expiry_clock: ExpiryClock::default(),
            redis,
            writes: redis::pipe(),
            acl_only: redis::pipe(),
            index_checked: false,
            ready_checked: false,
            cache: HashMap::new(),
            guards: Vec::new(),
            type_checks: Vec::new(),
            now_ms: None,
            fence: false,
        }
    }
    fn sql(conn: &'a Connection, expiry_clock: ExpiryClock) -> Self {
        Self {
            expiry_clock,
            ..Self::new(Some(conn), None)
        }
    }
    fn redis(conn: &'a mut RedisSocket) -> Self {
        Self::new(None, Some(conn))
    }
    /// Read any uncached keys (and optionally the server clock, sampled after
    /// them) in one round trip. GET, not MGET: MGET returns nil for a
    /// wrong-type key, which would make a corrupted lease or primary record
    /// read as absent; a GET error fails the whole pipeline.
    fn prefetch(&mut self, keys: &[String], time: bool) -> R<()> {
        let Some(conn) = self.redis.as_deref_mut() else {
            return Ok(());
        };
        let mut missing: Vec<&String> = Vec::new();
        for key in keys {
            if !self.cache.contains_key(key) && !missing.contains(&key) {
                missing.push(key);
            }
        }
        let time = time && self.now_ms.is_none();
        if missing.is_empty() && !time {
            return Ok(());
        }
        let mut pipe = redis::pipe();
        for key in &missing {
            pipe.cmd("GET").arg(key.as_str());
        }
        if time {
            pipe.cmd("TIME");
        }
        let mut values: Vec<redis::Value> = conn.read_pipeline(&pipe)?;
        if time {
            let (sec, micros): (i64, i64) =
                redis::from_redis_value(&values.pop().ok_or_else(|| err(()))?)?;
            self.now_ms = Some(
                sec.checked_mul(1000)
                    .and_then(|s| s.checked_add(micros / 1000))
                    .ok_or_else(|| err(()))?,
            );
        }
        for (key, value) in missing.into_iter().zip(values) {
            let value: Option<String> = redis::from_redis_value(&value)?;
            self.guards.push(key.clone());
            self.cache.insert(key.clone(), value);
        }
        Ok(())
    }
    fn raw(&mut self, key: &str) -> R<Option<String>> {
        self.prefetch(&[key.to_owned()], false)?;
        Ok(self.cache.get(key).cloned().flatten())
    }
    /// Server time for Redis (cached per transaction: the commit's guards,
    /// not this sample, fence expiry), local time for SQLite.
    fn now(&mut self) -> R<i64> {
        if self.redis.is_some() {
            self.prefetch(&[], true)?;
            #[cfg(test)]
            if let Ok(now) = tests::REDIS_MS.try_with(|ms| *ms) {
                return Ok(now);
            }
            self.now_ms.ok_or_else(|| err(()))
        } else {
            if let Some(now) = self.now_ms {
                return Ok(now);
            }
            #[cfg(test)]
            if let Some(seconds) = self.expiry_clock.fixed {
                return Ok(seconds * 1000);
            }
            Ok(millis())
        }
    }
    fn snapshot(&self, value: &Value) -> R<Snapshot> {
        if self.sql.is_some() {
            let (raw, kind) = serialize_value(super::JOB_STATE, value).map_err(err)?;
            Ok(Snapshot {
                raw,
                kind: Some(kind),
                redis: false,
            })
        } else {
            Ok(Snapshot {
                raw: serialize_value_envelope(super::JOB_STATE, value).map_err(err)?,
                kind: None,
                redis: true,
            })
        }
    }
    fn due_candidate(
        &mut self,
        floor: &str,
        ceiling: &str,
        cutoff: &str,
        spread: usize,
    ) -> R<Option<String>> {
        if let Some(conn) = self.sql {
            sqlite_ready_candidate(conn, floor, ceiling, self.expiry_clock.now(), cutoff)
        } else {
            ready_candidate(
                self.redis.as_deref_mut().unwrap(),
                floor,
                ceiling,
                spread,
                cutoff,
            )
        }
    }

    fn read(&mut self, key: &str) -> R<Option<Snapshot>> {
        if let Some(conn) = self.sql {
            return conditional::sql_read(conn, key, self.expiry_clock).map_err(err);
        }
        let type_key = format!("{key}:__type");
        self.prefetch(&[key.to_owned(), type_key.clone()], false)?;
        let raw = self.cache.get(key).cloned().flatten();
        let kind = self.cache.get(&type_key).cloned().flatten();
        Ok(raw.map(|raw| Snapshot {
            raw,
            kind,
            redis: true,
        }))
    }
    fn put(&mut self, key: &str, snapshot: &Snapshot) -> R<()> {
        self.put_with_ttl(key, snapshot, None)
    }
    fn put_with_ttl(&mut self, key: &str, snapshot: &Snapshot, ttl: Option<i64>) -> R<()> {
        if let Some(conn) = self.sql {
            conditional::sql_put(conn, self.expiry_clock, key, snapshot, ttl).map_err(err)?;
        } else {
            if is_pending_key(key) {
                self.ready_index()?;
            }
            self.writes.cmd("SET").arg(key).arg(&snapshot.raw);
            if let Some(seconds) = ttl {
                self.writes.arg("EX").arg(seconds);
            }
            self.writes.ignore().del(format!("{key}:__type")).ignore();
            add_ready(&mut self.writes, key);
        }
        Ok(())
    }
    fn delete(&mut self, key: &str) -> R<()> {
        if let Some(conn) = self.sql {
            conn.execute("DELETE FROM _kv WHERE key=?", [key])
                .map_err(err)?;
        } else {
            if is_pending_key(key) {
                self.ready_index()?;
            }
            self.writes
                .cmd("DEL")
                .arg(key)
                .arg(format!("{key}:__type"))
                .ignore();
            remove_ready(&mut self.writes, key);
        }
        Ok(())
    }
    fn lease(&mut self, id: &str) -> R<Option<Lease>> {
        self.read(&lease_key(id))?
            .map(|s| serde_json::from_value(value_to_json(&s.value())).map_err(err))
            .transpose()
    }
    fn authorized(&mut self, id: &str, token: &str) -> R<bool> {
        if self.sql.is_some() {
            // SQLite serializes deadline validation and writes in one transaction.
            return Ok(true);
        }
        // The guard makes the commit fail if the key expires before it runs.
        Ok(self.raw(&auth_key(id))?.as_deref() == Some(token))
    }
    /// Each index is type-checked by the commit only when this transaction
    /// writes it, so a corrupt ready index cannot block renewal or recovery.
    /// Neither index is guarded (see check_ready_index_type); recovery
    /// re-validates each due member against the guarded per-job lease.
    fn index(&mut self) -> R<()> {
        if !self.index_checked && self.redis.is_some() {
            self.type_checks.push(DUE);
        }
        self.index_checked = true;
        Ok(())
    }
    fn ready_index(&mut self) -> R<()> {
        if !self.ready_checked && self.redis.is_some() {
            self.type_checks.push(READY);
        }
        self.ready_checked = true;
        Ok(())
    }
    fn remove_due(&mut self, member: &str) -> R<()> {
        self.index()?;
        if self.sql.is_some() {
            self.delete(member)?;
        } else {
            self.writes.cmd("ZREM").arg(DUE).arg(member).ignore();
        }
        Ok(())
    }
    fn save_lease(&mut self, id: &str, lease: &Lease) -> R<()> {
        self.index()?;
        let snapshot = self.snapshot(&json_to_value(serde_json::to_value(lease).map_err(err)?))?;
        self.put(&lease_key(id), &snapshot)?;
        if self.sql.is_some() {
            let snapshot = self.snapshot(&Value::String(id.into()))?;
            self.put(&due_key(id, lease), &snapshot)?;
        } else {
            self.writes
                .cmd("ZADD")
                .arg(DUE)
                .arg(lease.deadline_ms)
                .arg(due_key(id, lease))
                .ignore();
            // No TTL on the index, even if an operator previously set one.
            self.writes.cmd("PERSIST").arg(DUE).ignore();
            // Authorization alone expires. Its commit guard observes expiry,
            // fencing network/queue delays after TIME without losing recovery.
            self.writes
                .cmd("SET")
                .arg(auth_key(id))
                .arg(&lease.token)
                .arg("PXAT")
                .arg(lease.deadline_ms)
                .ignore();
        }
        Ok(())
    }
    fn remove_lease(&mut self, id: &str, lease: &Lease) -> R<()> {
        self.remove_due(&due_key(id, lease))?;
        // The transaction already read this lease. A skipped SQLite delete
        // must not leave a renewable owner after a successful revocation.
        if let Some(conn) = self.sql {
            if conn
                .execute("DELETE FROM _kv WHERE key=?", [lease_key(id)])
                .map_err(err)?
                != 1
            {
                return Err(err(()));
            }
            return Ok(());
        }
        self.writes.cmd("DEL").arg(auth_key(id)).ignore();
        self.delete(&lease_key(id))
    }
    fn due(&mut self, now: i64, limit: usize) -> R<Vec<(String, String)>> {
        self.index()?;
        if let Some(conn) = self.sql {
            let mut stmt = conn
                .prepare("SELECT key,value FROM _kv WHERE key>=? AND key<? ORDER BY key LIMIT ?")
                .map_err(err)?;
            let rows = stmt
                .query_map(
                    params![DUE_PREFIX, format!("{DUE_PREFIX}{now:020};"), limit as i64],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(err)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(err)
        } else {
            let members: Vec<String> = redis::cmd("ZRANGEBYSCORE")
                .arg(DUE)
                .arg("-inf")
                .arg(now)
                .arg("LIMIT")
                .arg(0)
                .arg(limit)
                .query(self.redis.as_deref_mut().unwrap())?;
            members
                .into_iter()
                .map(|member| {
                    let id = member
                        .strip_prefix(DUE_PREFIX)
                        .and_then(|s| s.split_once(':'))
                        .and_then(|(_, s)| s.rsplit_once(':'))
                        .map(|(id, _)| id.to_owned())
                        .ok_or_else(|| err(()))?;
                    Ok((member, id))
                })
                .collect()
        }
    }
    fn commit(&mut self) -> R<()> {
        // Admission and resolution track their own confirmations. Ordinary
        // operator writes (retry, cancel, clear) have no second proof here.
        let mut uncertain = false;
        let result = self.commit_tracking(&mut uncertain);
        if uncertain {
            crate::stdlib::jobs::outcome::control_unconfirmed();
        }
        result
    }

    fn commit_tracking(&mut self, uncertain: &mut bool) -> R<()> {
        if !self.try_commit(uncertain)? {
            return Err(redis::RedisError::from((
                redis::ErrorKind::ResponseError,
                "job state transaction conflicted; retry",
            )));
        }
        Ok(())
    }

    // A definite guard rejection is distinct from losing a commit reply.
    // Some producers must check for a winning owner outside the store lock.
    fn try_commit(&mut self, uncertain: &mut bool) -> R<bool> {
        self.try_commit_if(uncertain, || true)
    }

    fn try_commit_if(&mut self, uncertain: &mut bool, live: impl Fn() -> bool) -> R<bool> {
        let Some(conn) = self.redis.as_deref_mut() else {
            return Ok(true);
        };
        if self.writes.is_empty() && !self.fence {
            return Ok(true);
        }
        let mut commit = redis::cmd("EVALSHA");
        commit.arg(COMMIT.get_hash()).arg(0); // all parameters are ARGV
        commit.arg(self.guards.len());
        for key in &self.guards {
            match self.cache.get(key).cloned().flatten() {
                Some(value) => commit.arg(key).arg(1).arg(value),
                None => commit.arg(key).arg(0).arg(""),
            };
        }
        commit.arg(self.type_checks.len());
        for key in &self.type_checks {
            commit.arg(*key);
        }
        commit.arg(self.writes.len()).arg(self.acl_only.len());
        for cmd in self.writes.cmd_iter().chain(self.acl_only.cmd_iter()) {
            let args: Vec<&[u8]> = cmd
                .args_iter()
                .map(|arg| match arg {
                    redis::Arg::Simple(bytes) => Ok(bytes),
                    redis::Arg::Cursor => Err(err(())),
                })
                .collect::<R<_>>()?;
            commit.arg(args.len());
            for arg in args {
                commit.arg(arg);
            }
        }
        // Script::invoke also reports transport errors from SCRIPT LOAD.
        // Only an executing EVALSHA can publish. Retry solely after a
        // definitive NOSCRIPT, never after losing an execution reply.
        let mut execute = |conn: &mut RedisSocket| {
            if !live() {
                return Err(err(()));
            }
            // A complete prefetch or SCRIPT LOAD can arrive with EOF. No
            // publication was attempted if its socket was already retired.
            if !redis::ConnectionLike::is_open(conn) {
                return Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into());
            }
            let result = commit.query::<redis::Value>(conn).and_then(job_write_bit);
            // A duplicate's read-only fence cannot publish its unused candidate.
            *uncertain =
                !self.writes.is_empty() && result.as_ref().is_err_and(transport::lost_stream);
            result
        };
        match execute(conn) {
            Err(e) if e.kind() == redis::ErrorKind::NoScriptError && live() => {
                COMMIT.prepare_invoke().load(conn)?;
                execute(conn)
            }
            other => other,
        }
    }
}

/// Job state commits need `redis.acl_check_cmd` (Redis 7.0+, Valkey 7.2+).
/// Fail when the job store opens, not with a script error on the first claim.
/// The probe is itself a script, so it needs only the EVAL permission jobs
/// already require (not INFO).
pub(crate) fn require_supported_server(handle: &Value) -> Result<()> {
    if get_backend_type(handle)? != KVBackend::Redis {
        return Ok(());
    }
    let supported: i64 = conditional::redis_call(handle, |conn| {
        redis::cmd("EVAL")
            .arg("return type(redis.acl_check_cmd) == 'function' and 1 or 0")
            .arg(0)
            .query(conn)
    })?;
    if supported == 1 {
        return Ok(());
    }
    Err(IntentError::runtime_error(
        "std/jobs requires Redis 7.0+ or Valkey 7.2+ (the server lacks redis.acl_check_cmd)",
    ))
}

/// Bounded wait for a briefly held process-global lock (never blocks forever,
/// so a re-entrant caller cannot deadlock); times out as `local_busy`.
fn wait_for_lock<T>(lock: &std::sync::Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>> {
    let deadline = std::time::Instant::now() + Duration::from_millis(250);
    loop {
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(error)) => return Err(conditional::error(error)),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Err(conditional::StorageFailure::LocalBusy.intent());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

// Skip the process-wide queue gate, not the connection lock or the commit
// guards. On conflict, rebuild the read set and writes from a fresh snapshot.
fn independent_redis_transaction<T>(
    handle: &Value,
    mut call: impl FnMut(&mut Store<'_>) -> R<T>,
    unavailable: impl FnOnce(IntentError) -> Result<T>,
) -> Result<T> {
    conditional::redis_call_or_busy(
        handle,
        conditional::Guard::Coordination,
        |conn| {
            let mut store = Store::redis(conn);
            let result = call(&mut store)?;
            store.commit()?;
            Ok(result)
        },
        unavailable,
    )
}

/// Redis handle ownership waits are bounded; SQLite restores the original
/// connection busy timeout on every normal/error exit after the transaction.
fn transaction<T>(handle: &Value, call: impl FnMut(&mut Store<'_>) -> R<T>) -> Result<T> {
    transaction_with_guard(handle, conditional::Guard::Coordination, call)
}

fn transaction_with_guard<T>(
    handle: &Value,
    guard: conditional::Guard,
    mut call: impl FnMut(&mut Store<'_>) -> R<T>,
) -> Result<T> {
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let Value::Map(map) = handle else {
                return Err(conditional::error(()));
            };
            let Some(Value::Int(id)) = map.get("_kv_store_id") else {
                return Err(conditional::error(()));
            };
            // The registry map is process-global and held only for lookups,
            // so wait briefly for it. The store lock stays fail-fast (a held
            // connection must not stall workers) but reports labelled
            // contention that callers retry, not a generic storage failure.
            let shared = wait_for_lock(&SQLITE_KV_REGISTRY)?
                .get(&(*id as u64))
                .map(|entry| Arc::clone(&entry.store))
                .ok_or_else(|| conditional::error(()))?;
            let mut guard = match shared.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err(conditional::StorageFailure::LocalBusy.intent())
                }
                Err(error) => return Err(conditional::error(error)),
            };
            let timeout: i64 = guard
                .conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .map_err(conditional::error)?;
            let timeout = u64::try_from(timeout).unwrap_or(0);
            guard
                .conn
                .busy_timeout(Duration::ZERO)
                .map_err(conditional::error)?;
            let sqlite_failure = |error: rusqlite::Error| match error.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    conditional::StorageFailure::Busy.intent()
                }
                _ => conditional::error(error),
            };
            let result: Result<T> = (|| {
                let clock = guard.clock;
                #[cfg(test)]
                tests::observe_begin(&guard.conn);
                let tx = guard
                    .conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sqlite_failure)?;
                let result = call(&mut Store::sql(&tx, clock)).map_err(conditional::error)?;
                tx.commit().map_err(sqlite_failure)?;
                Ok(result)
            })();
            let restored = guard
                .conn
                .busy_timeout(Duration::from_millis(timeout))
                .map_err(conditional::error);
            restored?;
            result
        }
        KVBackend::Redis => {
            // Worker slots own separate connections. Serialize short local
            // transactions so same-process slots do not race each other for
            // the same head-of-queue job; other processes still race, so keep
            // bounded retries. Release the gate before backoff so another
            // slot can claim a job or recover an expired lease.
            const ATTEMPTS: usize = 32;
            for attempt in 0..ATTEMPTS {
                let transaction_guard = REDIS_TRANSACTION_GATE
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let result = conditional::guarded_call(handle, guard, |conn| {
                    let mut store = Store::redis(conn);
                    call(&mut store).and_then(|value| {
                        store.commit()?;
                        Ok(value)
                    })
                });
                drop(transaction_guard);
                match result {
                    Ok(value) => return Ok(value),
                    Err(failure) if failure.retryable() && attempt + 1 < ATTEMPTS => {
                        if failure == conditional::StorageFailure::Conflict {
                            conditional::record_redis_transaction_conflict();
                        }
                        let base_ms = 1u64 << attempt.min(3);
                        let jitter_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|duration| duration.subsec_nanos() as u64 % (base_ms + 1))
                            .unwrap_or(0);
                        wait(Duration::from_millis(base_ms + jitter_ms));
                    }
                    Err(failure) => {
                        if failure == conditional::StorageFailure::Conflict {
                            conditional::record_redis_transaction_conflict();
                        }
                        return Err(failure.intent());
                    }
                }
            }
            unreachable!()
        }
    }
}

/// Remove only the terminal snapshot selected by the history filter. A retry,
/// later death, lease or expiry between selection and commit wins over clear.
pub(crate) fn delete_history(handle: &Value, id: &str, expected: &Snapshot) -> Result<bool> {
    let key = data_key(id);
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let shared = get_sqlite_kv(handle)?;
            let mut db = shared.lock().map_err(conditional::error)?;
            let clock = db.clock;
            let tx = db
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(conditional::error)?;
            let changed = tx
                .execute(
                    "DELETE FROM _kv WHERE key=?1 AND value=?2 AND type=?3
                 AND (expires_at IS NULL OR expires_at>?4)
                 AND NOT EXISTS (SELECT 1 FROM _kv WHERE key=?5)",
                    params![key, expected.raw, expected.kind, clock.now(), lease_key(id)],
                )
                .map_err(conditional::error)?;
            tx.commit().map_err(conditional::error)?;
            Ok(changed == 1)
        }
        KVBackend::Redis => conditional::redis_call(handle, |conn| {
            let mut store = Store::redis(conn);
            store.prefetch(&job_keys(id, None), false)?;
            if store.read(&key)?.as_ref() != Some(expected)
                || store.raw(&lease_key(id))?.is_some()
                || store.raw(&auth_key(id))?.is_some()
            {
                return Ok(false);
            }
            store.delete(&key)?;
            store.commit()?;
            Ok(true)
        }),
    }
}

/// Fence entry to perform or on_failure. This is not a promise about later
/// effects: revocation can still race code after this check.
pub(crate) fn authorize_invocation(
    handle: &Value,
    id: &str,
    owner: &str,
    token: &str,
    active: &Snapshot,
) -> Result<bool> {
    let check = |store: &mut Store<'_>| {
        store.prefetch(&job_keys(id, None), true)?;
        let Some(lease) = store.lease(id)? else {
            return Ok(false);
        };
        if lease.phase != "executing"
            || lease.owner != owner
            || lease.token != token
            || store.read(&data_key(id))?.as_ref() != Some(active)
            || lease.deadline_ms <= store.now()?
            || !store.authorized(id, token)?
        {
            return Ok(false);
        }
        // Even without a write, check the Redis authorization key and the
        // primary together at commit, not in separate preflight reads.
        store.fence = true;
        Ok(true)
    };
    // No selection or queue-wide update. Do not serialize unrelated workers
    // behind a slow Redis check on this handle.
    match get_backend_type(handle)? {
        KVBackend::SQLite => transaction(handle, check),
        KVBackend::Redis => independent_redis_transaction(handle, check, Err),
    }
}

pub(crate) fn get(handle: &Value, id: &str) -> Result<Option<Lease>> {
    transaction_with_guard(handle, conditional::Guard::Caller, |store| store.lease(id))
}
#[cfg(test)]
pub(crate) fn claim(
    handle: &Value,
    floor: &str,
    ceiling: &str,
    worker_id: &str,
    duration_ms: i64,
) -> Result<Option<Claim>> {
    claim_for_queues(handle, floor, ceiling, worker_id, duration_ms, None)
}

pub(crate) fn claim_for_queues(
    handle: &Value,
    floor: &str,
    ceiling: &str,
    worker_id: &str,
    duration_ms: i64,
    queues: Option<&[String]>,
) -> Result<Option<Claim>> {
    if queues.is_some_and(<[String]>::is_empty) {
        return Ok(None);
    }
    let redis = get_backend_type(handle)? == KVBackend::Redis;
    if redis {
        // Release the gate before a cross-process migration wait so other
        // local claims and recovery can still make progress.
        let initialized = {
            let _gate = REDIS_TRANSACTION_GATE
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            conditional::redis_call_or_busy(
                handle,
                conditional::Guard::Coordination,
                ready_index_initialized,
                Err,
            )?
        };
        if !initialized {
            migrate_ready(|build| conditional::redis_call_raw(handle, |conn| build.step(conn)))
                .map_err(conditional::StorageFailure::intent)?;
        }
    }
    // A stale position is repaired in its own guarded commit. Keep looking
    // without sleeping, but yield after a bounded cleanup pass.
    let mut repairs = 0;
    let mut scoped = queues.is_some() && floor != ceiling;
    loop {
        let mut attempts = 0usize;
        let mut retry_scoped = false;
        let mut repaired = false;
        let mut unsupported = None;
        let select = |store: &mut Store<'_>| -> R<Option<Claim>> {
            retry_scoped = false;
            repaired = false;
            if scoped && !redis && !dispatch::sqlite_page(store)? {
                retry_scoped = true;
                return Ok(None);
            }
            attempts += 1;
            // Local clock: this only decides whether to spread, not ownership.
            let local = millis();
            let contended = attempts > 1
                || local - LAST_CLAIM_CONTENTION_MS.load(std::sync::atomic::Ordering::Relaxed)
                    < CLAIM_CONTENTION_WINDOW_MS;
            if attempts > 1 {
                LAST_CLAIM_CONTENTION_MS.store(local, std::sync::atomic::Ordering::Relaxed);
            }
            // Scheduling uses the worker's nanosecond clock, not the backend's
            // lease/expiry clock. Both selectors use the same inclusive cutoff.
            let cutoff = crate::stdlib::jobs::timestamp_key();
            let spread = if redis && contended { CLAIM_SPREAD } else { 1 };
            let (pending_key, member) = if scoped {
                let Some((key, member)) =
                    dispatch::select(store, queues, floor, ceiling, &cutoff, spread)?
                else {
                    return Ok(None);
                };
                (key, Some(member))
            } else {
                let Some(key) = store.due_candidate(floor, ceiling, &cutoff, spread)? else {
                    return Ok(None);
                };
                (key, None)
            };
            // Workers pass whole priority bands; exact/internal bounds must
            // not widen if selection falls back to queue order.
            if pending_key.as_str() < floor || pending_key.as_str() > ceiling {
                return Ok(None);
            }
            // Read the selected pair and sample server time.
            // Pending keys end in the job ID; if a legacy key does not, the
            // reads below simply fetch the right keys separately.
            let guess = pending_key.rsplit(':').next().unwrap_or_default();
            // Only this request samples lease time. Don't charge the local
            // deadline for earlier queue seeks, migration or lost races.
            let sent = wait_now();
            store.prefetch(&job_keys(guess, Some(&pending_key)), true)?;
            let now = store.now()?;
            let deadline_ms = deadline(now, duration_ms)?;
            let Some(ready) = store.read(&pending_key)? else {
                if let Some(member) = &member {
                    dispatch::prune(store, member)?;
                }
                repaired = true;
                return Ok(None);
            };
            let Value::String(id) = ready.value() else {
                return Err(err(()));
            };
            let Some(primary) = store.read(&data_key(&id))? else {
                if let Some(member) = &member {
                    dispatch::prune(store, member)?;
                }
                store.delete(&pending_key)?;
                repaired = true;
                return Ok(None);
            };
            let Value::Map(mut data) = primary.value() else {
                return Err(err(()));
            };
            if !batch::supported_member(&data) {
                unsupported = Some(batch::unsupported_member(&id));
                return Err(err(()));
            }
            // A manual retry of a legacy job without pending_key can leave
            // two positions. Adopt an old key only if no live replacement
            // for this same job exists. Both reads are commit guards.
            if let Some(current) =
                text(&data, "pending_key").filter(|k| is_pending_key(k) && *k != pending_key)
            {
                if matches!(store.read(current)?.map(|s|s.value()),Some(Value::String(owner)) if owner==id)
                {
                    if let Some(member) = &member {
                        dispatch::prune(store, member)?;
                    }
                    dispatch::track(store, &pending_key, &data, false)?;
                    store.delete(&pending_key)?;
                    repaired = true;
                    return Ok(None);
                }
            }
            let ready_status = text(&data, "status").unwrap_or("pending").to_owned();
            if !matches!(
                ready_status.as_str(),
                "pending" | "scheduled" | "retrying" | "failed"
            ) {
                if let Some(member) = &member {
                    dispatch::prune(store, member)?;
                }
                dispatch::track(store, &pending_key, &data, false)?;
                store.delete(&pending_key)?;
                repaired = true;
                return Ok(None);
            }
            if let Some(member) = &member {
                if !dispatch::matches(member, &pending_key, &data) {
                    dispatch::prune(store, member)?;
                    dispatch::track(store, &pending_key, &data, true)?;
                    repaired = true;
                    return Ok(None);
                }
            }
            let queue = text(&data, "queue").unwrap_or_default();
            if queues.is_some_and(|allowed| !allowed.iter().any(|name| name == queue)) {
                return Ok(None);
            }
            // A paused queue may still expire due work. Other legacy
            // early keys keep the worker's existing schedule repair path.
            if dispatch::paused(store, queue)? && !dispatch::expired(&data, &cutoff) {
                retry_scoped = !scoped && floor != ceiling;
                return Ok(None);
            }
            if store.lease(&id)?.is_some() {
                return Ok(None);
            }
            let token = uuid::Uuid::new_v4().to_string();
            let lease = Lease {
                owner: worker_id.into(),
                token: token.clone(),
                phase: "claimed".into(),
                deadline_ms,
                pending_key: pending_key.clone(),
                ready_status: ready_status.clone(),
            };
            dispatch::track(store, &pending_key, &data, false)?;
            set_text(&mut data, "pending_key", &pending_key);
            set_text(&mut data, "status", "claimed");
            set_text(&mut data, "claim_token", &token);
            set_text(&mut data, "worker_id", worker_id);
            set_text(&mut data, "execution_phase", "claimed");
            set_text(&mut data, "_lease_ready_status", &ready_status);
            data.insert("lease_expires_at_ms".into(), Value::Int(deadline_ms));
            let snapshot = store.snapshot(&Value::Map(data.clone()))?;
            store.save_lease(&id, &lease)?;
            store.put(&data_key(&id), &snapshot)?;
            store.delete(&pending_key)?;
            Ok(Some(Claim {
                snapshot,
                data,
                id,
                token,
                deadline_ms,
                observed_now_ms: now,
                sent,
            }))
        };
        // Scoped selection checks the selected pair, lease and pause keys at commit.
        let picked = if scoped && redis {
            independent_redis_transaction(handle, select, Err)
        } else {
            transaction(handle, select)
        }
        .map_err(|e| unsupported.unwrap_or(e))?;
        if repaired && repairs < MAX_STALE_BATCHES_PER_CLAIM {
            repairs += 1;
            continue;
        }
        if !retry_scoped {
            return Ok(picked);
        }
        scoped = true;
    }
}
pub(crate) fn renew(handle: &Value, id: &str, token: &str, duration_ms: i64) -> Result<bool> {
    renew_or_busy(handle, id, token, duration_ms, Err)
}

pub(crate) fn renew_or_busy(
    handle: &Value,
    id: &str,
    token: &str,
    duration_ms: i64,
    unavailable: impl FnOnce(IntentError) -> Result<bool>,
) -> Result<bool> {
    let extend = |store: &mut Store<'_>| extend_lease(store, id, token, duration_ms);
    match get_backend_type(handle)? {
        KVBackend::SQLite => transaction(handle, extend),
        // An unrelated claim or recovery can be waiting on a different socket
        // past our deadline. Only the guarded lease and authorization decide
        // whether this attempt can still renew.
        KVBackend::Redis => independent_redis_transaction(handle, extend, unavailable),
    }
}
fn extend_lease(store: &mut Store<'_>, id: &str, token: &str, duration_ms: i64) -> R<bool> {
    // TIME is queued after the reads, so it is sampled after them: a slow
    // read must not renew based on a timestamp from before expiry.
    store.prefetch(&job_keys(id, None), true)?;
    let Some(mut lease) = store.lease(id)? else {
        return Ok(false);
    };
    let now = store.now()?;
    let next_deadline = deadline(now, duration_ms)?;
    if lease.token != token || lease.deadline_ms <= now || !store.authorized(id, token)? {
        return Ok(false);
    }
    store.remove_due(&due_key(id, &lease))?;
    lease.deadline_ms = next_deadline.max(lease.deadline_ms);
    store.save_lease(id, &lease)?;
    Ok(true)
}

// Dedicated, unregistered socket: no implicit reconnect and no contention
// replans. Only a definite ownership decision can leave the helper.
pub(crate) fn renew_once(
    private: &mut RedisKV,
    id: &str,
    token: &str,
    duration_ms: i64,
    live: impl Fn() -> bool,
) -> Option<bool> {
    if !live() {
        return None;
    }
    let mut store = Store::redis(&mut private.conn);
    let owned = extend_lease(&mut store, id, token, duration_ms).ok()?;
    if owned && !store.try_commit_if(&mut false, live).ok()? {
        return None;
    }
    Some(owned)
}

pub(crate) fn recover(handle: &Value, limit: usize) -> Result<RecoveryCounts> {
    if limit == 0 {
        return Ok(RecoveryCounts::default());
    }
    let mut unsupported = None;
    transaction(handle, |store| {
        let now = store.now()?;
        let mut counts = RecoveryCounts::default();
        let limit = limit.min(MAX_RECOVERY);
        let due = store.due(now, limit)?;
        counts.more_due = due.len() == limit;
        for (member, id) in due {
            let Some(lease) = store.lease(&id)? else {
                store.remove_due(&member)?;
                continue;
            };
            if member != due_key(&id, &lease) {
                store.remove_due(&member)?;
                continue;
            }
            if lease.deadline_ms > now {
                continue;
            }
            if let Some(primary) = store.read(&data_key(&id))? {
                let Value::Map(mut data) = primary.value() else {
                    return Err(err(()));
                };
                if !batch::supported_member(&data) {
                    unsupported = Some(batch::unsupported_member(&id));
                    return Err(err(()));
                }
                if text(&data, "claim_token") == Some(lease.token.as_str()) {
                    match (lease.phase.as_str(), text(&data, "status")) {
                        ("claimed", Some("claimed")) => {
                            let ready = store.read(&lease.pending_key)?;
                            if ready
                                .as_ref()
                                .is_some_and(|s| !matches!(s.value(), Value::String(v) if v == id))
                            {
                                return Err(err(()));
                            }
                            set_text(&mut data, "status", &lease.ready_status);
                            for key in [
                                "claim_token",
                                "worker_id",
                                "execution_phase",
                                "lease_expires_at_ms",
                                "_lease_ready_status",
                            ] {
                                data.remove(key);
                            }
                            counts.requeued += 1;
                        }
                        ("executing", Some("active")) => {
                            set_text(&mut data, "status", "outcome_unknown");
                            set_text(&mut data, "execution_phase", "outcome_unknown");
                            set_text(&mut data, "recovery_reason", "execution_lease_expired");
                            data.insert("recovered_at_ms".into(), Value::Int(now));
                            data.insert(
                                "lease_expires_at_ms".into(),
                                Value::Int(lease.deadline_ms),
                            );
                            counts.unknown += 1;
                        }
                        _ => {
                            store.remove_lease(&id, &lease)?;
                            continue;
                        }
                    }
                    let next = store.snapshot(&Value::Map(data))?;
                    if lease.phase == "claimed" {
                        store.put_ready(&lease.pending_key, &id, &next)?;
                    }
                    store.put(&data_key(&id), &next)?;
                }
            }
            store.remove_lease(&id, &lease)?;
        }
        Ok(counts)
    })
    .map_err(|e| unsupported.unwrap_or(e))
}

fn transition(
    store: &mut Store<'_>,
    key: &str,
    expected: Option<&Snapshot>,
    next: &Snapshot,
    require_lease: bool,
) -> R<bool> {
    let Some(id) = key.strip_prefix("jobs:data:") else {
        return Ok(!require_lease);
    };
    let old = match expected.map(Snapshot::value) {
        Some(Value::Map(m)) => Some(m),
        _ => None,
    };
    let status = old.as_ref().and_then(|m| text(m, "status"));
    let Some(mut lease) = store.lease(id)? else {
        // Inspection projects both as unknown when the lease is missing.
        if require_lease || matches!(status, Some("claimed" | "active")) {
            return Ok(false);
        }
        if let Some(old) = old.as_ref().filter(|m| batch::current(m)) {
            let Value::Map(data) = next.value() else {
                return Ok(false);
            };
            batch::settle(store, old, &data)?;
        }
        return Ok(true);
    };
    let Some(old) = &old else { return Ok(false) };
    let expected_token = text(old, "claim_token");
    if Some(lease.token.as_str()) != expected_token {
        return Ok(false);
    }
    let Value::Map(data) = next.value() else {
        return Ok(false);
    };
    let next_status = text(&data, "status");
    if require_lease {
        // A restore can follow an unreadable entry check. Fence it here,
        // against the live lease, allowing a renewal of this execution.
        if status == Some("active")
            && (lease.phase != "executing" || text(old, "worker_id") != Some(lease.owner.as_str()))
        {
            return Ok(false);
        }
        // A claim alone never ran the body.
        if next_status == Some("outcome_unknown")
            && (status != Some("active")
                || text(old, "execution_phase") != Some("executing")
                || text(&data, "worker_id") != Some(lease.owner.as_str())
                || text(&data, "claim_token") != expected_token
                || text(&data, "execution_phase") != Some("outcome_unknown"))
        {
            return Ok(false);
        }
        if lease.deadline_ms <= store.now()? || !store.authorized(id, &lease.token)? {
            return Ok(false);
        }
    } else {
        // An operator can revoke an expired lease, but only an unstarted
        // claim may become a known cancellation. Never settle an execution.
        if text(old, "worker_id") != Some(lease.owner.as_str())
            || !matches!(
                (status, lease.phase.as_str(), next_status),
                (Some("claimed"), "claimed", Some("cancelled"))
                    | (Some("active"), "executing", Some("outcome_unknown"))
            )
        {
            return Ok(false);
        }
    }
    // A later pause must not revoke an activation already committed on
    // this lease. Expiry does not execute a body and can still settle.
    if lease.phase == "claimed"
        && matches!(next_status, Some("active" | "dead"))
        && dispatch::paused(store, text(old, "queue").unwrap_or_default())?
    {
        return Ok(false);
    }
    match next_status {
        Some("active") => {
            if text(&data, "claim_token") != expected_token {
                return Ok(false);
            }
            batch::authorize(store, old)?;
            lease.phase = "executing".into();
            store.save_lease(id, &lease)?;
        }
        Some("claimed") => {
            if lease.phase != "claimed" || text(&data, "claim_token") != expected_token {
                return Ok(false);
            }
        }
        _ => {
            batch::settle(store, old, &data)?;
            store.remove_lease(id, &lease)?;
        }
    }
    Ok(true)
}

pub(super) fn sql_remove_ready(
    conn: &Connection,
    clock: ExpiryClock,
    key: &str,
    old: Option<&Snapshot>,
) -> Result<()> {
    dispatch::untrack(&mut Store::sql(conn, clock), key, old).map_err(conditional::error)
}

pub(super) fn sql_put_ready(
    conn: &Connection,
    clock: ExpiryClock,
    key: &str,
    owner: &str,
    next: &Snapshot,
) -> Result<()> {
    Store::sql(conn, clock)
        .put_ready(key, owner, next)
        .map_err(conditional::error)
}

pub(super) fn sql_transition(
    conn: &Connection,
    clock: ExpiryClock,
    key: &str,
    expected: Option<&Snapshot>,
    next: &Snapshot,
    require_lease: bool,
) -> Result<bool> {
    transition(
        &mut Store::sql(conn, clock),
        key,
        expected,
        next,
        require_lease,
    )
    .map_err(|e| IntentError::runtime_error(format!("{key}: {}", conditional::error(e))))
}
/// Redis side of `conditional::write`: one read round trip, then one commit
/// script that re-checks every value read and applies all writes or none.
#[allow(clippy::too_many_arguments)]
pub(super) fn redis_write(
    conn: &mut RedisSocket,
    key: &str,
    expected: Option<&Snapshot>,
    next: &Snapshot,
    ttl: Option<i64>,
    owner: &str,
    remove: &[String],
    pending: Option<&str>,
    require_lease: bool,
    receipt: impl Fn(&Snapshot) -> bool,
) -> R<bool> {
    let mut store = Store::redis(conn);
    let mut keys = vec![key.to_owned(), format!("{key}:__type")];
    keys.extend(remove.iter().cloned());
    keys.extend(pending.map(str::to_owned));
    if let Some(id) = key.strip_prefix("jobs:data:") {
        keys.extend(job_keys(id, None));
    }
    store.prefetch(&keys, key.starts_with("jobs:data:"))?;
    if pending.is_some() || remove.iter().any(|key| is_pending_key(key)) {
        store.ready_index()?;
    }
    let current = store.read(key)?;
    if current.as_ref() == Some(next) {
        if require_lease && receipt(next) {
            if !transition(&mut store, key, expected, next, true)? {
                return Ok(false);
            }
            // A receipt must not replay writes, but it still runs the commit
            // so expiry or a changed snapshot since the reads rejects it.
            store.writes.clear();
            store.fence = true;
            store.commit()?;
        }
        return Ok(true);
    }
    if current.as_ref() != expected {
        return Ok(false);
    }
    if !transition(&mut store, key, expected, next, require_lease)? {
        return Ok(false);
    }
    store.writes.cmd("SET").arg(key).arg(&next.raw);
    if let Some(ttl) = ttl {
        store.writes.arg("EX").arg(ttl);
    }
    store.writes.del(format!("{key}:__type"));
    for key in remove {
        let value = store.raw(key)?;
        if value.as_deref() == Some(owner)
            || (key.starts_with("jobs:unique:")
                && value.as_deref().and_then(|v| v.strip_prefix("v1:")) == Some(owner))
        {
            store
                .writes
                .cmd("DEL")
                .arg(key)
                .arg(format!("{key}:__type"));
            remove_ready(&mut store.writes, key);
            dispatch::untrack(&mut store, key, expected)?;
        }
    }
    if let Some(key) = pending {
        store.put_ready(key, owner, next)?;
    }
    store.commit()?;
    Ok(true)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_fixture::HANG_GUARD;
    use conditional::timing::{controlled, gated_io};
    use std::sync::Barrier;

    mod batch_commits;
    mod dispatch_tests;
    mod resolution_tests;

    #[tokio::test]
    async fn queue_connection_spawn_failure_does_not_publish_or_retire() {
        use crate::stdlib::redis_test_server::{self as stand_in, Event, Plan};
        let server = stand_in::start(vec![Plan::Serve], None);
        let url = format!("redis://127.0.0.1:{}/7", server.port);
        let owner = open_queue_reader(
            &url,
            KvTimeouts {
                connect: Some(HANG_GUARD),
                ..Default::default()
            },
        )
        .unwrap();
        let mut uncertain = false;
        let result = conditional::redis_call_raw(owner.value(), |conn| {
            let mut store = Store::redis(conn);
            store.writes.set("pending", "value");
            crate::stdlib::redis_setup::FAIL_CALL_SPAWN
                .sync_scope((), || store.try_commit(&mut uncertain))
        });
        assert!(result.is_err());
        assert!(!uncertain, "spawn failed before the command was polled");
        assert!(matches!(
            kv_get(owner.value(), "probe").unwrap(),
            Value::Unit
        ));
        drop(owner);
        let Event::Served {
            connection: 0,
            commands,
        } = server.next()
        else {
            panic!("original socket not retained")
        };
        assert!(!commands.iter().any(|cmd| cmd == "EVALSHA"));
        assert_eq!(commands.last().unwrap(), "GET");
    }

    #[test]
    fn retired_connection_before_commit_is_not_an_unconfirmed_write() {
        use crate::stdlib::redis_test_server::{self as stand_in, Plan};
        let server = stand_in::start(vec![Plan::Serve], None);
        let url = format!("redis://127.0.0.1:{}/7", server.port);
        let owner = open_queue_reader(
            &url,
            KvTimeouts {
                connect: Some(HANG_GUARD),
                ..Default::default()
            },
        )
        .unwrap();
        let shared = get_redis_kv(owner.value()).unwrap();
        let mut guard = shared.lock().unwrap();
        let conn = &mut guard.conn;
        let mut store = Store::redis(conn);
        store.prefetch(&["pending".into()], false).unwrap();
        store.writes.set("pending", "value");
        // Model a complete prefetch and EOF observed in the same driver
        // poll. Reconnection cannot install a socket under the held lock.
        store.redis.as_deref_mut().unwrap().reconnect();
        let mut uncertain = false;
        assert!(store.try_commit(&mut uncertain).is_err());
        assert!(!uncertain, "no EVALSHA was dispatched");
    }

    tokio::task_local! {
        // Only the transaction's sampled time. Redis enforces PXAT and checks
        // authorization in the unmodified commit script.
        pub(super) static REDIS_MS: i64;
    }

    fn fixture(handle: &Value, status: &str) -> (String, String) {
        let id = uuid::Uuid::new_v4().to_string();
        let pending = format!("jobs:pending:05:0000000000:{id}");
        let data = Value::Map(HashMap::from([
            ("id".into(), Value::String(id.clone())),
            ("status".into(), Value::String(status.into())),
            ("pending_key".into(), Value::String(pending.clone())),
            ("attempts".into(), Value::Int(3)),
        ]));
        kv_set(handle, &data_key(&id), &data, None).unwrap();
        kv_set(handle, &pending, &Value::String(id.clone()), None).unwrap();
        (id, pending)
    }

    fn due_claim_contract(handle: &Value) {
        let enqueue = |id: &str, priority: u8, when: u64, status: &str| {
            let ts = format!("{when:020}");
            let marker = if status == "pending" { "" } else { "s" };
            let key = format!("jobs:pending:{priority:02}:{marker}{ts}:{id}");
            let mut data = HashMap::from([
                ("id".into(), Value::String(id.into())),
                ("status".into(), Value::String(status.into())),
                ("pending_key".into(), Value::String(key.clone())),
                ("attempts".into(), Value::Int(0)),
            ]);
            if status != "pending" {
                data.insert("scheduled_at".into(), Value::String(ts));
            }
            kv_set(handle, &data_key(id), &Value::Map(data), None).unwrap();
            kv_set(handle, &key, &Value::String(id.into()), None).unwrap();
            key
        };
        // A window of delayed work must not hide a due job in a later priority.
        // The only eligible member of priority 50 must win even under contention.
        let future = i64::MAX as u64;
        enqueue("outside", 9, 0, "pending");
        for n in 0..=CLAIM_WINDOW {
            enqueue(&format!("future-{n}"), 10, future, "scheduled");
        }
        for priority in 11..49 {
            enqueue(
                &format!("deferred-{priority}"),
                priority,
                future,
                "scheduled",
            );
        }
        let retry = enqueue("backoff", 49, future, "retrying");
        // An immediate enqueue from a fast writer has no not-before time.
        enqueue("skew", 10, future + 1, "pending");
        // A schedule that has matured beats newer immediate work at equal priority.
        enqueue("matured", 10, 0, "scheduled");
        enqueue("later", 50, future, "scheduled");
        enqueue("first", 50, 1, "scheduled");
        enqueue("second", 51, 0, "pending");
        enqueue("excluded", 52, 0, "pending");
        // The SQLite TTL sweeper may briefly own the store lock. Only retry
        // a rejected storage operation, never an empty or incorrect selection.
        let next = || {
            retry_test_contention(HANG_GUARD, || {
                claim(
                    handle,
                    "jobs:pending:10:",
                    "jobs:pending:51:~",
                    "worker",
                    60_000,
                )
            })
            .unwrap()
            .map(|c| c.id)
        };
        assert_eq!(next().as_deref(), Some("matured"));
        assert_eq!(next().as_deref(), Some("skew"));
        assert_eq!(next().as_deref(), Some("first"));
        assert_eq!(next().as_deref(), Some("second"));
        assert_eq!(next(), None);
        for id in ["future-0", "later", "backoff", "outside", "excluded"] {
            assert!(retry_test_contention(HANG_GUARD, || get(handle, id))
                .unwrap()
                .is_none());
            let data = state(handle, id);
            assert!(matches!(data.get("attempts"), Some(Value::Int(0))));
            let pending = text(&data, "pending_key").unwrap();
            assert!(
                matches!(kv_get(handle, pending).unwrap(), Value::String(owner) if owner == id)
            );
        }
        // Use the real selectors with an explicit boundary. Adjacent nanoseconds
        // at this magnitude are indistinguishable as floating-point numbers.
        let select = |now: u64| {
            let cutoff = format!("{now:020}");
            retry_test_contention(HANG_GUARD, || {
                transaction(handle, |store| {
                    store.due_candidate(
                        "jobs:pending:49:",
                        "jobs:pending:49:~",
                        &cutoff,
                        CLAIM_SPREAD,
                    )
                })
            })
            .unwrap()
        };
        assert_eq!(select(future - 1), None);
        assert_eq!(select(future), Some(retry));
    }

    #[test]
    fn sqlite_claim_skips_future_priorities() {
        due_claim_contract(&open_kv("sqlite::memory:").unwrap());
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_claim_skips_future_priorities() {
        let (_, handle) = redis_fixture();
        due_claim_contract(&handle);
    }

    fn take(handle: &Value) -> Claim {
        claim(
            handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker-a",
            60_000,
        )
        .unwrap()
        .unwrap()
    }
    fn expire(handle: &Value, id: &str) {
        retry_test_contention(HANG_GUARD, || {
            transaction(handle, |store| {
                let mut lease = store.lease(id)?.unwrap();
                store.remove_due(&due_key(id, &lease))?;
                lease.deadline_ms = store.now()? - 1;
                store.save_lease(id, &lease)
            })
        })
        .unwrap();
    }
    fn state(handle: &Value, id: &str) -> HashMap<String, Value> {
        let Value::Map(data) = kv_get(handle, &data_key(id)).unwrap() else {
            panic!()
        };
        data
    }
    fn next(handle: &Value, claim: &Claim, status: &str) -> Snapshot {
        let mut data = claim.data.clone();
        set_text(&mut data, "status", status);
        Snapshot::prepare(handle, &Value::Map(data)).unwrap()
    }
    fn write(handle: &Value, claim: &Claim, next: &Snapshot, required: bool) -> bool {
        conditional::write(
            handle,
            &data_key(&claim.id),
            Some(&claim.snapshot),
            next,
            None,
            &claim.id,
            &[],
            None,
            required,
        )
        .unwrap()
    }
    fn claimed_contract(handle: &Value) {
        let (id, pending) = fixture(handle, "retrying");
        // Legacy ready records may lack bookkeeping or carry an obsolete key.
        let mut legacy = state(handle, &id);
        legacy.remove("pending_key");
        kv_set(handle, &data_key(&id), &Value::Map(legacy), None).unwrap();
        let claim = take(handle);
        assert_eq!(text(&claim.data, "pending_key"), Some(pending.as_str()));
        assert_eq!(text(&claim.data, "_lease_ready_status"), Some("retrying"));
        assert_eq!(claim.id, id);
        assert_eq!(claim.deadline_ms - claim.observed_now_ms, 60_000);
        assert_eq!(text(&claim.data, "status"), Some("claimed"));
        assert!(matches!(kv_get(handle, &pending).unwrap(), Value::Unit));
        assert_eq!(
            conditional::read(handle, &data_key(&id)).unwrap(),
            Some(claim.snapshot.clone())
        );
        let lease = get(handle, &id).unwrap().unwrap();
        assert_eq!(lease.owner, "worker-a");
        assert_eq!(lease.token, claim.token);
        assert_eq!(lease.ready_status, "retrying");
        assert_eq!(kv_ttl(handle, &lease_key(&id)).unwrap(), None);
        assert_eq!(kv_ttl(handle, &data_key(&id)).unwrap(), None);
        assert!(claim_again(handle).is_none());
        expire(handle, &id);
        let counts = recover(handle, 1).unwrap();
        assert_eq!((counts.requeued, counts.unknown), (1, 0));
        let data = state(handle, &id);
        assert_eq!(text(&data, "status"), Some("retrying"));
        assert!(matches!(data.get("attempts"), Some(Value::Int(3))));
        assert!(!data.contains_key("claim_token"));
        assert!(matches!(kv_get(handle, &pending).unwrap(), Value::String(s) if s == id));
        assert!(get(handle, &id).unwrap().is_none());
        assert_eq!(recover(handle, 1).unwrap().requeued, 0);
        kv_del(handle, &pending).unwrap();
    }
    fn claim_again(handle: &Value) -> Option<Claim> {
        claim(
            handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker-b",
            60_000,
        )
        .unwrap()
    }
    fn executing_contract(handle: &Value) {
        let (id, pending) = fixture(handle, "pending");
        let mut member = state(handle, &id);
        set_text(&mut member, "batch_id", "untouched-batch");
        member.insert(batch::VERSION.into(), Value::Bool(true));
        kv_set(handle, &data_key(&id), &Value::Map(member), None).unwrap();
        let claim = take(handle);
        let unique = format!("jobs:unique:{id}");
        let batch = "jobs:batch:untouched-batch";
        kv_set(
            handle,
            &unique,
            &Value::String("new-owner".into()),
            Some(120),
        )
        .unwrap();
        kv_set(handle, batch, &Value::Int(9), None).unwrap();
        let active = next(handle, &claim, "active");
        assert!(write(handle, &claim, &active, true));
        assert_eq!(get(handle, &id).unwrap().unwrap().phase, "executing");
        expire(handle, &id);
        let expired_deadline = get(handle, &id).unwrap().unwrap().deadline_ms;
        let counts = recover(handle, 1).unwrap();
        assert_eq!((counts.requeued, counts.unknown), (0, 1));
        let data = state(handle, &id);
        assert_eq!(text(&data, "status"), Some("outcome_unknown"));
        assert_eq!(
            text(&data, "recovery_reason"),
            Some("execution_lease_expired")
        );
        assert!(matches!(data.get("recovered_at_ms"), Some(Value::Int(_))));
        assert!(
            matches!(data.get("lease_expires_at_ms"),Some(Value::Int(ms)) if *ms==expired_deadline)
        );
        assert!(matches!(data.get("attempts"), Some(Value::Int(3))));
        assert_eq!(kv_ttl(handle, &data_key(&id)).unwrap(), None);
        assert!(matches!(kv_get(handle, &pending).unwrap(), Value::Unit));
        assert!(matches!(kv_get(handle, &unique).unwrap(), Value::String(s) if s == "new-owner"));
        assert!(kv_ttl(handle, &unique).unwrap().unwrap() > 0);
        assert!(matches!(kv_get(handle, batch).unwrap(), Value::Int(9)));
        assert!(get(handle, &id).unwrap().is_none());
        assert!(!renew(handle, &id, &claim.token, 60_000).unwrap());
    }
    fn fence_contract(handle: &Value) {
        let (id, pending) = fixture(handle, "pending");
        let claim = take(handle);
        assert!(!renew(handle, &id, "wrong-token", 60_000).unwrap());
        assert!(renew(handle, &id, &claim.token, 120_000).unwrap());
        assert_eq!(
            conditional::read(handle, &data_key(&id)).unwrap(),
            Some(claim.snapshot.clone())
        );
        assert_eq!(get(handle, &id).unwrap().unwrap().owner, "worker-a");
        assert_eq!(kv_ttl(handle, &lease_key(&id)).unwrap(), None);
        assert_eq!(recover(handle, 1).unwrap().requeued, 0);
        let completed = next(handle, &claim, "completed");
        expire(handle, &id);
        assert!(!renew(handle, &id, &claim.token, 60_000).unwrap());
        assert!(!write(handle, &claim, &completed, true));
        let active = next(handle, &claim, "active");
        assert!(!write(handle, &claim, &active, true));
        // Operator cancellation still CAS-checks the primary, but may clear
        // ownership after expiry. A stale worker cannot overwrite it.
        let cancelled = next(handle, &claim, "cancelled");
        assert!(write(handle, &claim, &cancelled, false));
        assert!(get(handle, &id).unwrap().is_none());
        assert!(!write(handle, &claim, &completed, true));
        assert!(!write(handle, &claim, &completed, false));
        assert_eq!(recover(handle, 10).unwrap().requeued, 0);
        assert!(matches!(kv_get(handle, &pending).unwrap(), Value::Unit));
    }
    fn receipt_contract(handle: &Value) {
        for status in [
            "completed",
            "cancelled",
            "pending",
            "scheduled",
            "retrying",
            "failed",
        ] {
            let (id, pending) = fixture(handle, "pending");
            let claim = take(handle);
            let mut data = claim.data.clone();
            set_text(&mut data, "status", status);
            set_text(
                &mut data,
                "_job_write_id",
                &uuid::Uuid::new_v4().to_string(),
            );
            let next = Snapshot::prepare(handle, &Value::Map(data.clone())).unwrap();
            let ready = matches!(status, "pending" | "scheduled" | "retrying" | "failed")
                .then_some(pending.as_str());
            let unique = format!("jobs:unique:{id}");
            kv_set(handle, &unique, &Value::String(id.clone()), None).unwrap();
            let publish = || {
                conditional::write(
                    handle,
                    &data_key(&id),
                    Some(&claim.snapshot),
                    &next,
                    Some(60),
                    &id,
                    std::slice::from_ref(&unique),
                    ready,
                    true,
                )
                .unwrap()
            };
            assert!(publish());
            assert!(get(handle, &id).unwrap().is_none());
            assert!(matches!(kv_get(handle, &unique).unwrap(), Value::Unit));
            if ready.is_some() {
                assert!(matches!(kv_get(handle, &pending).unwrap(), Value::String(s) if s == id));
            }
            // A lost ACK retries the identical prepared write, not its effects.
            kv_set(handle, &unique, &Value::String(id.clone()), None).unwrap();
            kv_del(handle, &pending).unwrap();
            assert!(
                publish(),
                "lost ACK for {status} must acknowledge its receipt"
            );
            assert!(matches!(kv_get(handle, &unique).unwrap(), Value::String(s) if s == id));
            assert!(matches!(kv_get(handle, &pending).unwrap(), Value::Unit));
            assert_eq!(
                conditional::read(handle, &data_key(&id)).unwrap(),
                Some(next.clone())
            );
            // Same status/token, different mutation: this is NOT our receipt.
            set_text(
                &mut data,
                "_job_write_id",
                &uuid::Uuid::new_v4().to_string(),
            );
            kv_set(handle, &data_key(&id), &Value::Map(data), None).unwrap();
            assert!(!publish(), "a newer write ID must reject the stale receipt");
        }
    }
    #[test]
    fn sqlite_terminal_ready_lost_ack_receipts() {
        receipt_contract(&open_kv("sqlite::memory:").unwrap());
    }
    #[test]
    fn recovery_identifies_an_unsupported_member_without_requeueing_it() {
        let h = open_kv("sqlite::memory:").unwrap();
        let (id, pending) = fixture(&h, "pending");
        let claimed = take(&h);
        let mut data = claimed.data;
        set_text(&mut data, "batch_id", "old");
        kv_set(&h, &data_key(&id), &Value::Map(data), None).unwrap();
        expire(&h, &id);
        let message = retry_test_contention(HANG_GUARD, || recover(&h, 1))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("unsupported batch member") && message.contains(&id),
            "{message}"
        );
        assert!(matches!(kv_get(&h, &pending).unwrap(), Value::Unit));
        assert!(get(&h, &id).unwrap().is_some());
    }
    #[test]
    fn sqlite_claimed_recovery() {
        claimed_contract(&open_kv("sqlite::memory:").unwrap());
    }
    #[test]
    fn sqlite_executing_unknown_preserves_owners_and_ttl() {
        executing_contract(&open_kv("sqlite::memory:").unwrap());
    }
    #[test]
    fn sqlite_renew_and_fences() {
        fence_contract(&open_kv("sqlite::memory:").unwrap());
    }
    #[test]
    fn sqlite_claim_rollback_keeps_ready_and_primary() {
        let handle = open_kv("sqlite::memory:").unwrap();
        let (id, pending) = fixture(&handle, "pending");
        let before = conditional::read(&handle, &data_key(&id)).unwrap();
        let shared = get_sqlite_kv(&handle).unwrap();
        shared.lock().unwrap().conn.execute_batch("CREATE TRIGGER fail_claim BEFORE DELETE ON _kv WHEN OLD.key LIKE 'jobs:pending:%' BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(claim(
            &handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker",
            60_000
        )
        .is_err());
        assert_eq!(conditional::read(&handle, &data_key(&id)).unwrap(), before);
        assert!(get(&handle, &id).unwrap().is_none());
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::String(s) if s == id));
        let count: i64 = shared
            .lock()
            .unwrap()
            .conn
            .query_row(
                "SELECT count(*) FROM _kv WHERE key LIKE 'jobs:lease_due:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
    fn terminal_contract(handle: &Value) {
        let (id, _) = fixture(handle, "pending");
        let old = take(handle);
        expire(handle, &id);
        assert_eq!(recover(handle, 1).unwrap().requeued, 1);
        let fresh = take(handle);
        assert_ne!(old.token, fresh.token);
        assert!(!renew(handle, &id, &old.token, 60_000).unwrap());
        assert!(!write(handle, &old, &next(handle, &old, "completed"), true));
        let unique = format!("jobs:unique:{id}");
        kv_set(
            handle,
            &unique,
            &Value::String("replacement-owner".into()),
            Some(120),
        )
        .unwrap();
        let completed = next(handle, &fresh, "completed");
        assert!(conditional::write(
            handle,
            &data_key(&id),
            Some(&fresh.snapshot),
            &completed,
            Some(60),
            &id,
            std::slice::from_ref(&unique),
            None,
            true
        )
        .unwrap());
        assert!(get(handle, &id).unwrap().is_none());
        assert_eq!(recover(handle, 100).unwrap().requeued, 0);
        assert!(kv_ttl(handle, &data_key(&id)).unwrap().unwrap() > 0);
        assert!(
            matches!(kv_get(handle, &unique).unwrap(), Value::String(s) if s == "replacement-owner")
        );
        assert!(kv_ttl(handle, &unique).unwrap().unwrap() > 0);
        // Invalid TTL is rejected before lease/index/primary mutation.
        let (id, _) = fixture(handle, "pending");
        let claim = take(handle);
        let completed = next(handle, &claim, "completed");
        assert!(conditional::write(
            handle,
            &data_key(&id),
            Some(&claim.snapshot),
            &completed,
            Some(0),
            &id,
            &[],
            None,
            true
        )
        .is_err());
        assert!(get(handle, &id).unwrap().is_some());
        assert_eq!(
            conditional::read(handle, &data_key(&id)).unwrap(),
            Some(claim.snapshot.clone())
        );
        assert!(write(handle, &claim, &completed, true));
    }
    #[test]
    fn sqlite_reclaim_fences_and_terminal_owner_ttl() {
        terminal_contract(&open_kv("sqlite::memory:").unwrap());
    }
    #[test]
    fn sqlite_bounded_due_only() {
        let handle = open_kv("sqlite::memory:").unwrap();
        for _ in 0..3 {
            let (id, _) = fixture(&handle, "pending");
            take(&handle);
            expire(&handle, &id);
        }
        // A legacy active record without a lease is not discovered/replayed.
        let (legacy, pending) = fixture(&handle, "active");
        kv_del(&handle, &pending).unwrap();
        let none = recover(&handle, 0).unwrap();
        assert_eq!(none.requeued, 0);
        assert!(!none.more_due);
        let first = recover(&handle, 1).unwrap();
        assert_eq!(first.requeued, 1);
        assert!(first.more_due);
        let second = recover(&handle, 1).unwrap();
        assert_eq!(second.requeued, 1);
        assert!(second.more_due);
        let final_batch = recover(&handle, 10).unwrap();
        assert_eq!(final_batch.requeued, 1);
        assert!(!final_batch.more_due);
        assert_eq!(text(&state(&handle, &legacy), "status"), Some("active"));
    }
    // Public KV handles remain registered after claim threads exit, so TTL
    // maintenance can still race these assertions. Retry only labelled storage
    // contention; permanent errors and exhausted budgets must fail the test.
    fn retry_test_contention<T>(
        budget: Duration,
        mut operation: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        let deadline = std::time::Instant::now() + budget;
        loop {
            match operation() {
                Err(error)
                    if conditional::is_contention_error(&error)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::yield_now();
                }
                result => return result,
            }
        }
    }

    #[test]
    fn concurrent_claim_fixture_does_not_retry_permanent_errors() {
        let mut attempts = 0;
        let error = retry_test_contention(HANG_GUARD, || {
            attempts += 1;
            recover(&Value::Unit, 1)
        })
        .expect_err("invalid storage handle must fail");
        assert!(!conditional::is_contention_error(&error));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn concurrent_claim_fixture_stops_at_its_retry_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held-writer.db");
        let handle = open_kv(path.to_str().unwrap()).unwrap();
        let locked = rusqlite::Connection::open(&path).unwrap();
        locked.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut attempts = 0;
        let error = retry_test_contention(Duration::ZERO, || {
            attempts += 1;
            recover(&handle, 1)
        })
        .expect_err("a held writer must exhaust the zero retry budget");
        locked.execute_batch("ROLLBACK").unwrap();
        assert!(conditional::is_contention_error(&error));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn concurrent_claim_fixture_recovery_handles_a_busy_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery-contention.db");
        let handle = open_kv(path.to_str().unwrap()).unwrap();
        set_sqlite_test_time(&handle, 100);
        let (id, pending) = fixture(&handle, "pending");
        retry_test_contention(HANG_GUARD, || {
            claim(
                &handle,
                "jobs:pending:05:",
                "jobs:pending:05:~",
                "fixture",
                60_000,
            )
        })
        .unwrap()
        .unwrap();
        expire(&handle, &id);
        let locked = rusqlite::Connection::open(&path).unwrap();
        locked.execute_batch("BEGIN IMMEDIATE").unwrap();
        let shared = get_sqlite_kv(&handle).unwrap();
        // Hold both locks in this thread. Release each only after the worker
        // path reports that precise kind of contention, not after a delay.
        let mut local = Some(shared.lock().unwrap());
        let mut observed_sqlite = false;
        let recovery = retry_test_contention(HANG_GUARD, || {
            let result = recover(&handle, 1);
            if let Err(error) = &result {
                match conditional::contention_label(error) {
                    Some("local_busy") => drop(local.take()),
                    Some("busy") if !observed_sqlite => {
                        assert!(local.is_none(), "writer reached before the store lock");
                        locked.execute_batch("ROLLBACK").unwrap();
                        observed_sqlite = true;
                    }
                    _ => {}
                }
            }
            result
        });
        assert!(local.is_none() && observed_sqlite);
        let counts = recovery.unwrap();
        assert_eq!((counts.requeued, counts.unknown), (1, 0));
        assert!(retry_test_contention(HANG_GUARD, || get(&handle, &id))
            .unwrap()
            .is_none());
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::String(owner) if owner == id));
        assert_eq!(
            retry_test_contention(HANG_GUARD, || recover(&handle, 1))
                .unwrap()
                .requeued,
            0
        );
    }

    fn concurrency(url: &str) {
        let handle = open_kv(url).unwrap();
        let (id, _) = fixture(&handle, "pending");
        let barrier = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let url = url.to_owned();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let handle = open_kv(&url).unwrap();
                    barrier.wait();
                    retry_test_contention(HANG_GUARD, || {
                        claim(
                            &handle,
                            "jobs:pending:05:",
                            "jobs:pending:05:~",
                            &format!("worker-{n}"),
                            60_000,
                        )
                    })
                    .unwrap()
                    .map(|claim| (claim.id, claim.token))
                })
            })
            .collect();
        let winners: Vec<_> = threads
            .into_iter()
            .filter_map(|t| t.join().unwrap())
            .collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].0, id);
        assert_eq!(
            retry_test_contention(HANG_GUARD, || get(&handle, &id))
                .unwrap()
                .unwrap()
                .token,
            winners[0].1
        );
        expire(&handle, &id);
        assert_eq!(
            retry_test_contention(HANG_GUARD, || recover(&handle, 1))
                .unwrap()
                .requeued,
            1
        );
        kv_del(&handle, &get_pending(&handle, &id)).unwrap();
    }
    fn get_pending(handle: &Value, id: &str) -> String {
        text(&state(handle, id), "pending_key").unwrap().to_owned()
    }
    #[test]
    fn sqlite_concurrent_claims() {
        let dir = tempfile::tempdir().unwrap();
        concurrency(dir.path().join("leases.db").to_str().unwrap());
    }
    tokio::task_local! {
        static BEGIN_TIMEOUT: std::cell::Cell<Option<i64>>;
    }

    fn busy_timeout(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap()
    }

    // A blocked BEGIN never reaches the transaction callback. Observe the
    // setting under the store lock just before SQLite tries to take the writer.
    pub(super) fn observe_begin(conn: &Connection) {
        let _ = BEGIN_TIMEOUT.try_with(|sample| sample.set(Some(busy_timeout(conn))));
    }

    fn check_begin<T>(run: impl FnOnce() -> T) -> T {
        BEGIN_TIMEOUT.sync_scope(std::cell::Cell::new(None), || {
            let result = run();
            assert_eq!(
                BEGIN_TIMEOUT.with(|sample| sample.get()),
                Some(0),
                "busy timeout at BEGIN IMMEDIATE"
            );
            result
        })
    }

    #[test]
    fn sqlite_contention_is_bounded_and_timeout_restored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leases.db");
        let handle = open_kv(path.to_str().unwrap()).unwrap();
        set_sqlite_test_time(&handle, 100);
        let (id, _) = fixture(&handle, "pending");
        let claim = retry_test_contention(HANG_GUARD, || {
            claim(
                &handle,
                "jobs:pending:05:",
                "jobs:pending:05:~",
                "fixture",
                60_000,
            )
        })
        .unwrap()
        .unwrap();
        let shared = get_sqlite_kv(&handle).unwrap();
        let guard = shared.lock().unwrap();
        // A held store lock is labelled retryable contention, not a generic
        // storage failure.
        let expect = |result: Result<()>, label: &str| {
            let error = result
                .expect_err("contended operation must fail")
                .to_string();
            assert!(
                error.contains(&format!("({label})")),
                "expected {label} contention, got: {error}"
            );
            assert!(conditional::is_contention_error(
                &IntentError::runtime_error(error)
            ));
        };
        expect(
            renew(&handle, &id, &claim.token, 60_000).map(|_| ()),
            "local_busy",
        );
        expect(recover(&handle, 1).map(|_| ()), "local_busy");
        // Configure a distinctive prior value and inspect SQLite itself,
        // including during a successful BEGIN, rather than timing the caller.
        let prior = 987_i64;
        guard
            .conn
            .pragma_update(None, "busy_timeout", prior)
            .unwrap();
        drop(guard);
        let timeout = || busy_timeout(&shared.lock().unwrap().conn);
        let effective = check_begin(|| {
            retry_test_contention(HANG_GUARD, || {
                transaction(&handle, |store| Ok(busy_timeout(store.sql.unwrap())))
            })
        })
        .unwrap();
        assert_eq!(effective, 0);
        assert_eq!(timeout(), prior);
        let other = Connection::open(path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let renew_claim = || renew(&handle, &id, &claim.token, 60_000);
        let blocked = |attempt: &dyn Fn() -> Result<()>| {
            check_begin(|| {
                let limit = std::time::Instant::now() + HANG_GUARD;
                loop {
                    let result = attempt();
                    if result
                        .as_ref()
                        .is_err_and(|e| conditional::contention_label(e) == Some("local_busy"))
                    {
                        assert!(std::time::Instant::now() < limit, "store stayed locked");
                        std::thread::yield_now();
                        continue;
                    }
                    expect(result, "busy");
                    break;
                }
            });
            assert_eq!(timeout(), prior);
        };
        blocked(&|| renew_claim().map(|_| ()));
        blocked(&|| recover(&handle, 1).map(|_| ()));
        other.execute_batch("ROLLBACK").unwrap();
        assert!(check_begin(|| retry_test_contention(HANG_GUARD, renew_claim)).unwrap());
        assert_eq!(timeout(), prior);
    }
    // Intercept the real commit after the reads and TIME sample. Forward
    // the exact server reply unless the test deliberately loses the ACK.
    // Commit replies: `:1` committed, `:0` a guard no longer matched.
    const COMMITTED: &[u8] = b":1\r\n";
    const REJECTED: &[u8] = b":0\r\n";
    enum ExecFault {
        Pass,
        ExpireAuthorization { key: String, deadline: i64 },
        LoseAck,
        InvalidAck(&'static [u8]),
        LoseScriptLoad,
        AtQueueRead(Vec<u8>, Box<dyn FnOnce() + Send>),
        Compete(Box<dyn FnOnce() + Send>),
        LoseAckAfter(Box<dyn FnOnce() + Send>),
    }
    impl ExecFault {
        fn expire(claim: &Claim) -> Self {
            Self::ExpireAuthorization {
                key: auth_key(&claim.id),
                deadline: claim.deadline_ms,
            }
        }
    }
    fn resp_frame(reader: &mut impl std::io::BufRead) -> std::io::Result<Vec<u8>> {
        let mut raw = Vec::new();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        match raw[0] {
            b'*' | b'$' => {
                let n: i64 = std::str::from_utf8(&raw[1..raw.len() - 2])
                    .unwrap()
                    .parse()
                    .unwrap();
                if n >= 0 {
                    if raw[0] == b'*' {
                        for _ in 0..n {
                            raw.extend(resp_frame(reader)?);
                        }
                    } else {
                        let start = raw.len();
                        raw.resize(start + n as usize + 2, 0);
                        reader.read_exact(&mut raw[start..])?;
                    }
                }
            }
            _ => {}
        }
        Ok(raw)
    }
    fn exec_proxy(url: &str, fault: ExecFault) -> (Value, std::thread::JoinHandle<Vec<u8>>) {
        use std::io::{BufReader, Write};
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let upstream_url = reqwest::Url::parse(url).unwrap();
        let mut proxy_url = upstream_url.clone();
        proxy_url.set_host(Some("127.0.0.1")).unwrap();
        proxy_url.set_port(Some(address.port())).unwrap();
        // Load the script first so the proxy sees exactly one commit EVALSHA
        // (no NOSCRIPT round trip) per transaction.
        let mut direct = redis::Client::open(url).unwrap().get_connection().unwrap();
        let hash = COMMIT.prepare_invoke().load(&mut direct).unwrap();
        let commit_prefix = redis::cmd("EVALSHA").arg(&hash).get_packed_command();
        let commit_prefix =
            commit_prefix[commit_prefix.iter().position(|&b| b == b'\n').unwrap() + 1..].to_vec();
        let thread = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            client.set_nonblocking(false).unwrap();
            client.set_read_timeout(Some(HANG_GUARD)).unwrap();
            client.set_write_timeout(Some(HANG_GUARD)).unwrap();
            let mut upstream = TcpStream::connect((
                upstream_url.host_str().unwrap(),
                upstream_url.port().unwrap_or(6379),
            ))
            .unwrap();
            upstream.set_read_timeout(Some(HANG_GUARD)).unwrap();
            upstream.set_write_timeout(Some(HANG_GUARD)).unwrap();
            let mut requests = BufReader::new(client.try_clone().unwrap());
            let mut responses = BufReader::new(upstream.try_clone().unwrap());
            // Migration continues after the first guarded write. In these
            // read-interleaving tests the caller ends the exchange with PING.
            let until_ping = matches!(fault, ExecFault::AtQueueRead(..));
            let mut fault = fault;
            loop {
                let request = resp_frame(&mut requests).unwrap();
                let is_exec = request
                    .windows(commit_prefix.len())
                    .any(|window| window == commit_prefix.as_slice());
                if is_exec && matches!(fault, ExecFault::LoseScriptLoad) {
                    // Get a real NOSCRIPT without flushing other databases' script cache.
                    let miss = redis::cmd("EVALSHA")
                        .arg("absent")
                        .arg(0)
                        .get_packed_command();
                    upstream.write_all(&miss).unwrap();
                    let reply = resp_frame(&mut responses).unwrap();
                    assert!(reply.starts_with(b"-NOSCRIPT"));
                    client.write_all(&reply).unwrap();
                    let load = resp_frame(&mut requests).unwrap();
                    assert!(load.starts_with(b"*3\r\n$6\r\nSCRIPT\r\n$4\r\nLOAD\r\n"));
                    upstream.write_all(&load).unwrap();
                    return resp_frame(&mut responses).unwrap(); // Drop LOAD's reply, not EVALSHA's.
                }
                if is_exec {
                    if let ExecFault::ExpireAuthorization { key, deadline } = &fault {
                        // EVALSHA has already been assembled using the live token.
                        // Expire only that key. The primary, lease and due index
                        // must not change and cannot cause a spurious conflict.
                        let expires: i64 = redis::cmd("PEXPIRETIME")
                            .arg(key)
                            .query(&mut direct)
                            .unwrap();
                        assert_eq!(expires, *deadline);
                        assert!(redis::cmd("PEXPIREAT")
                            .arg(key)
                            .arg(1)
                            .query::<bool>(&mut direct)
                            .unwrap());
                        assert!(!redis::cmd("EXISTS")
                            .arg(key)
                            .query::<bool>(&mut direct)
                            .unwrap());
                    }
                }
                if matches!(&fault,ExecFault::AtQueueRead(key,_) if request.windows(key.len()).any(|w|w==key))
                {
                    if let ExecFault::AtQueueRead(_, publish) =
                        std::mem::replace(&mut fault, ExecFault::Pass)
                    {
                        publish();
                    }
                }
                let competing = is_exec && matches!(fault, ExecFault::Compete(_));
                if competing {
                    if let ExecFault::Compete(submit) =
                        std::mem::replace(&mut fault, ExecFault::Pass)
                    {
                        submit(); // Run the competing writer after prefetch, before commit.
                    }
                }
                upstream.write_all(&request).unwrap();
                let response = resp_frame(&mut responses).unwrap();
                if competing {
                    assert_eq!(response, REJECTED);
                    client.write_all(&response).unwrap();
                    continue; // The loser must confirm the winner through a fenced read.
                }
                if is_exec {
                    if let ExecFault::LoseAckAfter(action) = fault {
                        assert_eq!(response, COMMITTED);
                        action();
                        return response;
                    }
                }
                if let (true, ExecFault::InvalidAck(reply)) = (is_exec, &fault) {
                    client.write_all(reply).unwrap();
                    return response;
                }
                if is_exec && matches!(fault, ExecFault::LoseAck) {
                    return response; // Drop the successful reply and connection.
                }
                client.write_all(&response).unwrap();
                if until_ping {
                    if request == redis::cmd("PING").get_packed_command() {
                        return response;
                    }
                    continue;
                }
                if is_exec {
                    // A commit leaves no transaction state to clean up; any
                    // retry must hit a closed connection.
                    return response;
                }
            }
        });
        // Intercept only the first socket. Reconnection belongs to the actual
        // store, so a lost ACK must not send the next lookup to a spent proxy.
        let handle = open_kv(url).unwrap();
        let client = crate::stdlib::redis_tls::client(proxy_url.as_str()).unwrap();
        let proxied = crate::stdlib::redis_tls::connection(&client, HANG_GUARD).unwrap();
        let store = get_redis_kv(&handle).unwrap();
        let mut store = store.lock().unwrap();
        let RedisSocket::Job {
            state: transport::JobState::Ready(socket),
            ..
        } = &mut store.conn
        else {
            unreachable!()
        };
        **socket = proxied;
        (handle, thread)
    }
    fn redis_fixture() -> (String, Value) {
        // These disposable-DB contracts run serially. A fresh database must
        // not inherit another test's process-local contention window.
        LAST_CLAIM_CONTENTION_MS.store(i64::MIN / 2, std::sync::atomic::Ordering::Relaxed);
        let url = std::env::var("NTNT_RETENTION_TEST_REDIS").unwrap();
        let handle = open_kv(&url).unwrap();
        conditional::redis_call(&handle, |conn| redis::cmd("FLUSHDB").query::<()>(conn)).unwrap();
        (url, handle)
    }
    #[tokio::test]
    async fn rate_charge_validates_the_integer_inside_resp3_attributes() {
        use crate::stdlib::redis_test_server::{commands, controlled};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        controlled(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("redis://{}/0", listener.local_addr().unwrap());
            let client = tokio::task::spawn_blocking(move || {
                let store = open_job_reader(&url).unwrap();
                let charge = || rate::charge(store.value(), "jobs:ratelimit:Test:0", 120);
                [charge(), charge(), charge()]
            });
            let (mut peer, _) = listener.accept().await.unwrap();
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
            for reply in [":2", ":0", "+2"] {
                commands(&mut peer, &["EVALSHA"]).await;
                let frame = format!("|1\r\n+source\r\n+primary\r\n{reply}\r\n");
                peer.write_all(frame.as_bytes()).await.unwrap();
            }
            let [count, zero, text] = client.await.unwrap();
            assert_eq!(count.unwrap(), 2);
            assert!(zero.is_err());
            assert!(text.is_err());
        })
        .await;
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_rate_charge_rejects_ambiguous_integers_without_writing() {
        let (_, h) = redis_fixture();
        let key = "jobs:ratelimit:Large:0";
        for raw in [
            "9007199254740993",
            r#"{"__ntnt_t":"int","v":9007199254740993}"#,
        ] {
            conditional::redis_call(&h, |conn| conn.set::<_, _, ()>(key, raw)).unwrap();
            let undo = rate::undo(&h, key, 120);
            let stored: String = conditional::redis_call(&h, |conn| conn.get(key)).unwrap();
            assert_eq!(stored, raw);
            let message = undo.unwrap_err().to_string();
            assert!(message.contains("undo") && message.contains(key));
            assert!(!message.contains(raw));
        }
        // A successful charge must itself remain exactly reversible.
        let max = (1_i64 << 53) - 1;
        kv_set(&h, key, &Value::Int(max - 1), None).unwrap();
        assert_eq!(rate::charge(&h, key, 120).unwrap(), max);
        assert!(rate::charge(&h, key, 120).is_err());
        rate::undo(&h, key, 120).unwrap();
        assert!(matches!(kv_get(&h, key).unwrap(), Value::Int(n) if n == max - 1));
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_rate_charge_repairs_missing_expiry_and_preserves_a_live_deadline() {
        let (_, h) = redis_fixture();
        let key = "jobs:ratelimit:Test:0";
        let expiry = || {
            conditional::redis_call(&h, |conn| {
                redis::cmd("PEXPIRETIME").arg(key).query::<i64>(conn)
            })
            .unwrap()
        };
        // Simulate a lost acknowledgement before the old separate EXPIRE.
        kv_set(&h, key, &Value::Int(1), None).unwrap();
        assert_eq!(expiry(), -1);
        assert_eq!(rate::charge(&h, key, u32::MAX.into()).unwrap(), 2);
        let at = expiry();
        assert!(at > 0, "charge left a persistent rate key");
        assert_eq!(rate::charge(&h, key, 120).unwrap(), 3);
        assert_eq!(expiry(), at);
        rate::undo(&h, key, 120).unwrap();
        assert_eq!(expiry(), at);
        assert!(matches!(kv_get(&h, key).unwrap(), Value::Int(2)));
        kv_del(&h, key).unwrap();
        rate::undo(&h, key, 120).unwrap();
        assert_eq!(expiry(), -2);
        assert_eq!(rate::charge(&h, key, u32::MAX.into()).unwrap(), 1);
        assert!(expiry() > 0);
        kv_set(&h, key, &Value::Int(-1), None).unwrap();
        assert!(rate::charge(&h, key, 120).is_err());
        assert!(matches!(kv_get(&h, key).unwrap(), Value::Int(-1)));
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_shared_indexes_do_not_fence_unrelated_transactions() {
        // #228: another process adding or removing a different job's ready or
        // due member must not abort this job's transaction.
        let (url, handle) = redis_fixture();
        let other = open_kv(&url).unwrap();
        let (id, _) = fixture(&handle, "pending");
        let mut calls = 0;
        let conflicts_before = conditional::redis_transaction_conflicts();
        transaction(&handle, |store| {
            calls += 1;
            let lease = store.lease(&id)?;
            assert!(lease.is_none());
            store.index()?;
            store.ready_index()?;
            if calls == 1 {
                conditional::redis_call(&other, |conn| {
                    redis::pipe()
                        .cmd("ZADD")
                        .arg(READY)
                        .arg(0)
                        .arg("jobs:pending:05:0000000000:unrelated")
                        .ignore()
                        .cmd("ZADD")
                        .arg(DUE)
                        .arg(1)
                        .arg("jobs:lease_due:unrelated")
                        .ignore()
                        .query::<()>(conn)
                })
                .map_err(err)?;
            }
            let value = store.snapshot(&Value::String("ok".into()))?;
            store.put("index:unrelated:result", &value)
        })
        .unwrap();
        assert_eq!(calls, 1, "shared index writes must not conflict");
        assert_eq!(conditional::redis_transaction_conflicts(), conflicts_before);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_read_only_transaction_leaves_no_fence() {
        // get() reads a lease but writes nothing, so it must not run a
        // commit, and a later change to that lease must not abort the next,
        // unrelated transaction on the same connection.
        let (url, handle) = redis_fixture();
        let other = open_kv(&url).unwrap();
        fixture(&handle, "pending");
        let claim = take(&handle);
        assert!(get(&handle, &claim.id).unwrap().is_some());
        kv_set(
            &other,
            &lease_key(&claim.id),
            &Value::String("x".into()),
            None,
        )
        .unwrap();
        let conflicts_before = conditional::redis_transaction_conflicts();
        let mut calls = 0;
        transaction(&handle, |store| {
            calls += 1;
            let value = store.snapshot(&Value::String("ok".into()))?;
            store.put("watch:leftover:result", &value)
        })
        .unwrap();
        assert_eq!(calls, 1, "a read-only transaction left a fence behind");
        assert_eq!(conditional::redis_transaction_conflicts(), conflicts_before);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_corrupt_ready_index_does_not_block_lease_maintenance() {
        let (_, handle) = redis_fixture();
        let (id, _) = fixture(&handle, "pending");
        let claim = take(&handle);
        conditional::redis_call(&handle, |conn| {
            redis::cmd("SET")
                .arg(READY)
                .arg("wrong-type")
                .query::<()>(conn)
        })
        .unwrap();
        assert!(renew(&handle, &id, &claim.token, 60_000).unwrap());
        assert_eq!(recover(&handle, 64).unwrap().requeued, 0);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_claim_spread_stays_in_head_priority() {
        let (_, handle) = redis_fixture();
        let mut head = std::collections::HashSet::new();
        for n in 0..5 {
            let key = format!("jobs:pending:04:{n:010}:head-{n}");
            kv_set(&handle, &key, &Value::String(format!("head-{n}")), None).unwrap();
            head.insert(key);
        }
        for n in 0..5 {
            let key = format!("jobs:pending:06:{n:010}:later-{n}");
            kv_set(&handle, &key, &Value::String(format!("later-{n}")), None).unwrap();
        }
        let oldest = conditional::redis_call(&handle, |conn| {
            ready_candidate(
                conn,
                "jobs:pending:00:",
                "jobs:pending:99:~",
                1,
                "0000000004",
            )
        })
        .unwrap();
        assert_eq!(oldest.as_deref(), Some("jobs:pending:04:0000000000:head-0"));
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let pick = conditional::redis_call(&handle, |conn| {
                ready_candidate(
                    conn,
                    "jobs:pending:00:",
                    "jobs:pending:99:~",
                    CLAIM_SPREAD,
                    "0000000004",
                )
            })
            .unwrap()
            .unwrap();
            assert!(head.contains(&pick), "spread crossed priority: {pick}");
            seen.insert(pick);
        }
        assert!(seen.len() > 1, "contended claims must spread across jobs");
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_claim_does_not_scan_unrelated_history() {
        let (_, handle) = redis_fixture();
        for n in 0..1_000 {
            kv_set(
                &handle,
                &format!("jobs:data:history-{n}"),
                &Value::String("completed".into()),
                None,
            )
            .unwrap();
        }
        assert!(claim(
            &handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker-a",
            60_000,
        )
        .unwrap()
        .is_none());
        fixture(&handle, "pending");
        conditional::redis_call(&handle, |conn| {
            redis::cmd("CONFIG").arg("RESETSTAT").query::<()>(conn)
        })
        .unwrap();

        assert!(take(&handle).id.len() > 1);
        let stats: String = conditional::redis_call(&handle, |conn| {
            redis::cmd("INFO").arg("commandstats").query(conn)
        })
        .unwrap();
        assert!(!stats.contains("cmdstat_scan:"), "claim used SCAN: {stats}");
        assert!(!stats.contains("cmdstat_keys:"), "claim used KEYS: {stats}");
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_ready_index_tracks_claim_recovery_and_migration() {
        let (_, handle) = redis_fixture();
        let (id, pending) = fixture(&handle, "pending");
        let indexed = |handle: &Value, pending: &str| {
            conditional::redis_call(handle, |conn| {
                redis::cmd("ZSCORE")
                    .arg(READY)
                    .arg(pending)
                    .query::<Option<f64>>(conn)
            })
            .unwrap()
            .is_some()
        };
        assert!(indexed(&handle, &pending));

        let claimed = take(&handle);
        assert_eq!(claimed.id, id);
        assert!(!indexed(&handle, &pending));
        expire(&handle, &id);
        assert_eq!(recover(&handle, 1).unwrap().requeued, 1);
        assert!(indexed(&handle, &pending));

        // Simulate an upgrade from a deployment that predates the ready index.
        conditional::redis_call(&handle, |conn| {
            redis::pipe()
                .del(READY)
                .del(READY_INITIALIZED)
                .query::<()>(conn)
        })
        .unwrap();
        assert_eq!(take(&handle).id, id);
        assert!(!indexed(&handle, &pending));

        // Losing the derived index while retaining its marker must rebuild it.
        let (next_id, next_pending) = fixture(&handle, "pending");
        assert!(indexed(&handle, &next_pending));
        conditional::redis_call(&handle, |conn| {
            redis::cmd("DEL").arg(READY).query::<()>(conn)
        })
        .unwrap();
        assert_eq!(take(&handle).id, next_id);
    }
    // A bystander must finish at the actual wait site, before the caller can
    // retry. Check the gate before entering the transaction to catch a deadlock.
    fn bystander(handle: &Value) {
        drop(
            REDIS_TRANSACTION_GATE
                .try_lock()
                .expect("retry held the transaction gate"),
        );
        assert!(transaction(handle, |store| store.now()).unwrap() > 0);
    }

    fn hold_migration<T>(url: &str, shared: Option<Value>, run: impl FnOnce() -> T) -> T {
        let other = open_kv(url).unwrap();
        conditional::redis_call(&other, |conn| {
            redis::cmd("DEL").arg(READY_INITIALIZED).query::<()>(conn)?;
            redis::cmd("ZREM")
                .arg(READY)
                .arg(READY_SENTINEL)
                .query::<()>(conn)?;
            // Only the observer below may expire the other migrator's lock.
            redis::cmd("SET")
                .arg(READY_MIGRATION_LOCK)
                .arg("other")
                .query::<()>(conn)
        })
        .unwrap();
        let observed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = observed.clone();
        let result = controlled(
            move |elapsed, delay| {
                assert_eq!(delay, Duration::from_millis(25));
                assert_eq!(elapsed, delay, "failed to re-elect after lock expiry");
                bystander(&other);
                if let Some(handle) = &shared {
                    let shared = get_redis_kv(handle).unwrap();
                    assert!(
                        shared.try_lock().is_ok(),
                        "migration wait monopolized the shared worker handle"
                    );
                }
                conditional::redis_call(&other, |conn| {
                    assert!(!ready_index_initialized(conn)?);
                    let owner: String = redis::cmd("GET").arg(READY_MIGRATION_LOCK).query(conn)?;
                    assert_eq!(owner, "other");
                    assert!(redis::cmd("PEXPIREAT")
                        .arg(READY_MIGRATION_LOCK)
                        .arg(1)
                        .query::<bool>(conn)?);
                    Ok(())
                })
                .unwrap();
                seen.set(true);
            },
            || gated_io(run),
        );
        assert!(observed.get(), "migration skipped the other owner's lock");
        result
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_ready_migration_waits_and_reelects() {
        let (url, handle) = redis_fixture();
        hold_migration(&url, None, || {
            conditional::redis_call(&handle, ensure_ready_index)
        })
        .unwrap();
        assert!(conditional::redis_call(&handle, ready_index_initialized).unwrap());
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_migration_wait_does_not_hold_transaction_gate() {
        let (url, handle) = redis_fixture();
        let (id, _) = fixture(&handle, "pending");
        let claim = hold_migration(&url, Some(handle.clone()), || take(&handle));
        assert_eq!(claim.id, id);
        assert!(conditional::redis_call(&handle, ready_index_initialized).unwrap());
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_owned_valkey_handle_unregisters_on_drop() {
        let (url, _) = redis_fixture();
        let valkey_url = url.replacen("redis://", "valkey://", 1);
        let owned = crate::stdlib::kv::open_owned_kv(&valkey_url, HANG_GUARD).unwrap();
        let handle = owned.value().clone();
        assert!(matches!(
            &handle,
            Value::Map(map) if matches!(map.get("_backend"), Some(Value::String(name)) if name == "valkey")
        ));
        assert!(get_redis_kv(&handle).is_ok());
        drop(owned);
        assert!(get_redis_kv(&handle).is_err());
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_claim_prunes_stale_ready_members() {
        let (_, handle) = redis_fixture();
        let (id, _) = fixture(&handle, "pending");
        let stale = "jobs:pending:05:0000000000:-stale";
        conditional::redis_call(&handle, |conn| {
            let mut tx = redis::pipe();
            for n in 0..1300 {
                tx.cmd("ZADD")
                    .arg(READY)
                    .arg(0)
                    .arg(format!("{stale}-{n:03}"))
                    .ignore();
            }
            tx.query::<()>(conn)
        })
        .unwrap();

        assert!(claim(
            &handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker-bounded-stale-cleanup",
            60_000,
        )
        .unwrap()
        .is_none());
        assert_eq!(take(&handle).id, id);
        let remaining: usize = conditional::redis_call(&handle, |conn| {
            redis::cmd("ZCOUNT")
                .arg(READY)
                .arg("-inf")
                .arg("+inf")
                .query(conn)
        })
        .unwrap();
        assert_eq!(remaining, 1, "only the persistent sentinel should remain");
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_claim_recompares_heads_after_pruning_stale_immediate() {
        let (_, handle) = redis_fixture();
        let stale = "jobs:pending:05:00000000000000000000:gone";
        let due = "jobs:pending:05:s00000000000000000001:scheduled";
        let later = "jobs:pending:05:00000000000000000004:immediate";
        for key in [due, later] {
            kv_set(&handle, key, &Value::String("live".into()), None).unwrap();
        }
        let pick = conditional::redis_call(&handle, |conn| {
            redis::cmd("ZADD")
                .arg(READY)
                .arg(0)
                .arg(stale)
                .query::<()>(conn)?;
            ready_candidate(
                conn,
                "jobs:pending:05:",
                "jobs:pending:05:~",
                1,
                "00000000000000000005",
            )
        })
        .unwrap();
        assert_eq!(pick.as_deref(), Some(due));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_ready_claim_preserves_order_bounds_and_legacy_prefix() {
        let (_, handle) = redis_fixture();
        let (id_a, pending_a) = fixture(&handle, "pending");
        let (id_b, pending_b) = fixture(&handle, "pending");
        let (first_id, first_pending) = if pending_a < pending_b {
            (id_a, pending_a)
        } else {
            (id_b, pending_b)
        };

        let exact = claim(
            &handle,
            &first_pending,
            &first_pending,
            "worker-exact",
            60_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(exact.id, first_id);

        let lower_band = "jobs:pending:04:0000000000:lower-band";
        kv_set(&handle, lower_band, &Value::String("owner".into()), None).unwrap();
        let claimed = super::super::kv_claim(
            &handle,
            "jobs:pending:05:",
            Some("jobs:pending:00:"),
            Some("jobs:pending:99:~"),
        )
        .unwrap()
        .unwrap();
        assert!(claimed.0.starts_with("jobs:pending:05:"));
        assert!(matches!(
            kv_get(&handle, lower_band).unwrap(),
            Value::String(_)
        ));
        let indexed: Option<f64> = conditional::redis_call(&handle, |conn| {
            redis::cmd("ZSCORE").arg(READY).arg(&claimed.0).query(conn)
        })
        .unwrap();
        assert!(indexed.is_none());
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_ready_wrong_type_cannot_partially_publish() {
        let (_, handle) = redis_fixture();
        conditional::redis_call(&handle, |conn| {
            redis::cmd("SET")
                .arg(READY)
                .arg("wrong-type")
                .query::<()>(conn)
        })
        .unwrap();
        let state_key = "jobs:data:wrong-ready-type";
        let pending = "jobs:pending:05:0000000000:wrong-ready-type";
        let next = Snapshot::prepare(
            &handle,
            &Value::Map(HashMap::from([
                ("status".into(), Value::String("pending".into())),
                ("id".into(), Value::String("wrong-ready-type".into())),
                ("pending_key".into(), Value::String(pending.into())),
                ("queue".into(), Value::String("mail".into())),
            ])),
        )
        .unwrap();
        let error = conditional::write(
            &handle,
            state_key,
            None,
            &next,
            None,
            "wrong-ready-type",
            &[],
            Some(pending),
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("(wrong_type)"));
        assert!(matches!(kv_get(&handle, state_key).unwrap(), Value::Unit));
        assert!(matches!(kv_get(&handle, pending).unwrap(), Value::Unit));
        assert!(!conditional::redis_call(&handle, |conn| {
            redis::cmd("EXISTS")
                .arg(READY_INITIALIZED)
                .query::<bool>(conn)
        })
        .unwrap());
    }
    fn check_backoff<T>(
        expected: u32,
        on_retry: impl Fn() + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        let pauses = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = pauses.clone();
        let result = controlled(
            move |_, delay| {
                let n = count.get();
                let base = Duration::from_millis(1 << n.min(3));
                assert!((base..=base * 2).contains(&delay));
                on_retry();
                count.set(n + 1);
            },
            run,
        );
        assert_eq!(pauses.get(), expected);
        result
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_transaction_serializes_32_worker_wave() {
        let (url, handle) = redis_fixture();
        let other = open_kv(&url).unwrap();
        kv_set(&handle, "retry:watch", &Value::Int(1), None).unwrap();
        let mut calls = 0;
        let conflicts_before = conditional::redis_transaction_conflicts();
        check_backoff(
            31,
            || {},
            || {
                transaction(&handle, |store| {
                    calls += 1;
                    let _ = store.read("retry:watch")?;
                    if calls < 32 {
                        // A different value each time: commit guards compare values,
                        // so rewriting the value that was read is not a conflict.
                        kv_set(&other, "retry:watch", &Value::Int(calls + 1), None).map_err(err)?;
                    }
                    let value = store.snapshot(&Value::String("committed".into()))?;
                    store.put("retry:result", &value)
                })
            },
        )
        .unwrap();
        assert_eq!(calls, 32);
        assert!(
            conditional::redis_transaction_conflicts() - conflicts_before >= 31,
            "each retried conflict must increment telemetry"
        );
        assert!(matches!(
            kv_get(&handle, "retry:result").unwrap(),
            Value::String(value) if value == "committed"
        ));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_transaction_retries_shared_handle_busy() {
        let (_, handle) = redis_fixture();
        let shared = get_redis_kv(&handle).unwrap();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (unlocked, ready) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let guard = shared.lock().unwrap();
            locked_tx.send(()).unwrap();
            blocked.recv_timeout(HANG_GUARD).unwrap();
            drop(guard);
            unlocked.send(()).unwrap();
        });
        locked_rx.recv_timeout(HANG_GUARD).unwrap();
        let now = controlled(
            move |elapsed, delay| {
                assert_eq!(delay, Duration::from_millis(1));
                assert!(elapsed < Duration::from_millis(250));
                if elapsed == Duration::from_millis(249) {
                    release.send(()).unwrap();
                    ready.recv_timeout(HANG_GUARD).unwrap();
                }
            },
            || transaction(&handle, |store| store.now()),
        )
        .unwrap();
        assert!(now > 0);
        holder.join().unwrap();
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_shared_handle_serializes_32_callers() {
        let (_, handle) = redis_fixture();
        let Value::Map(info) = &handle else { panic!() };
        let Value::String(url) = info.get("_url").unwrap() else {
            panic!()
        };
        let Value::Int(store_id) = info.get("_kv_store_id").unwrap() else {
            panic!()
        };
        let url = url.clone();
        let store_id = *store_id;
        let barrier = Arc::new(Barrier::new(33));
        let threads: Vec<_> = (0..32)
            .map(|_| {
                let url = url.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let handle = Value::Map(HashMap::from([
                        ("_backend".into(), Value::String("redis".into())),
                        ("_url".into(), Value::String(url)),
                        ("_kv_store_id".into(), Value::Int(store_id)),
                    ]));
                    barrier.wait();
                    for _ in 0..25 {
                        assert!(transaction(&handle, |store| store.now())? > 0);
                    }
                    Ok::<(), IntentError>(())
                })
            })
            .collect();
        barrier.wait();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_transaction_backoff_releases_local_gate() {
        let (url, handle) = redis_fixture();
        kv_set(&handle, "retry:gate", &Value::Int(0), None).unwrap();
        let competitor = open_kv(&url).unwrap();
        let unrelated = open_kv(&url).unwrap();
        let mut calls = 0;
        check_backoff(
            23,
            move || bystander(&unrelated),
            || {
                transaction(&handle, |store| {
                    calls += 1;
                    let _ = store.read("retry:gate")?;
                    if calls < 24 {
                        kv_set(&competitor, "retry:gate", &Value::Int(calls), None).map_err(err)?;
                    }
                    let value = store.snapshot(&Value::String("done".into()))?;
                    store.put("retry:gate:result", &value)
                })
            },
        )
        .unwrap();
        assert_eq!(calls, 24);
        assert!(
            matches!(kv_get(&handle, "retry:gate:result").unwrap(), Value::String(value) if value == "done")
        );
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_private_handles_serialize_local_transactions() {
        let (url, _) = redis_fixture();
        let barrier = Arc::new(Barrier::new(33));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let maximum = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..32)
            .map(|_| {
                let url = url.clone();
                let barrier = Arc::clone(&barrier);
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                std::thread::spawn(move || {
                    let handle = open_kv(&url)?;
                    barrier.wait();
                    transaction(&handle, |store| {
                        let concurrent =
                            active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        maximum.fetch_max(concurrent, std::sync::atomic::Ordering::SeqCst);
                        // A single-core scheduler may run every caller serially
                        // even without the gate. Check ownership inside the call.
                        assert!(matches!(
                            REDIS_TRANSACTION_GATE.try_lock(),
                            Err(std::sync::TryLockError::WouldBlock)
                        ));
                        active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        store.now()
                    })?;
                    Ok::<(), IntentError>(())
                })
            })
            .collect();
        barrier.wait();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        assert_eq!(maximum.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_shared_handle_wait_is_bounded_and_typed() {
        let (_, handle) = redis_fixture();
        let shared = get_redis_kv(&handle).unwrap();
        let _held = shared.lock().unwrap();
        expect_local_busy(|| transaction(&handle, |store| store.now()));
    }

    fn expect_local_busy<T>(operation: impl FnOnce() -> Result<T>) {
        let elapsed = std::rc::Rc::new(std::cell::Cell::new(Duration::ZERO));
        let observed = elapsed.clone();
        let error = controlled(
            move |now, delay| {
                assert_eq!(delay, Duration::from_millis(1));
                assert!(
                    now <= Duration::from_millis(250),
                    "exceeded handle wait budget"
                );
                observed.set(now);
            },
            operation,
        )
        .err()
        .expect("held handle unexpectedly acquired");
        assert_eq!(conditional::contention_label(&error), Some("local_busy"));
        assert_eq!(elapsed.get(), Duration::from_millis(250));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_call_serializes_32_conflicts() {
        let (_, handle) = redis_fixture();
        let mut calls = 0;
        let conflicts_before = conditional::redis_transaction_conflicts();
        let pong: String = check_backoff(
            31,
            || {},
            || {
                conditional::redis_call(&handle, |conn| {
                    calls += 1;
                    if calls < 32 {
                        return Err(redis::RedisError::from((
                            redis::ErrorKind::ResponseError,
                            "job state transaction conflicted; retry",
                        )));
                    }
                    redis::cmd("PING").query(conn)
                })
                .unwrap()
            },
        );
        assert_eq!(calls, 32);
        assert!(
            conditional::redis_transaction_conflicts() - conflicts_before >= 31,
            "each retried conflict must increment telemetry"
        );
        assert_eq!(pong, "PONG");
    }
    fn short_claim(handle: &Value) -> Claim {
        // Place the logical lease epoch beyond the test watchdog. Redis uses
        // wall time for PXAT, so only the proxy can expire the key mid-commit.
        let epoch =
            transaction(handle, |store| store.now()).unwrap() + HANG_GUARD.as_millis() as i64;
        let claim = REDIS_MS
            .sync_scope(epoch, || {
                claim(
                    handle,
                    "jobs:pending:05:",
                    "jobs:pending:05:~",
                    "worker-a",
                    700,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(claim.observed_now_ms, epoch);
        assert_eq!(claim.deadline_ms, epoch + 700);
        claim
    }

    fn recover_at_expiry(handle: &Value, claim: &Claim) -> RecoveryCounts {
        REDIS_MS
            .sync_scope(claim.deadline_ms, || recover(handle, 1))
            .unwrap()
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_late_initial_claim_keeps_recovery_but_not_authorization() {
        let (url, handle) = redis_fixture();
        let (id, pending) = fixture(&handle, "pending");
        // Intercept the claim, not cold readiness migration.
        conditional::redis_call(&handle, ensure_ready_index).unwrap();
        // Replay a stale read snapshot. The real commit runs after the
        // absolute deadline without delaying the TCP connection.
        let now = transaction(&handle, |store| store.now()).unwrap();
        let (proxy, thread) = exec_proxy(&url, ExecFault::Pass);
        let claim = gated_io(|| {
            REDIS_MS
                .sync_scope(now - 101, || {
                    claim(
                        &proxy,
                        "jobs:pending:05:",
                        "jobs:pending:05:~",
                        "late-worker",
                        100,
                    )
                })
                .unwrap()
                .unwrap()
        });
        assert_eq!(claim.deadline_ms, now - 1);
        let response = thread.join().unwrap();
        assert_eq!(response, COMMITTED);
        assert_eq!(claim.id, id);
        assert!(matches!(
            kv_get(&handle, &auth_key(&id)).unwrap(),
            Value::Unit
        ));
        assert_eq!(
            get(&handle, &id).unwrap().unwrap().deadline_ms,
            claim.deadline_ms
        );
        assert_eq!(kv_ttl(&handle, &lease_key(&id)).unwrap(), None);
        assert_eq!(kv_ttl(&handle, DUE).unwrap(), None);
        assert!(!renew(&handle, &id, &claim.token, 60_000).unwrap());
        assert!(!write(
            &handle,
            &claim,
            &next(&handle, &claim, "active"),
            true
        ));
        assert_eq!(recover(&handle, 1).unwrap().requeued, 1);
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::String(s) if s == id));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_authorization_token_and_absolute_deadline() {
        let (_, handle) = redis_fixture();
        let (id, _) = fixture(&handle, "pending");
        let claim = take(&handle);
        let check_auth = |deadline| {
            conditional::redis_call(&handle, |conn| {
                let token: String = redis::cmd("GET").arg(auth_key(&id)).query(conn)?;
                let expires: i64 = redis::cmd("PEXPIRETIME").arg(auth_key(&id)).query(conn)?;
                assert_eq!(token, claim.token);
                assert_eq!(expires, deadline);
                Ok(())
            })
            .unwrap()
        };
        check_auth(claim.deadline_ms);
        assert!(renew(&handle, &id, &claim.token, 120_000).unwrap());
        check_auth(get(&handle, &id).unwrap().unwrap().deadline_ms);
        for token in [Some("wrong-token"), None] {
            conditional::redis_call(&handle, |conn| {
                if let Some(token) = token {
                    redis::cmd("SET")
                        .arg(auth_key(&id))
                        .arg(token)
                        .query::<()>(conn)
                } else {
                    redis::cmd("DEL").arg(auth_key(&id)).query::<()>(conn)
                }
            })
            .unwrap();
            assert!(!renew(&handle, &id, &claim.token, 60_000).unwrap());
            assert!(!write(
                &handle,
                &claim,
                &next(&handle, &claim, "active"),
                true
            ));
            assert!(get(&handle, &id).unwrap().is_some());
        }
        assert!(write(
            &handle,
            &claim,
            &next(&handle, &claim, "cancelled"),
            false
        ));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_delayed_exec_cannot_publish_after_expiry() {
        let (url, handle) = redis_fixture();
        fixture(&handle, "pending");
        let claim = short_claim(&handle);
        let active = next(&handle, &claim, "active");
        assert!(write(&handle, &claim, &active, true));
        let completed = next(&handle, &claim, "completed");
        let (proxy, thread) = exec_proxy(&url, ExecFault::expire(&claim));
        let result = gated_io(|| {
            conditional::write(
                &proxy,
                &data_key(&claim.id),
                Some(&active),
                &completed,
                Some(60),
                &claim.id,
                &[],
                None,
                true,
            )
        });
        let response = thread.join().unwrap();
        assert_eq!(
            response, REJECTED,
            "expiry must reject the commit, not publish completion"
        );
        assert!(result.is_err());
        assert_eq!(
            conditional::read(&handle, &data_key(&claim.id)).unwrap(),
            Some(active)
        );
        assert!(get(&handle, &claim.id).unwrap().is_some());
        assert_eq!(recover_at_expiry(&handle, &claim).unknown, 1);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_renewal_cannot_restore_a_recovered_execution() {
        let (url, handle) = redis_fixture();
        let (id, pending) = fixture(&handle, "pending");
        let claim = short_claim(&handle);
        let active = next(&handle, &claim, "active");
        assert!(write(&handle, &claim, &active, true));
        let expiry = claim.deadline_ms;
        let remote = url.clone();
        // Pause the renewal after the live lease and authorization were read.
        // Recovery on a different connection must be able to commit first.
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::AtQueueRead(
                b"EVALSHA".to_vec(),
                Box::new(move || {
                    drop(
                        REDIS_TRANSACTION_GATE
                            .try_lock()
                            .expect("renewal held the transaction gate"),
                    );
                    let other = open_kv(&remote).unwrap();
                    let counts = REDIS_MS.sync_scope(expiry, || recover(&other, 1)).unwrap();
                    assert_eq!((counts.requeued, counts.unknown), (0, 1));
                }),
            ),
        );
        let conflicts = conditional::redis_transaction_conflicts();
        let renewed = gated_io(|| {
            REDIS_MS.sync_scope(expiry - 1, || renew(&proxy, &id, &claim.token, 60_000))
        });
        conditional::redis_call(&proxy, |conn| redis::cmd("PING").query::<String>(conn)).unwrap();
        assert_eq!(thread.join().unwrap(), b"+PONG\r\n");
        assert!(!renewed.unwrap());
        assert!(conditional::redis_transaction_conflicts() > conflicts);
        assert_eq!(
            text(&state(&handle, &id), "status"),
            Some("outcome_unknown")
        );
        assert!(get(&handle, &id).unwrap().is_none());
        assert!(matches!(
            kv_get(&handle, &auth_key(&id)).unwrap(),
            Value::Unit
        ));
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::Unit));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_fallback_keeper_renews_while_producer_holds_shared_socket() {
        let (url, h) = redis_fixture();
        let (id, _) = fixture(&h, "pending");
        let claim = claim(
            &h,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "fallback",
            120_000,
        )
        .unwrap()
        .unwrap();
        let active = next(&h, &claim, "active");
        assert!(write(&h, &claim, &active, true));
        let (arrived, ready) = std::sync::mpsc::channel();
        let (resume, held) = std::sync::mpsc::channel();
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::LoseAckAfter(Box::new(move || {
                arrived.send(()).unwrap();
                held.recv_timeout(HANG_GUARD).unwrap();
            })),
        );
        let store = get_redis_kv(&proxy).unwrap();
        let Value::Map(ref fields) = proxy else {
            panic!()
        };
        let Some(Value::Int(store_id)) = fields.get("_kv_store_id").cloned() else {
            panic!()
        };
        let producer = std::thread::spawn(move || {
            let peer = Value::Map(HashMap::from([
                ("_backend".into(), Value::String("redis".into())),
                ("_kv_store_id".into(), Value::Int(store_id)),
            ]));
            submit_unique(
                &peer,
                &uuid::Uuid::new_v4().to_string(),
                "jobs:unique:parallel",
            )
        });
        ready.recv_timeout(HANG_GUARD).unwrap();
        assert!(matches!(
            store.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        crate::stdlib::jobs::lease_tests::renew_during_production(&proxy, &claim);
        let lease = get(&h, &id).unwrap().unwrap();
        assert_eq!(lease.token, claim.token);
        assert!(lease.deadline_ms > claim.deadline_ms);
        let (expires, score, members): (i64, i64, usize) = conditional::redis_call(&h, |conn| {
            redis::pipe()
                .cmd("PEXPIRETIME")
                .arg(auth_key(&id))
                .cmd("ZSCORE")
                .arg(DUE)
                .arg(due_key(&id, &lease))
                .cmd("ZCARD")
                .arg(DUE)
                .query(conn)
        })
        .unwrap();
        assert_eq!(
            (expires, score, members),
            (lease.deadline_ms, lease.deadline_ms, 1)
        );
        assert_eq!(conditional::read(&h, &data_key(&id)).unwrap(), Some(active));
        resume.send(()).unwrap();
        assert_eq!(thread.join().unwrap(), COMMITTED);
        let _ = producer.join().unwrap();
        assert_eq!(kv_list(&h, Some("jobs:pending:")).unwrap().len(), 1);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_renewal_completes_while_an_unrelated_recovery_reply_is_held() {
        let (url, handle) = redis_fixture();
        let (id, pending) = fixture(&handle, "pending");
        let claim = short_claim(&handle);
        let active = next(&handle, &claim, "active");
        assert!(write(&handle, &claim, &active, true));
        let (other, _) = fixture(&handle, "pending");
        assert_eq!(take(&handle).id, other);
        expire(&handle, &other);

        // Only return from the proxy after renewal commits on another handle.
        // The recovery has committed, but its caller is still waiting for the reply.
        let remote = url.clone();
        let job = id.clone();
        let token = claim.token.clone();
        let now = claim.deadline_ms - 1;
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::LoseAckAfter(Box::new(move || {
                let keeper = open_kv(&remote).unwrap();
                assert!(matches!(
                    REDIS_TRANSACTION_GATE.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                let renewed =
                    gated_io(|| REDIS_MS.sync_scope(now, || renew(&keeper, &job, &token, 60_000)));
                assert!(renewed.unwrap());
            })),
        );
        let recovery = gated_io(|| recover(&proxy, 1));
        assert_eq!(thread.join().unwrap(), COMMITTED);
        assert!(recovery.is_err());
        assert_eq!(text(&state(&handle, &other), "status"), Some("pending"));
        let lease = get(&handle, &id).unwrap().unwrap();
        assert_eq!(lease.token, claim.token);
        assert_eq!(lease.deadline_ms, now + 60_000);
        let (expires, score, members): (i64, i64, usize) =
            conditional::redis_call(&handle, |conn| {
                redis::pipe()
                    .cmd("PEXPIRETIME")
                    .arg(auth_key(&id))
                    .cmd("ZSCORE")
                    .arg(DUE)
                    .arg(due_key(&id, &lease))
                    .cmd("ZCARD")
                    .arg(DUE)
                    .query(conn)
            })
            .unwrap();
        assert_eq!(
            (expires, score, members),
            (lease.deadline_ms, lease.deadline_ms, 1)
        );
        let counts = recover_at_expiry(&handle, &claim);
        assert_eq!((counts.requeued, counts.unknown), (0, 0));
        assert_eq!(
            conditional::read(&handle, &data_key(&id)).unwrap(),
            Some(active)
        );
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::Unit));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_delayed_exec_cannot_revive_expired_lease() {
        let (url, handle) = redis_fixture();
        fixture(&handle, "pending");
        let claim = short_claim(&handle);
        let (proxy, thread) = exec_proxy(&url, ExecFault::expire(&claim));
        // Sample just before expiry, so success would actually extend the lease.
        let result = gated_io(|| {
            REDIS_MS.sync_scope(claim.deadline_ms - 1, || {
                renew(&proxy, &claim.id, &claim.token, 60_000)
            })
        });
        let response = thread.join().unwrap();
        assert_eq!(response, REJECTED, "expiry must reject the renewal commit");
        assert!(result.is_err());
        assert_eq!(
            get(&handle, &claim.id).unwrap().unwrap().deadline_ms,
            claim.deadline_ms
        );
        assert_eq!(recover_at_expiry(&handle, &claim).requeued, 1);
        kv_del(&handle, &get_pending(&handle, &claim.id)).unwrap();
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_execution_receipts_validate_guards_at_commit() {
        let (url, handle) = redis_fixture();
        for status in ["active", "claimed"] {
            fixture(&handle, "pending");
            let claim = short_claim(&handle);
            let receipt = if status == "active" {
                let active = next(&handle, &claim, status);
                assert!(write(&handle, &claim, &active, true));
                active
            } else {
                claim.snapshot.clone()
            };
            assert!(write(&handle, &claim, &receipt, true));
            let (proxy, thread) = exec_proxy(&url, ExecFault::expire(&claim));
            let result = gated_io(|| {
                conditional::write(
                    &proxy,
                    &data_key(&claim.id),
                    Some(&claim.snapshot),
                    &receipt,
                    None,
                    &claim.id,
                    &[],
                    None,
                    true,
                )
            });
            assert!(
                !matches!(result, Ok(true)),
                "{status} receipt must run its commit fence"
            );
            assert_eq!(thread.join().unwrap(), REJECTED);
            assert!(!write(&handle, &claim, &receipt, true));
            let counts = recover_at_expiry(&handle, &claim);
            assert_eq!(
                (counts.requeued, counts.unknown),
                if status == "active" { (0, 1) } else { (1, 0) }
            );
            kv_del(&handle, &get_pending(&handle, &claim.id)).unwrap();
        }
    }
    fn submit_unique(handle: &Value, id: &str, key: &str) -> Result<Option<String>> {
        let ready = format!("jobs:pending:05:00000000000000000000:{id}");
        let next = Snapshot::prepare(
            handle,
            &Value::Map(HashMap::from([
                ("id".into(), Value::String(id.into())),
                ("status".into(), Value::String("pending".into())),
                ("pending_key".into(), Value::String(ready.clone())),
            ])),
        )?;
        gated_io(|| admit(handle, id, &ready, &next, Some((key, 315360000))))
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_operator_commit_loss_is_not_a_preflight_failure() {
        use crate::stdlib::jobs::outcome::perform;
        for (fault, committed) in [
            (ExecFault::LoseScriptLoad, false),
            (ExecFault::LoseAck, true),
            (ExecFault::InvalidAck(b"+unexpected\r\n"), true),
            (ExecFault::InvalidAck(b":2\r\n"), true),
        ] {
            let (url, handle) = redis_fixture();
            let id = "clear";
            let key = data_key(id);
            kv_set(&handle, &key, &Value::String("history".into()), None).unwrap();
            let old = conditional::read(&handle, &key).unwrap().unwrap();
            let (proxy, thread) = exec_proxy(&url, fault);
            let (result, decision) = perform(|| gated_io(|| delete_history(&proxy, id, &old)));
            assert!(result.is_err());
            let reply = thread.join().unwrap();
            assert_eq!(reply == COMMITTED, committed);
            assert_eq!(
                matches!(kv_get(&handle, &key).unwrap(), Value::Unit),
                committed
            );
            assert_eq!(
                decision.reason,
                committed.then_some("job_control_unconfirmed")
            );
        }
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_retry_between_clear_selection_and_commit_wins() {
        use crate::stdlib::jobs;
        let _guard = jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (url, handle) = redis_fixture();
        jobs::JOB_RUNTIME.reset();
        let Value::NativeFunction { func, .. } = jobs::init()["configure_queue"] else {
            panic!()
        };
        func(&[Value::Map(HashMap::from([(
            "store".into(),
            Value::String(url.clone()),
        )]))])
        .unwrap();
        let id = "clear-retry";
        let key = data_key(id);
        let dead = Value::Map(HashMap::from([
            ("id".into(), Value::String(id.into())),
            ("status".into(), Value::String("dead".into())),
        ]));
        kv_set(&handle, &key, &dead, None).unwrap();
        let old = conditional::read(&handle, &key).unwrap().unwrap();
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::Compete(Box::new(|| {
                assert!(matches!(
                    jobs::retry_job_by_id("clear-retry").unwrap(),
                    jobs::RetryResult::Requeued(_)
                ));
            })),
        );
        let current = gated_io(|| {
            assert!(!delete_history(&proxy, id, &old).unwrap());
            // Compete asserts the first script was rejected. Confirm the
            // winning primary and its readiness together in the next script.
            transaction(&proxy, |store| {
                store.fence = true;
                let Value::Map(live) = store.read(&key)?.unwrap().value() else {
                    panic!()
                };
                assert_eq!(text(&live, "status"), Some("pending"));
                let ready = text(&live, "pending_key").unwrap();
                assert!(matches!(store.read(ready)?.unwrap().value(), Value::String(s) if s == id));
                Ok(ready.to_owned())
            })
            .unwrap()
        });
        assert_eq!(thread.join().unwrap(), COMMITTED);
        let score: Option<f64> = conditional::redis_call(&handle, |conn| {
            redis::cmd("ZSCORE").arg(READY).arg(&current).query(conn)
        })
        .unwrap();
        assert_eq!(score, Some(0.0));
        jobs::JOB_RUNTIME.reset();
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_competing_producer_wins_before_commit() {
        let (url, handle) = redis_fixture();
        let key = "jobs:unique:race";
        let loser = uuid::Uuid::new_v4().to_string();
        let winner = uuid::Uuid::new_v4().to_string();
        let other = url.clone();
        let id = winner.clone();
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::Compete(Box::new(move || {
                assert_eq!(
                    submit_unique(&open_kv(&other).unwrap(), &id, key).unwrap(),
                    None
                );
            })),
        );
        let outcome = submit_unique(&proxy, &loser, key);
        assert_eq!(thread.join().unwrap(), COMMITTED);
        assert_eq!(outcome.unwrap(), Some(winner.clone()));
        assert_eq!(take(&handle).id, winner);
        assert!(matches!(
            kv_get(&handle, &data_key(&loser)).unwrap(),
            Value::Unit
        ));
        assert!(kv_list(&handle, Some("jobs:pending:")).unwrap().is_empty());
    }

    #[test]
    #[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
    fn redis_lost_script_load_is_not_a_child_commit() {
        let (url, h) = redis_fixture();
        let (proxy, thread) = exec_proxy(&url, ExecFault::LoseScriptLoad);
        let id = uuid::Uuid::new_v4().to_string();
        let (result, decision) = crate::stdlib::jobs::outcome::perform(|| {
            submit_unique(&proxy, &id, "jobs:unique:load")
        });
        assert_eq!(
            thread.join().unwrap(),
            format!("$40\r\n{}\r\n", COMMIT.get_hash()).as_bytes()
        );
        assert!(result.is_err());
        assert_eq!(decision.reason, None);
        assert!(kv_list(&h, Some("jobs:")).unwrap().is_empty());
    }

    #[test]
    fn only_unconfirmed_child_publication_blocks_replay() {
        use crate::stdlib::jobs::outcome::perform;
        let h = open_kv(":memory:").unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let (result, decision) = perform(|| admission::confirm(&h, &id, None, StoreCall::begin()));
        assert!(result.is_err());
        assert_eq!(decision.reason, Some("child_admission_unconfirmed"));
        // Even if a later unrelated error occurs, confirmed proof alone
        // must not be classified as an interrupted publication.
        kv_set(&h, "receipt", &Value::String(format!("v1:{id}")), None).unwrap();
        for prior_timeout in [false, true] {
            let (_, decision) = perform(|| {
                if prior_timeout {
                    crate::stdlib::jobs::outcome::job_store_timeout();
                }
                let call = StoreCall::begin();
                // Model the lost commit reply before a successful receipt read.
                crate::stdlib::jobs::outcome::job_store_timeout();
                admission::confirm(&h, &id, Some("receipt"), call).unwrap();
                Err::<(), _>("unrelated")
            });
            assert_eq!(
                decision.reason,
                prior_timeout.then_some("job_store_timeout")
            );
        }
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_admission_lost_ack_checks_only_the_original_candidate() {
        for stage in ["ready", "claimed", "only receipt", "gone", "replaced"] {
            let (url, handle) = redis_fixture();
            let key = "jobs:unique:receipt";
            let id = uuid::Uuid::new_v4().to_string();
            let successor = format!("v1:{}", uuid::Uuid::new_v4());
            let (other, original, replacement) = (url.clone(), id.clone(), successor.clone());
            let fault = ExecFault::LoseAckAfter(Box::new(move || {
                let direct = open_kv(&other).unwrap();
                if stage == "ready" {
                    return;
                }
                assert_eq!(take(&direct).id, original);
                if stage == "claimed" {
                    return;
                }
                kv_del(&direct, &data_key(&original)).unwrap();
                if stage == "only receipt" {
                    return;
                }
                kv_del(&direct, key).unwrap();
                if stage == "replaced" {
                    kv_set(&direct, key, &Value::String(replacement), None).unwrap();
                }
            }));
            let (proxy, thread) = exec_proxy(&url, fault);
            let (result, decision) =
                crate::stdlib::jobs::outcome::perform(|| submit_unique(&proxy, &id, key));
            assert_eq!(thread.join().unwrap(), COMMITTED);
            assert_eq!(
                decision.reason,
                result.is_err().then_some("child_admission_unconfirmed")
            );
            let provable = !matches!(stage, "gone" | "replaced");
            // The first read may precede reconnect. Once connected, proof
            // depends on the original candidate alone, never its successor.
            match result {
                Ok(None) if provable => {}
                Err(e) => assert!(
                    e.to_string().contains(&format!("unconfirmed for {id}")),
                    "{e}"
                ),
                other => panic!("{stage}: {other:?}"),
            }
            conditional::wait_for_reconnect(&proxy);
            assert_eq!(
                admission::confirm(&proxy, &id, Some(key), StoreCall::begin()).is_ok(),
                provable
            );
            if stage == "claimed" {
                assert!(admission::confirm(&proxy, &id, None, StoreCall::begin()).is_ok());
            }
            if stage == "replaced" {
                assert!(
                    matches!(kv_get(&handle, key).unwrap(), Value::String(s) if s == successor)
                );
            }
            let ready = kv_list(&handle, Some("jobs:pending:")).unwrap();
            assert_eq!(ready.len(), usize::from(stage == "ready"), "{stage}");
            if !provable {
                assert!(matches!(
                    kv_get(&handle, &data_key(&id)).unwrap(),
                    Value::Unit
                ));
            }
        }
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_terminal_ready_lost_ack_receipts() {
        let (url, handle) = redis_fixture();
        receipt_contract(&handle);
        for status in ["completed", "pending"] {
            let (id, pending) = fixture(&handle, "pending");
            let claim = take(&handle);
            let mut data = claim.data.clone();
            set_text(&mut data, "status", status);
            set_text(
                &mut data,
                "_job_write_id",
                &uuid::Uuid::new_v4().to_string(),
            );
            let next = Snapshot::prepare(&handle, &Value::Map(data)).unwrap();
            let ready = (status == "pending").then_some(pending.as_str());
            let (proxy, thread) = exec_proxy(&url, ExecFault::LoseAck);
            let publish = || {
                conditional::write(
                    &proxy,
                    &data_key(&id),
                    Some(&claim.snapshot),
                    &next,
                    Some(60),
                    &id,
                    &[],
                    ready,
                    true,
                )
            };
            assert!(
                gated_io(publish).is_err(),
                "the first committed ACK must actually be lost"
            );
            let response = thread.join().unwrap();
            assert_eq!(
                response, COMMITTED,
                "the commit must have succeeded before ACK loss"
            );
            assert_eq!(
                conditional::read(&handle, &data_key(&id)).unwrap(),
                Some(next.clone())
            );
            assert!(get(&handle, &id).unwrap().is_none());
            assert!(matches!(
                kv_get(&handle, &auth_key(&id)).unwrap(),
                Value::Unit
            ));
            // Wait for the connector, not an arbitrary sequence of failed writes.
            conditional::wait_for_reconnect(&proxy);
            assert!(publish().unwrap(), "{status} receipt must acknowledge");
            if ready.is_some() {
                let fresh = take(&handle);
                assert_eq!(fresh.id, id);
                assert!(
                    !publish().unwrap(),
                    "a newer claim rejects the stale receipt"
                );
                assert!(write(
                    &handle,
                    &fresh,
                    &self::next(&handle, &fresh, "cancelled"),
                    true
                ));
            }
        }
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_lease_contracts() {
        let url =
            std::env::var("NTNT_RETENTION_TEST_REDIS").expect("set disposable Redis test URL");
        let handle = open_kv(&url).unwrap();
        let shared = get_redis_kv(&handle).unwrap();
        redis::cmd("FLUSHDB")
            .query::<()>(&mut shared.lock().unwrap().conn)
            .unwrap();
        claimed_contract(&handle);
        executing_contract(&handle);
        fence_contract(&handle);
        terminal_contract(&handle);
        concurrency(&url);
        let (id, pending) = fixture(&handle, "pending");
        kv_set(&handle, DUE, &Value::String("wrong-type".into()), None).unwrap();
        assert!(claim(
            &handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker",
            60_000
        )
        .is_err());
        assert_eq!(text(&state(&handle, &id), "status"), Some("pending"));
        assert!(get(&handle, &id).unwrap().is_none());
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::String(s) if s == id));
        kv_del(&handle, DUE).unwrap();
        // Queue-time ACL denial cannot partially publish a claim. Also cover
        // recovery denial after the pending SET has already been queued.
        let username = format!("ntnt-leases-{}", uuid::Uuid::new_v4());
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg("reset")
            .arg("on")
            .arg(">lease-fixture")
            .arg("~*")
            .arg("+@all")
            .arg("-zadd")
            .query::<()>(&mut shared.lock().unwrap().conn)
            .unwrap();
        let mut restricted_url = reqwest::Url::parse(&url).unwrap();
        restricted_url.set_username(&username).unwrap();
        restricted_url.set_password(Some("lease-fixture")).unwrap();
        let restricted = open_kv(restricted_url.as_str()).unwrap();
        assert!(claim(
            &restricted,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker",
            60_000
        )
        .is_err());
        assert_eq!(text(&state(&handle, &id), "status"), Some("pending"));
        assert!(get(&handle, &id).unwrap().is_none());
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::String(s) if s == id));
        let claim = take(&handle);
        let lease = get(&handle, &id).unwrap().unwrap();
        assert_eq!(kv_ttl(&handle, DUE).unwrap(), None);
        assert!(renew(&restricted, &id, &claim.token, 120_000).is_err());
        assert_eq!(
            get(&handle, &id).unwrap().unwrap().deadline_ms,
            lease.deadline_ms
        );
        assert_eq!(
            conditional::read(&handle, &data_key(&id)).unwrap(),
            Some(claim.snapshot.clone())
        );
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg("+zadd")
            .arg("-zrem")
            .query::<()>(&mut shared.lock().unwrap().conn)
            .unwrap();
        expire(&handle, &id);
        assert!(recover(&restricted, 1).is_err());
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::Unit));
        assert!(get(&handle, &id).unwrap().is_some());
        assert_eq!(text(&state(&handle, &id), "status"), Some("claimed"));
        assert_eq!(recover(&handle, 1).unwrap().requeued, 1);
        redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&username)
            .query::<i64>(&mut shared.lock().unwrap().conn)
            .unwrap();
        // Registry lookup remains immediate; each store operation waits for the
        // shared connection only up to the bounded local-ownership deadline.
        let guard = shared.lock().unwrap();
        expect_local_busy(|| renew(&handle, &id, &claim.token, 60_000));
        expect_local_busy(|| recover(&handle, 1));
        drop(guard);
        conditional::check_redis_reconnect(&handle);
    }
}
