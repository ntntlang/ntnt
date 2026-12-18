//! Read-only view of the lease recovery backlog for `ntnt jobs status`.
//! Selection and classification mirror `recover`, which makes every change;
//! nothing here writes, repairs or recovers.
use super::*;

/// Due lease-index entries one status read inspects, earliest first.
pub(crate) const STATUS_LEASE_LIMIT: usize = MAX_RECOVERY;

/// Expired leases that recovery has not processed yet, classified as
/// `recover` would classify them at the same store-clock time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryBacklog {
    /// Claims that never started. Recovery requeues them.
    pub unstarted: u64,
    /// Execution leases. Recovery marks their jobs `outcome_unknown`.
    pub executing: u64,
    /// Due entries whose member, lease or job record cannot be decoded.
    /// Recovery cannot process them either.
    pub unreadable: u64,
    /// More entries are due than one read inspects.
    pub truncated: bool,
}

impl RecoveryBacklog {
    /// Whether every due entry was read and classified. Otherwise the
    /// counts are lower bounds.
    pub fn complete(&self) -> bool {
        !self.truncated && self.unreadable == 0
    }
}

/// Status counts each primary once, including across duplicate SCAN pages.
/// Do not use the generic KV list: its SQLite path skips row decoding errors
/// and matches prefixes case-insensitively. A failed walk cannot prove zero.
pub(crate) fn job_ids(handle: &Value) -> Result<Vec<String>> {
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let shared = get_sqlite_kv(handle)?;
            let db = wait_for_lock(&shared)?;
            let mut stmt = db
                .conn
                .prepare_cached(
                    "SELECT key FROM _kv WHERE key >= 'jobs:data:' AND key < 'jobs:data;'
                 AND (expires_at IS NULL OR expires_at > ?)",
                )
                .map_err(conditional::error)?;
            let rows = stmt
                .query_map([db.clock.now()], |row| row.get::<_, String>(0))
                .map_err(conditional::error)?;
            let mut ids = Vec::new();
            for row in rows {
                let key = row.map_err(conditional::error)?;
                if !key.ends_with(":__type") {
                    let id = key
                        .strip_prefix("jobs:data:")
                        .ok_or_else(|| conditional::error(()))?;
                    ids.push(id.to_owned());
                }
            }
            Ok(ids)
        }
        KVBackend::Redis => {
            let mut ids = Vec::new();
            let mut cursor = None;
            loop {
                let page =
                    reconciliation::page(handle, cursor.as_deref()).map_err(conditional::error)?;
                ids.extend(page.ids);
                cursor = page.next;
                if cursor.is_none() {
                    break;
                }
            }
            ids.sort_unstable();
            ids.dedup();
            Ok(ids)
        }
    }
}

/// The job store's clock, from the same source recovery uses: Redis or
/// Valkey server time, or this host's clock for SQLite. Nanoseconds since
/// the Unix epoch.
pub(crate) fn store_now_ns(handle: &Value) -> Result<u128> {
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            #[cfg(test)]
            if let Some(seconds) = fixed_sqlite_seconds(handle)? {
                return Ok(u128::try_from(seconds).map_err(conditional::error)? * 1_000_000_000);
            }
            Ok(SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(conditional::error)?
                .as_nanos())
        }
        KVBackend::Redis => {
            let (seconds, micros): (u64, u64) =
                conditional::redis_call(handle, |conn| redis::cmd("TIME").query(conn))?;
            Ok(u128::from(seconds) * 1_000_000_000 + u128::from(micros) * 1_000)
        }
    }
}

#[cfg(test)]
fn fixed_sqlite_seconds(handle: &Value) -> Result<Option<i64>> {
    let store = get_sqlite_kv(handle)?;
    let clock = store.lock().map_err(conditional::error)?.clock;
    Ok(clock.fixed)
}

/// One bounded, consistent read of the due lease index at `now_ms` on the
/// store clock. SQLite reads in one deferred transaction and Redis or Valkey
/// in one read-only script, so a recovery or renewal that commits meanwhile
/// is either wholly visible or not at all.
pub(crate) fn recovery_backlog(
    handle: &Value,
    now_ms: i64,
    limit: usize,
) -> Result<RecoveryBacklog> {
    let limit = limit.min(MAX_RECOVERY);
    // One extra entry shows whether more are due than this read inspects.
    let entries = match get_backend_type(handle)? {
        KVBackend::SQLite => sql_entries(handle, now_ms, limit + 1)?,
        KVBackend::Redis => redis_entries(handle, now_ms, limit + 1)?,
    };
    let mut backlog = RecoveryBacklog {
        truncated: entries.len() > limit,
        ..RecoveryBacklog::default()
    };
    for entry in entries.iter().take(limit) {
        match entry.state(now_ms) {
            State::Unstarted => backlog.unstarted += 1,
            State::Executing => backlog.executing += 1,
            State::Unreadable => backlog.unreadable += 1,
            State::Nothing => {}
        }
    }
    Ok(backlog)
}

/// A due-index member and the records `recover` reads for it.
struct Entry {
    member: String,
    /// The job the member names, or `None` if it names none.
    id: Option<String>,
    /// Raw lease and job records. `Err` when a key holds the wrong type.
    lease: std::result::Result<Option<Snapshot>, ()>,
    primary: std::result::Result<Option<Snapshot>, ()>,
}

enum State {
    Unstarted,
    Executing,
    Unreadable,
    /// Recovery would change no job: the entry is stale, or not expired.
    Nothing,
}

impl Entry {
    /// What `recover` would do with this entry at `now`, without doing it.
    fn state(&self, now: i64) -> State {
        let Some(id) = &self.id else {
            return State::Unreadable;
        };
        let lease: Lease = match &self.lease {
            Ok(Some(raw)) => match serde_json::from_value(value_to_json(&raw.value())) {
                Ok(lease) => lease,
                Err(_) => return State::Unreadable,
            },
            Ok(None) => return State::Nothing,
            Err(()) => return State::Unreadable,
        };
        // A member from before a renewal, or a lease that is still live.
        if self.member != due_key(id, &lease) || lease.deadline_ms > now {
            return State::Nothing;
        }
        let data = match &self.primary {
            Ok(Some(raw)) => match raw.value() {
                Value::Map(data) => data,
                _ => return State::Unreadable,
            },
            Ok(None) => return State::Nothing,
            Err(()) => return State::Unreadable,
        };
        if text(&data, "claim_token") != Some(lease.token.as_str()) {
            return State::Nothing;
        }
        match (lease.phase.as_str(), text(&data, "status")) {
            ("claimed", Some("claimed")) => State::Unstarted,
            ("executing", Some("active")) => State::Executing,
            _ => State::Nothing,
        }
    }
}

fn sql_entries(handle: &Value, now: i64, limit: usize) -> Result<Vec<Entry>> {
    let shared = get_sqlite_kv(handle)?;
    let mut guard = shared.lock().map_err(conditional::error)?;
    let clock = guard.clock;
    // A deferred transaction reads one snapshot and takes no write lock.
    let tx = guard
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(conditional::error)?;
    let mut store = Store::sql(&tx, clock);
    let due = store.due(now, limit).map_err(conditional::error)?;
    let mut entries = Vec::with_capacity(due.len());
    for (member, id) in due {
        entries.push(Entry {
            lease: Ok(store.read(&lease_key(&id)).map_err(conditional::error)?),
            primary: Ok(store.read(&data_key(&id)).map_err(conditional::error)?),
            member,
            id: Some(id),
        });
    }
    // Dropping the transaction rolls it back; it wrote nothing.
    Ok(entries)
}

/// The members `recover` selects (`Store::due`) and, for each, the lease
/// and job records with their legacy type hints, read in one atomic script
/// that Redis refuses to let write. Keys follow `due_key`, `lease_key` and
/// `data_key`. Lua 5.1: no `goto` or `continue`.
static DUE_ENTRIES: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
    redis::Script::new(
        r#"#!lua flags=no-writes
local function read(key)
    local kind = redis.call('TYPE', key)
    if type(kind) == 'table' then kind = kind['ok'] end
    if kind == 'none' then return 'none', '' end
    if kind ~= 'string' then return 'wrongtype', '' end
    return 'string', redis.call('GET', key)
end
local index = redis.call('TYPE', KEYS[1])
if type(index) == 'table' then index = index['ok'] end
if index == 'none' then return {} end
if index ~= 'zset' then
    return redis.error_reply('WRONGTYPE job lease index has the wrong Redis type')
end
local out = {}
local due = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', ARGV[1], 'LIMIT', 0, ARGV[2])
for _, member in ipairs(due) do
    out[#out + 1] = member
    local id = string.match(member, '^jobs:lease_due:[^:]*:(.*):[^:]*$')
    if id then
        for _, key in ipairs({'jobs:lease:' .. id, 'jobs:data:' .. id}) do
            local tag, value = read(key)
            local type_tag, type_value = read(key .. ':__type')
            out[#out + 1] = tag
            out[#out + 1] = value
            out[#out + 1] = type_tag
            out[#out + 1] = type_value
        end
    else
        for _ = 1, 8 do out[#out + 1] = '' end
    end
end
return out
"#,
    )
});

/// Fields per member in the `DUE_ENTRIES` reply.
const DUE_FIELDS: usize = 9;

fn redis_entries(handle: &Value, now: i64, limit: usize) -> Result<Vec<Entry>> {
    let fields: Vec<String> = conditional::redis_call(handle, |conn| {
        DUE_ENTRIES.key(DUE).arg(now).arg(limit).invoke(conn)
    })?;
    if !fields.len().is_multiple_of(DUE_FIELDS) {
        return Err(conditional::error(()));
    }
    Ok(fields
        .chunks(DUE_FIELDS)
        .map(|fields| {
            // Raw value, then the legacy `:__type` hint, as `Store::read`.
            let record = |at: usize| {
                let kind = match fields[at + 2].as_str() {
                    "none" => None,
                    "string" => Some(fields[at + 3].clone()),
                    _ => return Err(()),
                };
                match fields[at].as_str() {
                    "none" => Ok(None),
                    "string" => Ok(Some(Snapshot {
                        raw: fields[at + 1].clone(),
                        kind,
                        redis: true,
                    })),
                    _ => Err(()),
                }
            };
            Entry {
                member: fields[0].clone(),
                id: member_id(&fields[0]),
                lease: record(1),
                primary: record(5),
            }
        })
        .collect())
}

/// The job ID in a Redis due member, parsed as `Store::due` parses it.
fn member_id(member: &str) -> Option<String> {
    member
        .strip_prefix(DUE_PREFIX)
        .and_then(|s| s.split_once(':'))
        .and_then(|(_, s)| s.rsplit_once(':'))
        .map(|(id, _)| id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_fixture::HANG_GUARD;

    // Public handles stay registered for TTL maintenance, which can hold the
    // store briefly. Retry only that local contention.
    fn retrying<T>(mut operation: impl FnMut() -> Result<T>) -> T {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            match operation() {
                Err(error)
                    if conditional::contention_label(&error) == Some("local_busy")
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::yield_now()
                }
                result => return result.unwrap(),
            }
        }
    }

    fn redis(handle: &Value) -> bool {
        get_backend_type(handle).unwrap() == KVBackend::Redis
    }

    /// A ready job claimed by one worker for 60 seconds.
    fn claimed(handle: &Value, id: &str) -> Claim {
        let pending = format!("jobs:pending:05:0000000000:{id}");
        let data = HashMap::from([
            ("id".to_owned(), Value::String(id.into())),
            ("status".to_owned(), Value::String("pending".into())),
            ("pending_key".to_owned(), Value::String(pending.clone())),
        ]);
        kv_set(handle, &data_key(id), &Value::Map(data), None).unwrap();
        kv_set(handle, &pending, &Value::String(id.into()), None).unwrap();
        let claim = retrying(|| {
            super::super::claim(
                handle,
                "jobs:pending:05:",
                "jobs:pending:05:~",
                "worker",
                60_000,
            )
        })
        .expect("seeded job was not claimable");
        assert_eq!(claim.id, id);
        claim
    }

    /// Authorize execution, as a worker does before `perform`.
    fn executing(handle: &Value, id: &str) -> Claim {
        let claim = claimed(handle, id);
        let mut data = claim.data.clone();
        set_text(&mut data, "status", "active");
        let next = Snapshot::prepare(handle, &Value::Map(data)).unwrap();
        let path = data_key(id);
        let active = Some(&claim.snapshot);
        assert!(retrying(|| conditional::write(
            handle,
            &path,
            active,
            &next,
            None,
            id,
            &[],
            None,
            true
        )));
        assert_eq!(lease(handle, id).phase, "executing");
        claim
    }

    fn lease(handle: &Value, id: &str) -> Lease {
        retrying(|| get(handle, id)).expect("lease is missing")
    }

    /// Move a lease's deadline (and its index member) to `deadline_ms`.
    fn move_deadline(handle: &Value, id: &str, deadline_ms: i64) {
        retrying(|| {
            transaction(handle, |store| {
                let mut lease = store.lease(id)?.unwrap();
                store.remove_due(&due_key(id, &lease))?;
                lease.deadline_ms = deadline_ms;
                store.save_lease(id, &lease)
            })
        });
    }

    /// Add a bare due-index member, as a crash or a manual edit could leave.
    fn add_member(handle: &Value, deadline_ms: i64, member: &str, id: &str) {
        if redis(handle) {
            conditional::redis_call(handle, |conn| {
                redis::cmd("ZADD")
                    .arg(DUE)
                    .arg(deadline_ms)
                    .arg(member)
                    .query::<()>(conn)
            })
            .unwrap();
        } else {
            kv_set(handle, member, &Value::String(id.into()), None).unwrap();
        }
    }

    fn backlog(handle: &Value, now_ms: i64, limit: usize) -> RecoveryBacklog {
        recovery_backlog(handle, now_ms, limit).unwrap()
    }

    fn unstarted(n: u64) -> RecoveryBacklog {
        RecoveryBacklog {
            unstarted: n,
            ..RecoveryBacklog::default()
        }
    }

    /// Every stored value, plus Redis sorted-set members, for read-only checks.
    fn dump(handle: &Value) -> Vec<String> {
        let mut keys = kv_list(handle, None).unwrap();
        keys.sort();
        let mut state: Vec<String> = keys
            .iter()
            .map(|key| format!("{key}={:?}", conditional::read(handle, key).unwrap()))
            .collect();
        if redis(handle) {
            for index in [DUE, READY] {
                let members: Vec<String> = conditional::redis_call(handle, |conn| {
                    redis::cmd("ZRANGE")
                        .arg(index)
                        .arg(0)
                        .arg(-1)
                        .arg("WITHSCORES")
                        .query(conn)
                })
                .unwrap();
                state.push(format!("{index}={members:?}"));
            }
        }
        state
    }

    /// One contract for both backends. `fresh` returns an empty store whose
    /// clock is either fixed (SQLite) or the real server clock (Redis), so
    /// every expectation is derived from the deadlines actually stored.
    fn backlog_contract(fresh: &dyn Fn() -> Value) {
        // An empty index, whatever the time.
        let handle = fresh();
        assert_eq!(backlog(&handle, i64::MAX, 4), RecoveryBacklog::default());

        // A claim is due exactly at its deadline, not a millisecond before.
        let handle = fresh();
        claimed(&handle, "unstarted");
        let deadline = lease(&handle, "unstarted").deadline_ms;
        assert_eq!(
            backlog(&handle, deadline - 1, 4),
            RecoveryBacklog::default()
        );
        assert_eq!(backlog(&handle, deadline, 4), unstarted(1));

        // Expired execution is reported apart: recovery makes it unknown.
        let handle = fresh();
        executing(&handle, "executing");
        let deadline = lease(&handle, "executing").deadline_ms;
        assert_eq!(
            backlog(&handle, deadline - 1, 4),
            RecoveryBacklog::default()
        );
        let executing_only = RecoveryBacklog {
            executing: 1,
            ..RecoveryBacklog::default()
        };
        assert_eq!(backlog(&handle, deadline, 4), executing_only);

        // A renewed lease is not due at its original deadline, and a member
        // left at that deadline is stale rather than a second claim.
        let handle = fresh();
        let claim = claimed(&handle, "renewed");
        let original = lease(&handle, "renewed").deadline_ms;
        // A day: no plausible server clock step can order these the other way.
        assert!(retrying(|| renew(
            &handle,
            "renewed",
            &claim.token,
            86_400_000
        )));
        let renewed = lease(&handle, "renewed").deadline_ms;
        assert!(renewed > original);
        let old_member = format!("{DUE_PREFIX}{original:020}:renewed:{}", claim.token);
        add_member(&handle, original, &old_member, "renewed");
        assert_eq!(backlog(&handle, original, 4), RecoveryBacklog::default());
        assert_eq!(backlog(&handle, renewed - 1, 4), RecoveryBacklog::default());
        assert_eq!(backlog(&handle, renewed, 4), unstarted(1));

        // Missing and malformed records. A member without a lease is only
        // index cleanup; an undecodable lease or job record stops recovery,
        // so the count cannot be exact.
        let handle = fresh();
        add_member(
            &handle,
            1,
            &format!("{DUE_PREFIX}{:020}:ghost:token", 1),
            "ghost",
        );
        add_member(
            &handle,
            1,
            &format!("{DUE_PREFIX}{:020}:broken:token", 1),
            "broken",
        );
        kv_set(
            &handle,
            &lease_key("broken"),
            &Value::String("not a lease".into()),
            None,
        )
        .unwrap();
        claimed(&handle, "corrupt-record");
        move_deadline(&handle, "corrupt-record", 1);
        kv_set(
            &handle,
            &data_key("corrupt-record"),
            &Value::String("not a job".into()),
            None,
        )
        .unwrap();
        let malformed = backlog(&handle, 1, 4);
        assert_eq!(
            malformed,
            RecoveryBacklog {
                unreadable: 2,
                ..RecoveryBacklog::default()
            }
        );
        assert!(!malformed.complete());

        // The read is bounded: one entry past the limit marks a lower bound.
        let handle = fresh();
        for id in ["first", "second"] {
            claimed(&handle, id);
            move_deadline(&handle, id, 1);
        }
        let first = backlog(&handle, 1, 1);
        assert_eq!(
            first,
            RecoveryBacklog {
                unstarted: 1,
                truncated: true,
                ..RecoveryBacklog::default()
            }
        );
        assert!(!first.complete());
        assert_eq!(backlog(&handle, 1, 2), unstarted(2));

        // The classification is what recovery then does, at a sample of the
        // same clock, and reading changes nothing. Recovery only cleans up a
        // lease whose job record is gone or names another claim.
        let handle = fresh();
        claimed(&handle, "unstarted");
        executing(&handle, "executing");
        claimed(&handle, "live");
        let mismatch = claimed(&handle, "mismatch");
        claimed(&handle, "orphan");
        for id in ["unstarted", "executing", "mismatch", "orphan"] {
            move_deadline(&handle, id, 1);
        }
        let mut other = mismatch.data.clone();
        set_text(&mut other, "claim_token", "another-claim");
        kv_set(&handle, &data_key("mismatch"), &Value::Map(other), None).unwrap();
        kv_del(&handle, &data_key("orphan")).unwrap();
        // 2100-01-01: live whatever the server clock reads.
        move_deadline(&handle, "live", 4_102_444_800_000);
        let now = i64::try_from(store_now_ns(&handle).unwrap() / 1_000_000).unwrap();
        let before = dump(&handle);
        let pending = RecoveryBacklog {
            unstarted: 1,
            executing: 1,
            ..RecoveryBacklog::default()
        };
        assert_eq!(backlog(&handle, now, 4), pending);
        assert_eq!(
            dump(&handle),
            before,
            "status inspection wrote to the store"
        );
        let recovered = retrying(|| recover(&handle, 64));
        assert_eq!((recovered.requeued, recovered.unknown), (1, 1));
        assert_eq!(backlog(&handle, now, 4), RecoveryBacklog::default());
    }

    #[test]
    fn sqlite_backlog_matches_recovery() {
        backlog_contract(&|| {
            let handle = open_kv("sqlite::memory:").unwrap();
            set_sqlite_test_time(&handle, 100);
            handle
        });
    }

    #[test]
    fn sqlite_store_clock_is_the_recovery_clock() {
        let handle = open_kv("sqlite::memory:").unwrap();
        set_sqlite_test_time(&handle, -1);
        assert!(
            store_now_ns(&handle).is_err(),
            "invalid clock is not epoch zero"
        );
        set_sqlite_test_time(&handle, 100);
        assert_eq!(store_now_ns(&handle).unwrap(), 100_000_000_000);
        // A claim at that clock gets a deadline 60 s later, and is due then.
        claimed(&handle, "job");
        assert_eq!(lease(&handle, "job").deadline_ms, 160_000);
    }

    #[test]
    fn member_id_matches_due_keys() {
        let lease = Lease {
            owner: "worker".into(),
            token: "token".into(),
            phase: "claimed".into(),
            deadline_ms: 1,
            pending_key: String::new(),
            ready_status: "pending".into(),
        };
        for id in ["plain", "batch:callback:7", ""] {
            assert_eq!(member_id(&due_key(id, &lease)).as_deref(), Some(id));
        }
        assert_eq!(member_id("jobs:lease_due:garbage"), None);
    }

    fn redis_store() -> Value {
        // Disposable database; these contracts run serially, as in CI.
        let url = std::env::var("NTNT_RETENTION_TEST_REDIS").unwrap();
        let handle = open_kv(&url).unwrap();
        conditional::redis_call(&handle, |conn| redis::cmd("FLUSHDB").query::<()>(conn)).unwrap();
        handle
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_backlog_matches_recovery() {
        backlog_contract(&redis_store);
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_backlog_reports_wrong_types_without_failing() {
        let handle = redis_store();
        let call = |cmd: &mut redis::Cmd| {
            conditional::redis_call(&handle, |conn| cmd.query::<()>(conn)).unwrap();
        };
        // A member that names no job, and records of the wrong type.
        call(
            redis::cmd("ZADD")
                .arg(DUE)
                .arg(1)
                .arg("jobs:lease_due:garbage"),
        );
        call(redis::cmd("RPUSH").arg(lease_key("listy")).arg("x"));
        add_member(
            &handle,
            1,
            &format!("{DUE_PREFIX}{:020}:listy:token", 1),
            "listy",
        );
        claimed(&handle, "hashy");
        move_deadline(&handle, "hashy", 1);
        call(redis::cmd("DEL").arg(data_key("hashy")));
        call(redis::cmd("HSET").arg(data_key("hashy")).arg("f").arg("v"));
        assert_eq!(
            backlog(&handle, 1, 4),
            RecoveryBacklog {
                unreadable: 3,
                ..RecoveryBacklog::default()
            }
        );
        // A corrupt index fails the read instead of reporting zero.
        call(redis::cmd("DEL").arg(DUE));
        call(redis::cmd("SET").arg(DUE).arg("x"));
        let error = recovery_backlog(&handle, 1, 4).unwrap_err().to_string();
        assert!(error.contains("wrong_type"), "{error}");
    }
}
