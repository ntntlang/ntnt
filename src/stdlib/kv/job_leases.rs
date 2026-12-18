//! Durable job ownership. Ready removal, primary state, lease and due index
//! share one transaction; expiry never makes executing work replayable.
use super::*;
use conditional::{wait, wait_now, Snapshot};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

mod slots;
pub(crate) use slots::{acquire_slot, release_slot, Slot};

type R<T> = redis::RedisResult<T>;
const DUE: &str = "jobs:lease_due";
const DUE_PREFIX: &str = "jobs:lease_due:";
pub(super) const READY: &str = "jobs:ready";
const READY_INITIALIZED: &str = "jobs:ready:initialized";
const READY_MIGRATION_LOCK: &str = "jobs:ready:migration_lock";
const READY_MIGRATION_TTL: Duration = Duration::from_secs(5);

const READY_SENTINEL: &str = "__ntnt_ready_index__";
/// Ready-index members read per claim attempt, and how many all-stale
/// windows one claim may prune before giving up (bounds work per claim).
const CLAIM_WINDOW: usize = 32;
const MAX_STALE_BATCHES_PER_CLAIM: usize = 32;
const MAX_RECOVERY: usize = 256;
static REDIS_TRANSACTION_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
pub(super) fn check_ready_index_type(conn: &mut redis::Connection) -> R<()> {
    let kind: String = redis::cmd("TYPE").arg(READY).query(conn)?;
    if kind != "none" && kind != "zset" {
        return Err(redis::RedisError::from((
            redis::ErrorKind::TypeError,
            "job ready index has the wrong Redis type",
        )));
    }
    Ok(())
}

fn ready_index_initialized(conn: &mut redis::Connection) -> R<bool> {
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

pub(super) fn ensure_ready_index(conn: &mut redis::Connection) -> R<()> {
    if ready_index_initialized(conn)? {
        return Ok(());
    }

    let ttl = READY_MIGRATION_TTL;
    #[cfg(test)]
    let ttl = conditional::timing::external_limit(ttl);
    let lock_ms = ttl.as_millis() as u64;
    let deadline = wait_now() + Duration::from_secs(30);
    let token = uuid::Uuid::new_v4().to_string();
    'acquire: loop {
        if wait_now() >= deadline {
            return Err(redis::RedisError::from((
                redis::ErrorKind::ResponseError,
                "READY_INDEX_BUSY migration did not finish within 30 seconds",
            )));
        }
        let acquired: Option<String> = redis::cmd("SET")
            .arg(READY_MIGRATION_LOCK)
            .arg(&token)
            .arg("NX")
            .arg("PX")
            .arg(lock_ms)
            .query(conn)?;
        if acquired.is_some() {
            break;
        }

        // Multiple worker processes can start together. Observe the elected
        // migrator, and re-elect immediately if its lock disappears.
        loop {
            if ready_index_initialized(conn)? {
                return Ok(());
            }
            if !redis::cmd("EXISTS")
                .arg(READY_MIGRATION_LOCK)
                .query::<bool>(conn)?
            {
                continue 'acquire;
            }
            if wait_now() >= deadline {
                return Err(redis::RedisError::from((
                    redis::ErrorKind::ResponseError,
                    "READY_INDEX_BUSY migration did not finish within 30 seconds",
                )));
            }
            wait(Duration::from_millis(25));
        }
    }

    let result = (|| {
        let kind: String = redis::cmd("TYPE").arg(READY).query(conn)?;
        if kind != "none" && kind != "zset" {
            return Err(redis::RedisError::from((
                redis::ErrorKind::TypeError,
                "job ready index has the wrong Redis type",
            )));
        }
        let add_live = redis::Script::new(
            r#"
                local kind = redis.call('TYPE', KEYS[1])
                if type(kind) == 'table' then kind = kind['ok'] end
                if kind ~= 'none' and kind ~= 'zset' then
                    return redis.error_reply('WRONGTYPE job ready index must be a sorted set')
                end
                for i = 1, #ARGV do
                    if redis.call('EXISTS', ARGV[i]) == 1 then
                        redis.call('ZADD', KEYS[1], 0, ARGV[i])
                    end
                end
                return 1
            "#,
        );
        let mut cursor = 0u64;
        loop {
            let renewed: i32 = redis::Script::new(
                "if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('PEXPIRE', KEYS[1], ARGV[2]) else return 0 end",
            )
            .key(READY_MIGRATION_LOCK)
            .arg(&token)
            .arg(lock_ms)
            .invoke(conn)?;
            if renewed == 0 {
                return Err(redis::RedisError::from((
                    redis::ErrorKind::ResponseError,
                    "READY_INDEX_BUSY migration lock was lost",
                )));
            }
            let (next, mut batch): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg("jobs:pending:*")
                .arg("COUNT")
                .arg(256)
                .query(conn)?;
            batch.retain(|key| is_pending_key(key));
            if !batch.is_empty() {
                let mut invocation = add_live.prepare_invoke();
                invocation.key(READY);
                for key in batch {
                    invocation.arg(key);
                }
                invocation.invoke::<i32>(conn)?;
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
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
        .arg(&token)
        .arg(READY_SENTINEL)
        .invoke(conn)?;
        if published == 0 {
            return Err(redis::RedisError::from((
                redis::ErrorKind::ResponseError,
                "READY_INDEX_BUSY migration lock was lost",
            )));
        }
        Ok(())
    })();
    let _ = redis::Script::new(
        "if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) else return 0 end",
    )
    .key(READY_MIGRATION_LOCK)
    .arg(token)
    .invoke::<i32>(conn);
    result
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
    conn: &mut redis::Connection,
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
fn millis() -> i64 {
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

pub(crate) mod batch;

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
/// then index keys (must be none or zset); write count, then per write its
/// argument count followed by the command and arguments.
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
local writes = {}
for w = 1, tonumber(nxt()) do
    local n, command = tonumber(nxt()), {}
    for j = 1, n do command[j] = nxt() end
    writes[w] = command
end
for _, command in ipairs(writes) do
    if not redis.acl_check_cmd(unpack(command)) then
        return redis.error_reply('NOPERM job state write denied: ' .. command[1])
    end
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
    redis: Option<&'a mut redis::Connection>,
    writes: redis::Pipeline,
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
impl<'a> Store<'a> {
    fn new(sql: Option<&'a Connection>, redis: Option<&'a mut redis::Connection>) -> Self {
        Self {
            sql,
            expiry_clock: ExpiryClock::default(),
            redis,
            writes: redis::pipe(),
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
    fn redis(conn: &'a mut redis::Connection) -> Self {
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
        let mut values: Vec<redis::Value> = pipe.query(conn)?;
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
            #[cfg(test)]
            if let Some(seconds) = self.expiry_clock.fixed {
                return Ok(seconds * 1000);
            }
            Ok(millis())
        }
    }
    fn snapshot(&self, value: &Value) -> R<Snapshot> {
        if self.sql.is_some() {
            let (raw, kind) = serialize_value(value).map_err(err)?;
            Ok(Snapshot {
                raw,
                kind: Some(kind),
                redis: false,
            })
        } else {
            Ok(Snapshot {
                raw: serialize_value_envelope(value).map_err(err)?,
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
        if let Some(conn) = self.sql {
            let rows = conn.execute("INSERT INTO _kv(key,value,type,expires_at) VALUES(?,?,?,NULL) ON CONFLICT(key) DO UPDATE SET value=excluded.value,type=excluded.type,expires_at=NULL", params![key, snapshot.raw, snapshot.kind]).map_err(err)?;
            if rows != 1 {
                return Err(err(()));
            }
        } else {
            if is_pending_key(key) {
                self.ready_index()?;
            }
            self.writes
                .set(key, &snapshot.raw)
                .ignore()
                .del(format!("{key}:__type"))
                .ignore();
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
        if self.redis.is_some() {
            self.writes.cmd("DEL").arg(auth_key(id)).ignore();
        }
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
        let Some(conn) = self.redis.as_deref_mut() else {
            return Ok(());
        };
        let writes: Vec<&redis::Cmd> = self.writes.cmd_iter().collect();
        if writes.is_empty() && !self.fence {
            return Ok(());
        }
        let mut commit = COMMIT.prepare_invoke();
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
        commit.arg(writes.len());
        for cmd in writes {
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
        if commit.invoke::<i64>(conn)? != 1 {
            return Err(redis::RedisError::from((
                redis::ErrorKind::ResponseError,
                "job state transaction conflicted; retry",
            )));
        }
        Ok(())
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

/// Redis handle ownership waits are bounded; SQLite restores the original
/// connection busy timeout on every normal/error exit after the transaction.
fn transaction<T>(handle: &Value, mut call: impl FnMut(&mut Store<'_>) -> R<T>) -> Result<T> {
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
            // bounded retries. The gate covers one attempt only: backoff
            // sleeps happen outside it so a retrying transaction never stalls
            // other slots' claims or lease renewals.
            const ATTEMPTS: usize = 32;
            for attempt in 0..ATTEMPTS {
                let transaction_guard = REDIS_TRANSACTION_GATE
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let result = conditional::redis_call_raw(handle, |conn| {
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

pub(crate) fn get(handle: &Value, id: &str) -> Result<Option<Lease>> {
    transaction(handle, |store| store.lease(id))
}
pub(crate) fn claim(
    handle: &Value,
    floor: &str,
    ceiling: &str,
    worker_id: &str,
    duration_ms: i64,
) -> Result<Option<Claim>> {
    if get_backend_type(handle)? == KVBackend::Redis {
        // Serialize the normal fast check with lease transactions, but release
        // the gate before a potentially long cross-process migration wait so
        // keepers can continue renewing.
        let initialized = {
            let _gate = REDIS_TRANSACTION_GATE
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            conditional::redis_call(handle, ready_index_initialized)?
        };
        if !initialized {
            conditional::redis_call(handle, ensure_ready_index)?;
        }
    }
    let mut attempts = 0usize;
    transaction(handle, |store| {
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
        let spread = if contended { CLAIM_SPREAD } else { 1 };
        let Some(pending_key) = store.due_candidate(floor, ceiling, &cutoff, spread)? else {
            return Ok(None);
        };
        // One round trip for everything the claim reads, plus server time.
        // Pending keys end in the job ID; if a legacy key does not, the
        // reads below simply fetch the right keys separately.
        let guess = pending_key.rsplit(':').next().unwrap_or_default();
        store.prefetch(&job_keys(guess, Some(&pending_key)), true)?;
        let now = store.now()?;
        let deadline_ms = deadline(now, duration_ms)?;
        let Some(ready) = store.read(&pending_key)? else {
            return Ok(None);
        };
        let Value::String(id) = ready.value() else {
            return Err(err(()));
        };
        let Some(primary) = store.read(&data_key(&id))? else {
            store.delete(&pending_key)?;
            return Ok(None);
        };
        let Value::Map(mut data) = primary.value() else {
            return Err(err(()));
        };
        let ready_status = text(&data, "status").unwrap_or("pending").to_owned();
        if !matches!(
            ready_status.as_str(),
            "pending" | "scheduled" | "retrying" | "failed"
        ) {
            store.delete(&pending_key)?;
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
        }))
    })
}
pub(crate) fn renew(handle: &Value, id: &str, token: &str, duration_ms: i64) -> Result<bool> {
    transaction(handle, |store| {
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
    })
}
pub(crate) fn recover(handle: &Value, limit: usize) -> Result<RecoveryCounts> {
    if limit == 0 {
        return Ok(RecoveryCounts::default());
    }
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
                            let ready = store.snapshot(&Value::String(id.clone()))?;
                            store.put(&lease.pending_key, &ready)?;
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
                    store.put(&data_key(&id), &next)?;
                }
            }
            store.remove_lease(&id, &lease)?;
        }
        Ok(counts)
    })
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
    let expected_data = expected.map(Snapshot::value);
    let expected_token = match &expected_data {
        Some(Value::Map(m)) => text(m, "claim_token"),
        _ => None,
    };
    let lease = store.lease(id)?;
    if require_lease
        && lease
            .as_ref()
            .is_none_or(|l| Some(l.token.as_str()) != expected_token)
    {
        return Ok(false);
    }
    if let Some(mut lease) = lease {
        if require_lease
            && (lease.deadline_ms <= store.now()? || !store.authorized(id, &lease.token)?)
        {
            return Ok(false);
        }
        // Operator writes may cancel an expired lease, but never alter a lease
        // belonging to a different primary snapshot/token.
        if Some(lease.token.as_str()) != expected_token {
            return Ok(false);
        }
        let Value::Map(data) = next.value() else {
            return Ok(false);
        };
        match text(&data, "status") {
            Some("active") => {
                if text(&data, "claim_token") != expected_token {
                    return Ok(false);
                }
                lease.phase = "executing".into();
                store.save_lease(id, &lease)?;
            }
            Some("claimed") => {
                if lease.phase != "claimed" || text(&data, "claim_token") != expected_token {
                    return Ok(false);
                }
            }
            _ => store.remove_lease(id, &lease)?,
        }
    }
    Ok(true)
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
    .map_err(conditional::error)
}
/// Redis side of `conditional::write`: one read round trip, then one commit
/// script that re-checks every value read and applies all writes or none.
#[allow(clippy::too_many_arguments)]
pub(super) fn redis_write(
    conn: &mut redis::Connection,
    key: &str,
    expected: Option<&Snapshot>,
    next: &Snapshot,
    ttl: Option<i64>,
    owner: &str,
    remove: &[String],
    pending: Option<&str>,
    require_lease: bool,
    receipt: impl Fn(&Snapshot) -> bool,
) -> R<(bool, batch::Events)> {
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
    if batch::confirms(current.as_ref(), next) {
        if require_lease && receipt(next) {
            if !transition(&mut store, key, expected, next, true)? {
                return Ok((false, batch::Events::default()));
            }
            // A receipt must not replay writes, but it still runs the commit
            // so expiry or a changed snapshot since the reads rejects it.
            store.writes.clear();
            store.fence = true;
            store.commit()?;
        }
        return Ok((true, batch::Events::default()));
    }
    if current.as_ref() != expected {
        return Ok((false, batch::Events::default()));
    }
    if !transition(&mut store, key, expected, next, require_lease)? {
        return Ok((false, batch::Events::default()));
    }
    let events = batch::finish(&mut store, key, next)?;
    let primary = events.counted.as_ref().unwrap_or(next);
    store.writes.cmd("SET").arg(key).arg(&primary.raw);
    if let Some(ttl) = ttl {
        store.writes.arg("EX").arg(ttl);
    }
    store.writes.del(format!("{key}:__type"));
    for key in remove {
        if store.raw(key)?.as_deref() == Some(owner) {
            store
                .writes
                .cmd("DEL")
                .arg(key)
                .arg(format!("{key}:__type"));
            remove_ready(&mut store.writes, key);
        }
    }
    if let Some(key) = pending {
        store.writes.set(key, owner);
        add_ready(&mut store.writes, key);
    }
    store.commit()?;
    Ok((true, events))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_fixture::HANG_GUARD;
    use conditional::timing::{controlled, gated_io};
    use std::sync::Barrier;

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
            ("batch_id".into(), Value::String("untouched-batch".into())),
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
        // Later contract fixtures reuse this batch ID. Don't leave the
        // intentionally malformed sentinel for their terminal writes.
        kv_del(handle, batch).unwrap();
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
    fn sqlite_callback_rejection_preserves_completed_member() {
        let handle = open_kv("sqlite::memory:").unwrap();
        const NOW: i64 = 1_800_000_000;
        set_sqlite_test_time(&handle, NOW);
        let (id, _) = fixture(&handle, "pending");
        let root = "jobs:batch:untouched-batch";
        let meta = Value::Map(HashMap::from([
            ("status".into(), Value::String("sealed".into())),
            ("pending".into(), Value::Int(1)),
            ("total".into(), Value::Int(1)),
            ("succeeded".into(), Value::Int(0)),
            ("dead".into(), Value::Int(0)),
            ("cancelled".into(), Value::Int(0)),
        ]));
        kv_set(&handle, root, &meta, None).unwrap();
        let mut claim = take(&handle);
        let active = next(&handle, &claim, "active");
        assert!(write(&handle, &claim, &active, true));
        claim.snapshot = active;
        let completed = next(&handle, &claim, "completed");
        get_sqlite_kv(&handle)
            .unwrap()
            .lock()
            .unwrap()
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_completion BEFORE INSERT ON _kv
             WHEN NEW.key='jobs:data:cb-untouched-batch-on_complete'
             BEGIN SELECT RAISE(ABORT,'callback unavailable'); END",
            )
            .unwrap();

        // Only publication failed. Expiring the original lease must not turn
        // a completed execution into unknown work or authorize another attempt.
        let result = conditional::write(
            &handle,
            &data_key(&id),
            Some(&claim.snapshot),
            &completed,
            None,
            &id,
            &[],
            None,
            true,
        );
        set_sqlite_test_time(&handle, NOW + 61);
        let recovered = recover(&handle, 1).unwrap();
        assert_eq!(
            text(&state(&handle, &id), "status"),
            Some("completed"),
            "{result:?}"
        );
        assert!(result.unwrap());
        assert_eq!((recovered.requeued, recovered.unknown), (0, 0));
        assert!(matches!(
            kv_get(&handle, &format!("{root}:counter:pending")).unwrap(),
            Value::Int(0)
        ));
        assert!(matches!(
            kv_get(&handle, &format!("{root}:closed")).unwrap(),
            Value::Bool(true)
        ));
        assert!(matches!(
            kv_get(&handle, "jobs:data:cb-untouched-batch-on_complete").unwrap(),
            Value::Unit
        ));
    }

    #[test]
    fn sqlite_rejected_obligation_keeps_fail_closed_recovery() {
        let handle = open_kv("sqlite::memory:").unwrap();
        const NOW: i64 = 1_800_000_000;
        set_sqlite_test_time(&handle, NOW);
        let (id, _) = fixture(&handle, "pending");
        let root = "jobs:batch:untouched-batch";
        let meta = Value::Map(HashMap::from([
            ("status".into(), Value::String("sealed".into())),
            ("pending".into(), Value::Int(1)),
            ("total".into(), Value::Int(1)),
            ("succeeded".into(), Value::Int(0)),
            ("dead".into(), Value::Int(0)),
            ("cancelled".into(), Value::Int(0)),
        ]));
        kv_set(&handle, root, &meta, None).unwrap();
        let mut claim = take(&handle);
        let active = next(&handle, &claim, "active");
        assert!(write(&handle, &claim, &active, true));
        claim.snapshot = active;
        let completed = next(&handle, &claim, "completed");
        get_sqlite_kv(&handle)
            .unwrap()
            .lock()
            .unwrap()
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_obligation BEFORE INSERT ON _kv
             WHEN NEW.key='jobs:callback_owed:untouched-batch:on_complete'
             BEGIN SELECT RAISE(ABORT,'store full'); END",
            )
            .unwrap();
        // The terminal transaction itself failed: nothing about the member
        // committed, so lease expiry still reports an unknown outcome.
        assert!(conditional::write(
            &handle,
            &data_key(&id),
            Some(&claim.snapshot),
            &completed,
            None,
            &id,
            &[],
            None,
            true,
        )
        .is_err());
        set_sqlite_test_time(&handle, NOW + 61);
        let recovered = recover(&handle, 1).unwrap();
        assert_eq!((recovered.requeued, recovered.unknown), (0, 1));
        assert_eq!(
            text(&state(&handle, &id), "status"),
            Some("outcome_unknown")
        );
        assert!(matches!(
            kv_get(&handle, &format!("{root}:counter:pending")).unwrap(),
            Value::Unit
        ));
        assert!(matches!(
            kv_get(&handle, &format!("{root}:closed")).unwrap(),
            Value::Unit
        ));
    }

    #[test]
    fn sqlite_terminal_ready_lost_ack_receipts() {
        receipt_contract(&open_kv("sqlite::memory:").unwrap());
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
        ExpireAuthorization {
            key: String,
            deadline: i64,
        },
        LoseAck,
        /// Run another client's work after the reads, before the commit.
        Before(Box<dyn FnOnce() + Send>),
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
            let mut fault = fault;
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
            loop {
                let request = resp_frame(&mut requests).unwrap();
                let is_exec = request
                    .windows(commit_prefix.len())
                    .any(|window| window == commit_prefix.as_slice());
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
                    if matches!(fault, ExecFault::Before(_)) {
                        if let ExecFault::Before(run) =
                            std::mem::replace(&mut fault, ExecFault::Pass)
                        {
                            run();
                        }
                    }
                }
                upstream.write_all(&request).unwrap();
                let response = resp_frame(&mut responses).unwrap();
                if is_exec && matches!(fault, ExecFault::LoseAck) {
                    return response; // Drop the successful reply and connection.
                }
                client.write_all(&response).unwrap();
                if is_exec {
                    // A commit leaves no transaction state to clean up; any
                    // retry must hit a closed connection.
                    return response;
                }
            }
        });
        let Value::Map(mut handle) = open_kv(proxy_url.as_str()).unwrap() else {
            panic!()
        };
        // A lost ACK reconnects directly rather than needing another proxy fault.
        handle.insert("_url".into(), Value::String(url.into()));
        (Value::Map(handle), thread)
    }
    fn redis_fixture() -> (String, Value) {
        // These disposable-DB contracts run serially, as configured in CI.
        let url = std::env::var("NTNT_RETENTION_TEST_REDIS").unwrap();
        let handle = open_kv(&url).unwrap();
        conditional::redis_call(&handle, |conn| redis::cmd("FLUSHDB").query::<()>(conn)).unwrap();
        (url, handle)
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

    fn hold_migration<T>(url: &str, run: impl FnOnce() -> T) -> T {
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
        hold_migration(&url, || {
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
        let claim = hold_migration(&url, || take(&handle));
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
        let stale = "jobs:pending:05:0000000000:00000000-stale";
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
        let next = Snapshot::prepare(&handle, &Value::String("pending".into())).unwrap();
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
    /// A sealed batch whose only pending member is a fresh fixture job.
    fn one_member_batch(handle: &Value, status: &str) -> (String, String) {
        let (id, pending) = fixture(handle, "pending");
        let root = "jobs:batch:untouched-batch";
        let mut meta = HashMap::from([("status".into(), Value::String(status.into()))]);
        for (field, n) in [
            ("pending", 1),
            ("total", 1),
            ("dead", 0),
            ("cancelled", 0),
            ("succeeded", 0),
        ] {
            meta.insert(field.into(), Value::Int(n));
            kv_set(
                handle,
                &format!("{root}:counter:{field}"),
                &Value::Int(n),
                None,
            )
            .unwrap();
        }
        kv_set(handle, root, &Value::Map(meta), None).unwrap();
        (id, pending)
    }
    fn zscore(handle: &Value, index: &str, member: &str) -> Option<f64> {
        conditional::redis_call(handle, |conn| {
            redis::cmd("ZSCORE").arg(index).arg(member).query(conn)
        })
        .unwrap()
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_lost_terminal_ack_owes_the_callback_and_publishes_it_once() {
        let (url, handle) = redis_fixture();
        let (id, pending) = one_member_batch(&handle, "sealing");
        let root = "jobs:batch:untouched-batch";
        let key = data_key(&id);
        let expected = conditional::read(&handle, &key).unwrap().unwrap();
        let mut record = state(&handle, &id);
        set_text(&mut record, "status", "cancelled");
        set_text(&mut record, "_job_write_id", "cancel-once");
        let next = Snapshot::prepare(&handle, &Value::Map(record)).unwrap();
        let (proxy, thread) = exec_proxy(&url, ExecFault::LoseAck);
        let cancel = |store: &Value| {
            conditional::write(
                store,
                &key,
                Some(&expected),
                &next,
                None,
                &id,
                std::slice::from_ref(&pending),
                None,
                false,
            )
        };
        assert!(gated_io(|| cancel(&proxy)).is_err());
        assert_eq!(thread.join().unwrap(), COMMITTED);
        assert_eq!(
            conditional::read(&handle, &key).unwrap(),
            Some(next.clone())
        );
        assert!(matches!(
            kv_get(&handle, &format!("{root}:closed")).unwrap(),
            Value::Bool(true)
        ));
        assert!(matches!(
            kv_get(&handle, &format!("{root}:counter:pending")).unwrap(),
            Value::Int(0)
        ));
        // The lost reply also skipped publication: on_complete is owed.
        let owed = batch::owed_key("untouched-batch", "on_complete");
        let callback = "cb-untouched-batch-on_complete";
        assert!(conditional::read(&handle, &owed).unwrap().is_some());
        assert_eq!(zscore(&handle, "jobs:callback_owed", &owed), Some(0.0));
        assert!(matches!(
            kv_get(&handle, &data_key(callback)).unwrap(),
            Value::Unit
        ));
        // A late seal and the repeated receipt neither reopen the batch, count
        // the member again nor publish the callback.
        batch::mark_sealed(&handle, "untouched-batch").unwrap();
        let Some(Value::Map(closed)) = conditional::read(&handle, root).unwrap().map(|s| s.value())
        else {
            panic!()
        };
        assert_eq!(text(&closed, "status"), Some("complete"));
        assert!(cancel(&handle).unwrap());
        assert!(matches!(
            kv_get(&handle, &format!("{root}:counter:cancelled")).unwrap(),
            Value::Int(1)
        ));
        assert!(kv_list(&handle, Some("jobs:pending:")).unwrap().is_empty());
        let pass = batch::dispatch(&handle, &mut None, 16).unwrap();
        assert_eq!((pass.published, pass.deferred), (1, 0));
        let data = state(&handle, callback);
        let ready = text(&data, "pending_key").unwrap();
        assert!(matches!(kv_get(&handle,ready).unwrap(), Value::String(v) if v==callback));
        assert_eq!(zscore(&handle, READY, ready), Some(0.0));
        assert!(conditional::read(&handle, &owed).unwrap().is_none());
        assert_eq!(zscore(&handle, "jobs:callback_owed", &owed), None);
        // Once the callback is claimed, neither recovery nor the receipt
        // restores its ready entry.
        kv_del(&handle, ready).unwrap();
        assert_eq!(
            batch::dispatch(&handle, &mut None, 16).unwrap().published,
            0
        );
        assert!(cancel(&handle).unwrap());
        assert!(kv_list(&handle, Some("jobs:pending:")).unwrap().is_empty());
    }

    /// A temporary ACL user, deleted even when the test fails first.
    struct AclUser<'a>(&'a Value, String);
    impl Drop for AclUser<'_> {
        fn drop(&mut self) {
            let _ = conditional::redis_call(self.0, |conn| {
                redis::cmd("ACL")
                    .arg("DELUSER")
                    .arg(&self.1)
                    .query::<i64>(conn)
            });
        }
    }
    /// Record the batch's on_complete obligation without publishing it: the
    /// immediate attempt is denied a ready-index write.
    fn owe_unpublished(url: &str, handle: &Value) -> String {
        let (id, pending) = one_member_batch(handle, "sealed");
        let user = format!("ntnt-owed-{}", uuid::Uuid::new_v4());
        conditional::redis_call(handle, |conn| {
            redis::cmd("ACL")
                .arg("SETUSER")
                .arg(&user)
                .arg("reset")
                .arg("on")
                .arg(">owed-fixture")
                .arg("~*")
                .arg("&*")
                .arg("+@all")
                .arg("-zadd")
                .arg("(+zadd ~jobs:callback_owed)")
                .query::<()>(conn)
        })
        .unwrap();
        let _user = AclUser(handle, user.clone());
        let mut restricted = reqwest::Url::parse(url).unwrap();
        restricted.set_username(&user).unwrap();
        restricted.set_password(Some("owed-fixture")).unwrap();
        let restricted = open_kv(restricted.as_str()).unwrap();
        let key = data_key(&id);
        let expected = conditional::read(handle, &key).unwrap().unwrap();
        let mut record = state(handle, &id);
        set_text(&mut record, "status", "cancelled");
        let next = Snapshot::prepare(handle, &Value::Map(record)).unwrap();
        // The terminal commit may write the obligation index, not the ready one.
        assert!(conditional::write(
            &restricted,
            &key,
            Some(&expected),
            &next,
            None,
            &id,
            std::slice::from_ref(&pending),
            None,
            false,
        )
        .unwrap());
        let owed = batch::owed_key("untouched-batch", "on_complete");
        let denied = batch::dispatch(&restricted, &mut None, 16).unwrap();
        assert_eq!((denied.published, denied.deferred), (0, 1));
        assert!(denied.first_problem.unwrap().contains("permission"));
        assert!(conditional::read(handle, &owed).unwrap().is_some());
        assert!(matches!(
            kv_get(handle, "jobs:batch:untouched-batch:fired:on_complete").unwrap(),
            Value::Unit
        ));
        assert!(kv_list(handle, Some("jobs:pending:")).unwrap().is_empty());
        owed
    }
    fn published_once(handle: &Value, owed: &str) {
        let callback = "cb-untouched-batch-on_complete";
        let data = state(handle, callback);
        let ready = text(&data, "pending_key").unwrap();
        assert_eq!(
            kv_list(handle, Some("jobs:pending:")).unwrap(),
            [ready.to_owned()]
        );
        assert_eq!(zscore(handle, READY, ready), Some(0.0));
        assert!(conditional::read(handle, owed).unwrap().is_none());
        assert_eq!(zscore(handle, "jobs:callback_owed", owed), None);
        assert!(matches!(
            kv_get(handle, "jobs:batch:untouched-batch:fired:on_complete").unwrap(),
            Value::Bool(true)
        ));
        assert_eq!(
            batch::publish(handle, owed).unwrap(),
            batch::Outcome::Absent
        );
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_denied_publication_stays_owed_until_recovery() {
        let (url, handle) = redis_fixture();
        let owed = owe_unpublished(&url, &handle);
        let pass = batch::dispatch(&handle, &mut None, 16).unwrap();
        assert_eq!((pass.published, pass.deferred), (1, 0));
        published_once(&handle, &owed);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_lost_publication_ack_retires_the_obligation_with_the_callback() {
        let (url, handle) = redis_fixture();
        let owed = owe_unpublished(&url, &handle);
        let (proxy, thread) = exec_proxy(&url, ExecFault::LoseAck);
        assert!(gated_io(|| batch::publish(&proxy, &owed)).is_err());
        assert_eq!(thread.join().unwrap(), COMMITTED);
        conditional::wait_for_reconnect(&proxy);
        // Nothing is owed any more, so no retry or other worker publishes again.
        assert_eq!(
            batch::publish(&proxy, &owed).unwrap(),
            batch::Outcome::Absent
        );
        assert_eq!(
            batch::dispatch(&handle, &mut None, 16).unwrap().published,
            0
        );
        published_once(&handle, &owed);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_competing_publication_is_rejected_at_commit() {
        let (url, handle) = redis_fixture();
        let owed = owe_unpublished(&url, &handle);
        // Another worker publishes between this attempt's reads and commit.
        let (rival_url, rival_key) = (url.clone(), owed.clone());
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::Before(Box::new(move || {
                let rival = open_kv(&rival_url).unwrap();
                assert_eq!(
                    batch::publish(&rival, &rival_key).unwrap(),
                    batch::Outcome::Published
                );
            })),
        );
        // The proxy closes after its one commit, so the guarded retry fails
        // to connect rather than observing the rival's publication.
        assert!(gated_io(|| batch::publish(&proxy, &owed)).is_err());
        assert_eq!(thread.join().unwrap(), REJECTED);
        published_once(&handle, &owed);
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_callback_flags_come_from_one_snapshot() {
        let (url, handle) = redis_fixture();
        let owed = owe_unpublished(&url, &handle);
        // The batch metadata's fired flag belongs to the same snapshot.
        let fired_in_metadata = |meta: Option<Value>| match meta {
            Some(Value::Map(meta)) => matches!(meta.get("fired_complete"), Some(Value::Bool(true))),
            other => panic!("{other:?}"),
        };
        let (meta, flags) = batch::callback_snapshot(&handle, "untouched-batch").unwrap();
        assert!(flags.contains(&("on_complete", true, false)));
        assert!(!fired_in_metadata(meta));
        // A publication between the reads must not read as neither owed nor
        // fired: the snapshot is refused and read again.
        let (rival_url, rival_key) = (url.clone(), owed);
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::Before(Box::new(move || {
                let rival = open_kv(&rival_url).unwrap();
                assert_eq!(
                    batch::publish(&rival, &rival_key).unwrap(),
                    batch::Outcome::Published
                );
            })),
        );
        assert!(gated_io(|| batch::callback_snapshot(&proxy, "untouched-batch")).is_err());
        assert_eq!(thread.join().unwrap(), REJECTED);
        let (meta, flags) = batch::callback_snapshot(&handle, "untouched-batch").unwrap();
        assert!(flags.contains(&("on_complete", false, true)));
        assert!(fired_in_metadata(meta));
    }
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_corrupt_owed_index_rejects_the_whole_terminal_write() {
        let (_, handle) = redis_fixture();
        let (id, pending) = one_member_batch(&handle, "sealed");
        kv_set(&handle, "jobs:callback_owed", &Value::Int(1), None).unwrap();
        let key = data_key(&id);
        let expected = conditional::read(&handle, &key).unwrap().unwrap();
        let mut record = state(&handle, &id);
        set_text(&mut record, "status", "cancelled");
        let next = Snapshot::prepare(&handle, &Value::Map(record)).unwrap();
        let cancel = || {
            conditional::write(
                &handle,
                &key,
                Some(&expected),
                &next,
                None,
                &id,
                std::slice::from_ref(&pending),
                None,
                false,
            )
        };
        assert!(cancel().is_err());
        assert_eq!(
            conditional::read(&handle, &key).unwrap(),
            Some(expected.clone())
        );
        assert!(matches!(kv_get(&handle, &pending).unwrap(), Value::String(s) if s == id));
        assert!(matches!(
            kv_get(&handle, "jobs:batch:untouched-batch:counter:pending").unwrap(),
            Value::Int(1)
        ));
        assert!(batch::dispatch(&handle, &mut None, 16).is_err());
        // Lease recovery does not depend on the callback index.
        assert_eq!(recover(&handle, 16).unwrap().requeued, 0);
        kv_del(&handle, "jobs:callback_owed").unwrap();
        assert!(cancel().unwrap());
        assert!(
            conditional::read(&handle, &batch::owed_key("untouched-batch", "on_complete"))
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            state(&handle, "cb-untouched-batch-on_complete").get("status"),
            Some(Value::String(s)) if s == "pending"
        ));
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_counted_death_confirms_only_the_original_terminal_write() {
        let (url, handle) = redis_fixture();
        let (id, pending) = fixture(&handle, "pending");
        let root = "jobs:batch:untouched-batch";
        let mut meta = HashMap::from([("status".into(), Value::String("sealed".into()))]);
        for (name, n) in [
            ("pending", 2),
            ("total", 2),
            ("cancelled", 0),
            ("dead", 0),
            ("succeeded", 0),
        ] {
            meta.insert(name.into(), Value::Int(n));
            kv_set(
                &handle,
                &format!("{root}:counter:{name}"),
                &Value::Int(n),
                None,
            )
            .unwrap();
        }
        kv_set(&handle, root, &Value::Map(meta), None).unwrap();
        let key = data_key(&id);
        let previous = conditional::read(&handle, &key).unwrap().unwrap();
        let mut data = state(&handle, &id);
        set_text(&mut data, "status", "dead");
        let publish = |store: &Value, receipt: &str| {
            let mut data = data.clone();
            set_text(&mut data, "_job_write_id", receipt);
            let next = Snapshot::prepare(store, &Value::Map(data)).unwrap();
            conditional::write(
                store,
                &key,
                Some(&previous),
                &next,
                None,
                &id,
                std::slice::from_ref(&pending),
                None,
                false,
            )
        };
        let (proxy, thread) = exec_proxy(&url, ExecFault::LoseAck);
        assert!(gated_io(|| publish(&proxy, "original")).is_err());
        assert_eq!(thread.join().unwrap(), COMMITTED);
        assert!(matches!(
            state(&handle, &id).get("_batch_counted"),
            Some(Value::Bool(true))
        ));
        assert!(publish(&handle, "original").unwrap());
        assert!(!publish(&handle, "different").unwrap());
        assert!(matches!(
            kv_get(&handle, &format!("{root}:counter:pending")).unwrap(),
            Value::Int(1)
        ));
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
