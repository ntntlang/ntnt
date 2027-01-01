//! Small conditional KV writes used to retry job state persistence safely.
//! No retention indexes, policies, backfill, or capacity accounting.
use super::*;
use rusqlite::OptionalExtension;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(super) raw: String,
    pub(super) kind: Option<String>,
    pub(super) redis: bool,
}
impl Snapshot {
    pub(crate) fn encoded_len(&self) -> usize {
        self.raw.len()
    }
    pub fn value(&self) -> Value {
        if self.redis {
            deserialize_value_envelope(&self.raw, self.kind.as_deref())
        } else {
            deserialize_value(&self.raw, self.kind.as_deref().unwrap_or("string"))
        }
    }
    pub fn prepare(handle: &Value, value: &Value) -> Result<Self> {
        if get_backend_type(handle)? == KVBackend::Redis {
            Ok(Self {
                raw: serialize_value_envelope("Job state", value)?,
                kind: None,
                redis: true,
            })
        } else {
            let (raw, kind) = serialize_value("Job state", value)?;
            Ok(Self {
                raw,
                kind: Some(kind),
                redis: false,
            })
        }
    }
}
pub(super) fn error<E>(_: E) -> IntentError {
    IntentError::runtime_error("job state storage operation failed")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StorageFailure {
    LocalBusy,
    MigrationBusy,
    Busy,
    Conflict,
    // No socket at entry on a queue with caller command limits. Never
    // inferred from a driver error, which could follow a committed write.
    CommandSocketUnavailable,
    Connection,
    Permission,
    WrongType,
    Command,
    Other,
}

impl StorageFailure {
    pub(super) fn from_redis(error: &redis::RedisError) -> Self {
        let message = error.to_string().to_ascii_uppercase();
        if transport::lost_stream(error) {
            Self::Connection
        } else if message.contains("READY_INDEX_BUSY") {
            Self::MigrationBusy
        } else if message.contains("TRANSACTION CONFLICTED") {
            Self::Conflict
        } else if message.contains("NOPERM") || message.contains("NOAUTH") {
            Self::Permission
        } else if message.contains("WRONGTYPE") || error.kind() == redis::ErrorKind::TypeError {
            Self::WrongType
        } else if message.contains("BUSY") || message.contains("TRYAGAIN") {
            Self::Busy
        } else if error.kind() == redis::ErrorKind::ResponseError {
            Self::Command
        } else {
            Self::Other
        }
    }
    pub(super) fn retryable(self) -> bool {
        matches!(self, Self::Busy | Self::Conflict)
    }
    fn label(self) -> &'static str {
        match self {
            Self::LocalBusy => "local_busy",
            Self::MigrationBusy => "migration_busy",
            Self::Busy => "busy",
            Self::Conflict => "conflict",
            Self::CommandSocketUnavailable | Self::Connection => "connection",
            Self::Permission => "permission",
            Self::WrongType => "wrong_type",
            Self::Command => "command",
            Self::Other => "other",
        }
    }
    fn message(self) -> String {
        format!("job state storage operation failed ({})", self.label())
    }
    pub(super) fn intent(self) -> IntentError {
        IntentError::runtime_error(self.message())
    }
}

pub(crate) fn is_permission_error(error: &IntentError) -> bool {
    matches!(error, IntentError::RuntimeError { message, .. } if message == &StorageFailure::Permission.message())
}

/// The storage label carried by a retryable contention error, if any.
pub(crate) fn contention_label(error: &IntentError) -> Option<&'static str> {
    let message = error.to_string();
    ["(local_busy)", "(migration_busy)", "(busy)", "(conflict)"]
        .into_iter()
        .find(|label| message.contains(label))
        .map(|label| &label[1..label.len() - 1])
}

pub(crate) fn is_contention_error(error: &IntentError) -> bool {
    contention_label(error).is_some()
}

static REDIS_TRANSACTION_CONFLICTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(super) fn record_redis_transaction_conflict() {
    REDIS_TRANSACTION_CONFLICTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn redis_transaction_conflicts() -> u64 {
    REDIS_TRANSACTION_CONFLICTS.load(std::sync::atomic::Ordering::Relaxed)
}

// Keep local ownership waits and transaction backoff on the same monotonic
// clock. A synchronous test scope can drive these waits without changing I/O.
#[cfg(test)]
pub(crate) mod timing {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    pub(super) struct Clock {
        pub start: Instant,
        pub elapsed: Cell<Duration>,
        pub step: Box<dyn Fn(Duration, Duration)>,
    }

    tokio::task_local! {
        pub(super) static CLOCK: Clock;
        static GATED_IO: ();
    }

    // A proxy, stand-in or competing migrator deliberately stops progress.
    // Use only the harness watchdog for unrelated real I/O and lock expiry.
    pub(crate) fn gated_io<T>(run: impl FnOnce() -> T) -> T {
        GATED_IO.sync_scope((), run)
    }

    pub(crate) fn external_limit(normal: Duration) -> Duration {
        GATED_IO
            .try_with(|_| crate::system_fixture::HANG_GUARD)
            .unwrap_or(normal)
    }

    pub(in crate::stdlib::kv) fn controlled<T>(
        step: impl Fn(Duration, Duration) + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        CLOCK.sync_scope(
            Clock {
                start: Instant::now(),
                elapsed: Cell::new(Duration::ZERO),
                step: Box::new(step),
            },
            run,
        )
    }
}

pub(super) fn wait_now() -> std::time::Instant {
    #[cfg(test)]
    if let Ok(now) = timing::CLOCK.try_with(|c| c.start + c.elapsed.get()) {
        return now;
    }
    std::time::Instant::now()
}

pub(super) fn wait(duration: Duration) {
    #[cfg(test)]
    if timing::CLOCK
        .try_with(|c| {
            let elapsed = c.elapsed.get() + duration;
            c.elapsed.set(elapsed);
            (c.step)(elapsed, duration);
        })
        .is_ok()
    {
        return;
    }
    std::thread::sleep(duration);
}

fn lock_redis_store(
    shared: &Arc<Mutex<RedisKV>>,
) -> std::result::Result<std::sync::MutexGuard<'_, RedisKV>, StorageFailure> {
    let deadline = wait_now() + Duration::from_millis(250);
    loop {
        match shared.try_lock() {
            Ok(store) => return Ok(store),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(StorageFailure::Other),
            Err(std::sync::TryLockError::WouldBlock) => {
                if wait_now() >= deadline {
                    return Err(StorageFailure::LocalBusy);
                }
                wait(Duration::from_millis(1));
            }
        }
    }
}
pub(super) fn sql_read(
    conn: &Connection,
    key: &str,
    clock: ExpiryClock,
) -> Result<Option<Snapshot>> {
    conn.query_row(
        "SELECT value,type FROM _kv WHERE key=? AND (expires_at IS NULL OR expires_at>?)",
        params![key, clock.now()],
        |r| {
            Ok(Snapshot {
                raw: r.get(0)?,
                kind: Some(r.get(1)?),
                redis: false,
            })
        },
    )
    .optional()
    .map_err(error)
}
/// A trigger can ignore a required write without returning an SQL error.
/// Treat zero changes as failure so the caller rolls back the other keys.
pub(super) fn sql_put(
    conn: &Connection,
    clock: ExpiryClock,
    key: &str,
    value: &Snapshot,
    ttl: Option<i64>,
) -> Result<()> {
    let expires = ttl
        .map(|t| clock.now().checked_add(t).ok_or_else(|| error(())))
        .transpose()?;
    let rows = conn.execute(
        "INSERT INTO _kv(key,value,type,expires_at) VALUES(?,?,?,?)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,type=excluded.type,expires_at=excluded.expires_at",
        params![key, value.raw, value.kind, expires],
    ).map_err(error)?;
    if rows != 1 {
        return Err(error(()));
    }
    Ok(())
}

pub(in crate::stdlib) fn job_socket_wait() -> Duration {
    let timeout = Duration::from_secs(1);
    #[cfg(test)]
    let timeout = timing::external_limit(timeout);
    timeout
}

// A worker may share this socket with application calls. Determine the
// budget from the operation, never from whether the handle is private.
#[derive(Clone, Copy)]
pub(super) enum Guard {
    Caller,
    Coordination,
}

pub(super) fn redis_call_raw<T>(
    handle: &Value,
    call: impl FnOnce(&mut RedisSocket) -> redis::RedisResult<T>,
) -> std::result::Result<T, StorageFailure> {
    guarded_call(handle, Guard::Coordination, call)
}

pub(super) fn guarded_call<T>(
    handle: &Value,
    role: Guard,
    call: impl FnOnce(&mut RedisSocket) -> redis::RedisResult<T>,
) -> std::result::Result<T, StorageFailure> {
    let shared = get_redis_kv(handle).map_err(|_| StorageFailure::Other)?;
    let mut store = lock_redis_store(&shared)?;
    store.conn.begin_job()?;
    let result = store.conn.guard(Some(role)).and_then(|_| {
        let result = call(&mut store.conn);
        // Both drivers still have typed I/O evidence here. Connection also
        // covers pre-dispatch failures, so don't infer a timeout from it.
        if result.as_ref().is_err_and(redis::RedisError::is_timeout) {
            crate::stdlib::jobs::outcome::job_store_timeout();
        }
        result
    });
    // The command itself may already have retired the socket. A failure
    // restoring the ordinary wait policy must not undo a confirmed result.
    if result.as_ref().is_err_and(transport::lost_stream) || store.conn.guard(None).is_err() {
        store.conn.reconnect();
    }
    result.map_err(|error| StorageFailure::from_redis(&error))
}

pub(super) fn redis_call<T>(
    handle: &Value,
    f: impl FnMut(&mut RedisSocket) -> redis::RedisResult<T>,
) -> Result<T> {
    redis_call_or_busy(handle, Guard::Caller, f, Err)
}

// Only a miss before the first dispatch can use the renewal helper. After
// a conflict, BUSY or an I/O failure, never switch an attempted operation.
pub(super) fn redis_call_or_busy<T>(
    handle: &Value,
    role: Guard,
    mut f: impl FnMut(&mut RedisSocket) -> redis::RedisResult<T>,
    unavailable: impl FnOnce(IntentError) -> Result<T>,
) -> Result<T> {
    const ATTEMPTS: usize = 32;
    for attempt in 0..ATTEMPTS {
        match guarded_call(handle, role, |conn| f(conn)) {
            Ok(value) => return Ok(value),
            Err(
                failure @ (StorageFailure::LocalBusy | StorageFailure::CommandSocketUnavailable),
            ) if attempt == 0 => {
                return unavailable(failure.intent());
            }
            Err(failure) if failure.retryable() && attempt + 1 < ATTEMPTS => {
                if failure == StorageFailure::Conflict {
                    record_redis_transaction_conflict();
                }
                let base = 1_u64 << attempt.min(3);
                let jitter = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |time| u64::from(time.subsec_nanos()) % (base + 1));
                wait(Duration::from_millis(base + jitter));
            }
            Err(failure) => {
                if failure == StorageFailure::Conflict {
                    record_redis_transaction_conflict();
                }
                return Err(failure.intent());
            }
        }
    }
    unreachable!()
}
pub(crate) fn read(handle: &Value, key: &str) -> Result<Option<Snapshot>> {
    read_with_guard(handle, key, Guard::Caller)
}

pub(crate) fn read_for_settlement(handle: &Value, key: &str) -> Result<Option<Snapshot>> {
    read_with_guard(handle, key, Guard::Coordination)
}

fn read_with_guard(handle: &Value, key: &str, guard: Guard) -> Result<Option<Snapshot>> {
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let store = get_sqlite_kv(handle)?;
            let store = store.lock().map_err(error)?;
            sql_read(&store.conn, key, store.clock)
        }
        KVBackend::Redis => redis_call_or_busy(
            handle,
            guard,
            |conn| {
                let (raw, kind): (Option<String>, Option<String>) = redis::cmd("MGET")
                    .arg(key)
                    .arg(format!("{key}:__type"))
                    .query(conn)?;
                Ok(raw.map(|raw| Snapshot {
                    raw,
                    kind,
                    redis: true,
                }))
            },
            Err,
        ),
    }
}

// Exact terminal/ready receipts acknowledge an already committed mutation,
// whose lease was removed. Only a receipt permitting more execution needs
// ownership; raw snapshot equality above includes the stable _job_write_id.
fn execution_receipt(next: &Snapshot) -> bool {
    matches!(next.value(), Value::Map(m)
        if matches!(m.get("status"), Some(Value::String(s)) if s == "claimed" || s == "active"))
}

/// Publish state and related queue changes in one transaction. A repeat of the
/// same prepared write is acknowledged without refreshing TTL or republishing
/// a pending key that another worker may already have claimed.
// Each argument is a distinct input to the single commit script.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write(
    handle: &Value,
    key: &str,
    expected: Option<&Snapshot>,
    next: &Snapshot,
    ttl: Option<i64>,
    owner: &str,
    remove: &[String],
    pending: Option<&str>,
    require_lease: bool,
) -> Result<bool> {
    // An invalid EX argument would only fail when the commit script reaches
    // that SET, after its earlier writes: reject it before any commit runs.
    if ttl.is_some_and(|t| {
        t <= 0
            || now_unix()
                .checked_add(t)
                .and_then(|s| s.checked_mul(1000))
                .is_none()
    }) {
        return Err(error(()));
    }
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let store = get_sqlite_kv(handle)?;
            let mut store = store.lock().map_err(error)?;
            let clock = store.clock;
            let tx = store
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(error)?;
            let current = sql_read(&tx, key, clock)?;
            if current.as_ref() == Some(next) {
                if require_lease && execution_receipt(next) {
                    return job_leases::sql_transition(&tx, clock, key, expected, next, true);
                }
                return Ok(true);
            }
            if current.as_ref() != expected {
                return Ok(false);
            }
            if !job_leases::sql_transition(&tx, clock, key, expected, next, require_lease)? {
                return Ok(false);
            }
            sql_put(&tx, clock, key, next, ttl)?;
            for key in remove {
                let tagged = key
                    .starts_with("jobs:unique:")
                    .then(|| format!("v1:{owner}"));
                let removed = tx
                    .execute(
                        "DELETE FROM _kv WHERE key=?1 AND type='string' AND value IN (?2,?3)",
                        params![key, owner, tagged],
                    )
                    .map_err(error)?;
                if removed == 1 && job_leases::is_pending_key(key) {
                    job_leases::sql_remove_ready(&tx, clock, key, expected)?;
                }
                // Absence and a newer owner are fine. A skipped release isn't.
                if removed == 0 && (tagged.is_some() || job_leases::is_pending_key(key)) {
                    if let Some(row) = sql_read(&tx, key, clock)? {
                        if row.raw == owner || tagged.as_ref() == Some(&row.raw) {
                            return Err(error(()));
                        }
                    }
                }
            }
            if let Some(key) = pending {
                job_leases::sql_put_ready(&tx, clock, key, owner, next)?;
            }
            tx.commit().map_err(error)?;
            Ok(true)
        }
        KVBackend::Redis => redis_call_or_busy(
            handle,
            if require_lease {
                Guard::Coordination
            } else {
                Guard::Caller
            },
            |conn| {
                job_leases::redis_write(
                    conn,
                    key,
                    expected,
                    next,
                    ttl,
                    owner,
                    remove,
                    pending,
                    require_lease,
                    execution_receipt,
                )
            },
            Err,
        ),
    }
}

#[cfg(test)]
pub(super) fn wait_for_reconnect(handle: &Value) {
    let shared = get_redis_kv(handle).unwrap();
    let deadline = std::time::Instant::now() + crate::system_fixture::HANG_GUARD;
    while shared.lock().unwrap().conn.reconnecting() {
        assert!(
            std::time::Instant::now() < deadline,
            "reconnect did not finish"
        );
        std::thread::yield_now();
    }
}

#[cfg(test)]
pub(crate) fn check_redis_reconnect(handle: &Value) {
    let key = "conditional-reconnect-test";
    let next = Snapshot::prepare(handle, &Value::String("prepared".into())).unwrap();
    {
        let store = get_redis_kv(handle).unwrap();
        let mut store = store.lock().unwrap();
        redis::cmd("QUIT").query::<String>(&mut store.conn).unwrap();
    }
    assert!(write(
        handle,
        key,
        None,
        &next,
        Some(60),
        "owner",
        &[],
        None,
        false
    )
    .is_err());
    // Handoff must also heal ordinary KV callers, without a conditional poll.
    wait_for_reconnect(handle);
    assert!(matches!(kv_get(handle, key).unwrap(), Value::Unit));
    assert!(write(
        handle,
        key,
        None,
        &next,
        Some(60),
        "owner",
        &[],
        None,
        false
    )
    .unwrap());
    assert_eq!(read(handle, key).unwrap(), Some(next));
    kv_del(handle, key).unwrap();
}

#[cfg(test)]
pub(crate) fn check_redis_acl_abort(handle: &Value) {
    let key = "conditional-acl:data";
    let pending = "conditional-acl:pending";
    let unique = "conditional-acl:unique";
    let old = Snapshot::prepare(handle, &Value::String("old".into())).unwrap();
    let next = Snapshot::prepare(handle, &Value::String("new".into())).unwrap();
    assert!(write(handle, key, None, &old, None, "owner", &[], None, false).unwrap());
    kv_set(handle, unique, &Value::String("owner".into()), Some(60)).unwrap();
    let name = format!("ntnt-test-{}", uuid::Uuid::new_v4());
    let store = get_redis_kv(handle).unwrap();
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&name)
        .arg("reset")
        .arg("on")
        .arg(">fixture-only")
        .arg("~*")
        .arg("+@all")
        .arg("-set")
        .arg("-type")
        .arg("(+set ~conditional-acl:data)")
        .query::<()>(&mut store.lock().unwrap().conn)
        .unwrap();
    let mut url = reqwest::Url::parse(&super::store_url(handle).unwrap()).unwrap();
    url.set_username(&name).unwrap();
    url.set_password(Some("fixture-only")).unwrap();
    let restricted = open_kv(url.as_str()).unwrap();
    // Primary SET is allowed, pending SET denied: the commit's ACL preflight
    // must reject it before writing anything.
    assert!(write(
        &restricted,
        key,
        Some(&old),
        &next,
        None,
        "owner",
        &[unique.into()],
        Some(pending),
        false
    )
    .is_err());
    assert_eq!(read(handle, key).unwrap(), Some(old));
    assert!(matches!(kv_get(handle,unique).unwrap(),Value::String(s) if s=="owner"));
    assert!(matches!(kv_get(handle, pending).unwrap(), Value::Unit));
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&name)
        .arg("+set")
        .arg("-evalsha")
        .arg("-eval")
        .query::<()>(&mut store.lock().unwrap().conn)
        .unwrap();
    assert!(write(
        &restricted,
        key,
        read(handle, key).unwrap().as_ref(),
        &next,
        None,
        "owner",
        &[unique.into()],
        Some(pending),
        false
    )
    .is_err());
    assert!(matches!(kv_get(handle,key).unwrap(),Value::String(s) if s=="old"));
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&name)
        .arg("+evalsha")
        .arg("+eval")
        .arg("+type")
        .query::<()>(&mut store.lock().unwrap().conn)
        .unwrap();
    assert!(write(
        &restricted,
        key,
        read(handle, key).unwrap().as_ref(),
        &next,
        None,
        "owner",
        &[unique.into()],
        Some(pending),
        false
    )
    .unwrap());
    assert!(matches!(kv_get(handle,pending).unwrap(),Value::String(s) if s=="owner"));
    redis::cmd("ACL")
        .arg("DELUSER")
        .arg(&name)
        .query::<i64>(&mut store.lock().unwrap().conn)
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stdlib::redis_test_server::{self as stand_in, Event, Plan};

    #[test]
    fn queue_connection_cli_reselection_checks_the_retained_reader() {
        use crate::stdlib::jobs;
        let server = stand_in::start(vec![Plan::Queue, Plan::StallSetup], None);
        let url = format!("valkey://127.0.0.1:{}/7", server.port);
        let Value::NativeFunction { func, .. } = jobs::init()["configure_queue"] else {
            unreachable!()
        };
        let select = || {
            func(&[Value::Map(HashMap::from([
                ("store".into(), Value::String(url.clone())),
                ("connect_timeout_ms".into(), Value::Int(u32::MAX.into())),
            ]))])
        };
        jobs::with_reconciliation_config(|| {
            select().unwrap();
            let reader = jobs::JOB_RUNTIME.get_or_init_kv().unwrap();
            get_redis_kv(&reader)
                .unwrap()
                .lock()
                .unwrap()
                .conn
                .reconnect();
            jobs::invalidate_queue_selection();
            assert!(select().is_err(), "still reconnecting");
            assert!(jobs::JOB_RUNTIME.get_or_init_kv().is_err());
        });
    }

    fn ping(handle: &Value) -> std::result::Result<String, StorageFailure> {
        redis_call_raw(handle, |conn| redis::cmd("PING").query::<String>(conn))
    }

    fn served(server: &stand_in::StandIn, expected: usize) -> Vec<String> {
        let event = server.next();
        let Event::Served {
            connection,
            commands,
        } = event
        else {
            panic!("expected connection {expected} to close, got {event:?}")
        };
        assert_eq!(connection, expected);
        commands
    }

    #[test]
    fn only_an_initial_lock_miss_allows_a_contention_fallback() {
        let server = stand_in::start(vec![Plan::Serve], None);
        let owner = open_owned_kv(
            &format!("redis://127.0.0.1:{}/0", server.port),
            stand_in::HANG_GUARD,
        )
        .unwrap();
        let handle = owner.value();
        let store = get_redis_kv(handle).unwrap();
        let held = store.lock().unwrap();
        let result = timing::controlled(
            |_, _| {},
            || {
                redis_call_or_busy(
                    handle,
                    Guard::Coordination,
                    |_| panic!("entered a locked socket"),
                    |_| Ok(true),
                )
            },
        );
        assert!(result.unwrap());
        drop(held);
        // Model a definite conflict, then lose the lock before replanning.
        // The first command ran: this is no longer a pre-send contention miss.
        let contender = Arc::clone(&store);
        let (tx, rx) = std::sync::mpsc::channel();
        let (ack, ready) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            rx.recv_timeout(stand_in::HANG_GUARD).unwrap();
            let _held = contender.lock().unwrap();
            ack.send(()).unwrap();
            wait.recv_timeout(stand_in::HANG_GUARD).unwrap();
        });
        let first = std::cell::Cell::new(Some(tx));
        let blocked = timing::controlled(
            move |_, _| {
                if let Some(tx) = first.take() {
                    tx.send(()).unwrap();
                    ready.recv_timeout(stand_in::HANG_GUARD).unwrap();
                }
            },
            || {
                redis_call_or_busy::<()>(
                    handle,
                    Guard::Coordination,
                    |_| {
                        Err(redis::RedisError::from((
                            redis::ErrorKind::ResponseError,
                            "job state transaction conflicted; retry",
                        )))
                    },
                    |_| panic!("replayed an attempted operation"),
                )
            },
        );
        release.send(()).unwrap();
        thread.join().unwrap();
        assert_eq!(contention_label(&blocked.unwrap_err()), Some("local_busy"));
    }

    // Model a timeout without relying on a real deadline. The original peer
    // stays responsive, so any accidental reuse would actually succeed.
    fn interrupt_live_store(
        handle: &Value,
        server: &stand_in::StandIn,
    ) -> std::sync::mpsc::Sender<()> {
        assert_eq!(
            redis_call_raw::<()>(handle, |_| {
                Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
            }),
            Err(StorageFailure::Connection)
        );
        // Setup cannot finish until the gate opens. A still-live old stream
        // would return nil here, even if the connector has not run yet.
        assert!(kv_get(handle, "key").is_err(), "read used abandoned stream");
        // The two peers can report in either order. The old connection must
        // close even before the replacement is allowed to finish setup.
        let mut resume = None;
        let mut closed = false;
        for _ in 0..2 {
            match server.next() {
                Event::Paused {
                    connection: 1,
                    resume: gate,
                } => resume = Some(gate),
                Event::Served {
                    connection: 0,
                    commands,
                } => {
                    assert!(!commands
                        .iter()
                        .any(|name| matches!(name.as_str(), "GET" | "SET" | "PING")));
                    closed = true;
                }
                e => panic!("unexpected event: {e:?}"),
            }
        }
        assert!(closed);
        resume.unwrap()
    }

    #[test]
    fn queue_timeout_keeps_specific_evidence_and_excludes_pre_dispatch_failure() {
        use crate::stdlib::jobs::outcome::{control_unconfirmed, perform};
        use std::io::ErrorKind::{TimedOut, WouldBlock};

        for (kind, commit, expected) in [
            (TimedOut, false, "job_store_timeout"),
            (WouldBlock, false, "job_store_timeout"),
            (TimedOut, true, "job_control_unconfirmed"),
        ] {
            let server = stand_in::start(vec![Plan::Serve, Plan::StallSetup], None);
            let store = open_job_reader(&format!("redis://127.0.0.1:{}/7", server.port)).unwrap();
            let h = store.value();
            let (result, decision) = perform(|| {
                redis_call_raw::<()>(h, |_| {
                    if commit {
                        // An operator commit reports its own uncertain outcome.
                        control_unconfirmed();
                    }
                    Err(std::io::Error::from(kind).into())
                })
            });
            assert_eq!(result, Err(StorageFailure::Connection));
            assert_eq!(decision.reason, Some(expected));
            let (unavailable, next) =
                perform(|| redis_call_raw::<()>(h, |_| panic!("unexpected dispatch")));
            assert_eq!(unavailable, Err(StorageFailure::Connection));
            assert_eq!(next.reason, None);
        }
    }

    #[test]
    fn queue_command_renewal_can_borrow_during_reconnect_only_before_dispatch() {
        for limited in [true, false] {
            let server = stand_in::start(vec![Plan::Serve, Plan::PauseSetup], None);
            let owner = open_queue_reader(
                &format!("redis://127.0.0.1:{}/7", server.port),
                KvTimeouts {
                    connect: Some(stand_in::HANG_GUARD),
                    operation: limited.then_some(stand_in::HANG_GUARD),
                    ..Default::default()
                },
            )
            .unwrap();
            let h = owner.value();
            // A failure inside an exchange must never reroute that exchange.
            let attempted = redis_call_or_busy::<()>(
                h,
                Guard::Coordination,
                |_| Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into()),
                |_| panic!("replayed an attempted renewal"),
            );
            assert!(attempted.unwrap_err().to_string().contains("(connection)"));
            let mut resume = None;
            for _ in 0..2 {
                match server.next() {
                    Event::Served { connection: 0, .. } => (),
                    Event::Paused {
                        connection: 1,
                        resume: gate,
                    } => resume = Some(gate),
                    event => panic!("unexpected event: {event:?}"),
                }
            }
            // Only a fresh renewal with no usable shared socket can borrow.
            let renewed = job_leases::renew_or_busy(h, "job", "token", 10_000, |_| Ok(true));
            assert!(kv_get(h, "key").is_err());
            resume.unwrap().send(()).unwrap();
            wait_for_reconnect(h);
            assert_eq!(ping(h), Ok("PONG".into()));
            assert_eq!(renewed.is_ok_and(|owned| owned), limited);
        }
    }

    #[test]
    fn ordinary_job_calls_cannot_use_a_socket_during_reconnect() {
        let server = stand_in::start(vec![Plan::Serve, Plan::PauseSetup], None);
        let worker = open_job_reader(&format!("redis://127.0.0.1:{}/7", server.port)).unwrap();
        let h = worker.value();
        timing::gated_io(|| {
            let resume = interrupt_live_store(h, &server);
            assert!(kv_get(h, "key").is_err());
            assert!(kv_set(h, "key", &Value::Int(1), None).is_err());
            assert_eq!(ping(h), Err(StorageFailure::Connection));
            resume.send(()).unwrap();
            wait_for_reconnect(h);
            assert!(matches!(kv_get(h, "key").unwrap(), Value::Unit));
            assert_eq!(ping(h), Ok("PONG".into()));
        });
    }

    #[test]
    fn failed_reconnect_cannot_restore_the_abandoned_job_socket() {
        let server = stand_in::start(vec![Plan::Serve, Plan::PauseSetup, Plan::Serve], None);
        let worker = open_job_reader(&format!("redis://127.0.0.1:{}/7", server.port)).unwrap();
        let h = worker.value();
        timing::gated_io(|| {
            // Dropping the setup gate withholds the required SELECT reply.
            drop(interrupt_live_store(h, &server));
            wait_for_reconnect(h);
            // An ordinary call can start the next attempt, but cannot use it.
            assert!(kv_set(h, "offline", &Value::Int(1), None).is_err());
            wait_for_reconnect(h);
            assert_eq!(ping(h), Ok("PONG".into()));
        });
    }

    // The client's configured database does not prove what the peer saw.
    fn assert_selected_database(commands: &[String]) {
        let selections: Vec<_> = commands
            .iter()
            .map(String::as_str)
            .filter(|name| name.starts_with("SELECT"))
            .collect();
        assert_eq!(selections, ["SELECT 7"]);
    }

    #[test]
    fn ordinary_job_write_loss_retires_without_repeating_it() {
        for (key, plan) in [
            ("key", Plan::LoseSetReply),
            ("jobs:pending:03:1:id", Plan::LoseSetReply),
            ("jobs:pending:03:1:id", Plan::RejectSetLoseExec),
        ] {
            let server = stand_in::start(vec![plan, Plan::Serve], None);
            let worker = open_owned_kv(
                &format!("valkey://127.0.0.1:{}/7", server.port),
                stand_in::HANG_GUARD,
            )
            .unwrap();
            let handle = worker.value();
            timing::gated_io(|| {
                let failure = kv_set(handle, key, &Value::Int(1), None).unwrap_err();
                let original = served(&server, 0);
                if matches!(plan, Plan::RejectSetLoseExec) {
                    assert!(original.iter().any(|s| s == "EXEC"));
                    assert!(failure.to_string().contains("queue rejected"), "{failure}");
                }
                assert_eq!(original.iter().filter(|s| *s == "SET").count(), 1);
                assert_eq!(
                    original.iter().any(|s| s == "MULTI"),
                    job_leases::is_pending_key(key)
                );
                wait_for_reconnect(handle);
                assert_eq!(ping(handle), Ok("PONG".into()));
            });
            drop(worker);
            let commands = served(&server, 1);
            assert_selected_database(&commands);
            assert!(!commands
                .iter()
                .any(|s| matches!(s.as_str(), "SET" | "MULTI" | "ZADD" | "EXEC")));
        }
    }

    #[test]
    fn malformed_job_reply_is_not_a_reusable_server_error() {
        for (plan, failure) in [
            (Plan::RejectGet, StorageFailure::WrongType),
            (Plan::MalformedGet, StorageFailure::Connection),
        ] {
            let server = stand_in::start(vec![plan, Plan::Serve], None);
            let worker = open_job_reader(&format!("redis://127.0.0.1:{}/7", server.port)).unwrap();
            let h = worker.value();
            timing::gated_io(|| {
                assert_eq!(
                    redis_call_raw(h, |conn| conn.get::<_, Option<String>>("key")),
                    Err(failure)
                );
                wait_for_reconnect(h);
                assert_eq!(ping(h), Ok("PONG".into()));
            });
            // Keep the replacement open until we see the old peer close.
            if matches!(plan, Plan::RejectGet) {
                drop(worker);
            }
            let first = served(&server, 0);
            assert_eq!(first.iter().filter(|s| *s == "GET").count(), 1);
            assert_eq!(
                first.iter().any(|s| s == "PING"),
                matches!(plan, Plan::RejectGet)
            );
        }
    }

    /// An app may print a handle, log it or put it in JSON.
    #[test]
    fn a_handle_does_not_show_the_address_or_password() {
        fn check(handle: &Value, url: &str) {
            let json = crate::stdlib::json::intent_value_to_json(handle).to_string();
            for text in [handle.to_string(), format!("{handle:?}"), json] {
                assert!(!text.contains("canary"), "the handle shows its address");
            }
            // Jobs still find it, to open connections of their own.
            assert!(store_url(handle).unwrap() == url);
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canary.db");
        let file = file.to_str().unwrap();
        let store = open_scoped_kv(file, None).unwrap();
        check(store.value(), file);

        let start = |plan| {
            let server = stand_in::start(vec![plan], None);
            let url = format!("valkey://app:canary@127.0.0.1:{}/7", server.port);
            (server, url)
        };
        let (_server, url) = start(Plan::Serve);
        let store = open_scoped_kv(&url, None).unwrap();
        check(store.value(), &url);
        let (_server, url) = start(Plan::Serve);
        check(
            open_owned_kv(&url, stand_in::HANG_GUARD).unwrap().value(),
            &url,
        );
        let (_server, url) = start(Plan::Queue);
        let queue = open_queue_reader(&url, KvTimeouts::default()).unwrap();
        check(queue.value(), &url);
    }

    #[test]
    fn reconnect_uses_the_registered_database_without_replaying_the_write() {
        use redis::ConnectionLike;
        // An app can add fields to its copy of a handle. They choose nothing.
        for add_url in [false, true] {
            let server = stand_in::start(vec![Plan::LoseSetReply, Plan::Serve], None);
            let worker = open_owned_kv(
                &format!("valkey://127.0.0.1:{}/7", server.port),
                stand_in::HANG_GUARD,
            )
            .unwrap();
            let mut alias = worker.value().clone();
            let Value::Map(fields) = &mut alias else {
                unreachable!()
            };
            assert!(!fields.contains_key("_url"));
            if add_url {
                fields.insert(
                    "_url".into(),
                    Value::String(format!("valkey://127.0.0.1:{}/0", server.port)),
                );
            }
            timing::gated_io(|| {
                let result = redis_call(&alias, |conn| conn.set::<_, _, ()>("key", "once"));
                assert!(result.unwrap_err().to_string().contains("(connection)"));
                let commands = served(&server, 0);
                assert_eq!(commands.iter().filter(|name| *name == "SET").count(), 1);
                wait_for_reconnect(worker.value());
                assert_eq!(ping(worker.value()), Ok("PONG".into()));
                let store = get_redis_kv(worker.value()).unwrap();
                assert_eq!(store.lock().unwrap().conn.get_db(), 7);
            });
            drop(worker);
            let commands = served(&server, 1);
            assert_selected_database(&commands);
            assert!(!commands.iter().any(|name| name == "SET"));
        }
    }

    #[test]
    fn queue_connection_retirement_interrupts_configured_reconnect_without_resending() {
        let server = stand_in::start(vec![Plan::LoseSetReply, Plan::StallSetup], None);
        let url = format!("valkey://127.0.0.1:{}/7", server.port);
        let owner = open_queue_reader(
            &url,
            KvTimeouts {
                connect: Some(Duration::from_millis(u32::MAX.into())),
                ..Default::default()
            },
        )
        .unwrap();
        let handle = owner.value().clone();
        let err = kv_set(&handle, "key", &Value::Int(1), None).unwrap_err();
        assert!(!err.to_string().contains(&url));
        let mut seen = false;
        let mut stalled = false;
        for _ in 0..2 {
            match server.next() {
                Event::Served {
                    connection: 0,
                    commands,
                } => {
                    assert_eq!(commands.iter().filter(|name| *name == "SET").count(), 1);
                    seen = true;
                }
                Event::Stalled { connection: 1, .. } => stalled = true,
                event => panic!("unexpected event: {event:?}"),
            }
        }
        assert!(seen && stalled);
        assert_eq!(ping(&handle), Err(StorageFailure::Connection));
        drop(owner);
        assert!(matches!(
            server.next(),
            Event::ClosedByClient { connection: 1 }
        ));
        assert!(get_redis_kv(&handle).is_err());
    }

    #[test]
    fn a_pending_reconnect_does_not_keep_a_closed_store_alive() {
        let server = stand_in::start(vec![Plan::Serve, Plan::PauseSetup, Plan::Serve], None);
        let url = format!("redis://127.0.0.1:{}/0", server.port);
        let owner = open_job_reader(&url).unwrap();
        let handle = owner.value().clone();
        let original = Arc::downgrade(&get_redis_kv(&handle).unwrap());
        timing::gated_io(|| {
            redis_call_raw(&handle, |conn| redis::cmd("QUIT").query::<()>(conn)).unwrap();
            // Observe the close before triggering recovery. Otherwise the two
            // server threads can report close and paused setup in either order.
            assert!(served(&server, 0).iter().any(|name| name == "QUIT"));
            assert_eq!(ping(&handle), Err(StorageFailure::Connection));
            let Event::Paused {
                connection: 1,
                resume,
            } = server.next()
            else {
                panic!()
            };
            for _ in 0..10 {
                assert!(read(&handle, "key").is_err());
                assert_eq!(
                    redis_call_raw::<()>(&handle, |_| panic!("used a reconnecting store")),
                    Err(StorageFailure::Connection)
                );
            }
            assert!(original
                .upgrade()
                .unwrap()
                .try_lock()
                .unwrap()
                .conn
                .reconnecting());
            drop(owner);
            assert!(
                original.upgrade().is_none(),
                "the connector retained the closed store"
            );
            let replacement = open_job_reader(&url).unwrap();
            resume.send(()).unwrap();
            let commands = served(&server, 1);
            assert!(commands.iter().any(|name| name == "CLIENT"));
            assert!(get_redis_kv(&handle).is_err());
            assert_eq!(ping(replacement.value()), Ok("PONG".into()));
            drop(replacement);
            // Connection 2 must belong to the independent open, not another
            // connector racing the held one.
            assert!(served(&server, 2).iter().any(|name| name == "PING"));
        });
    }

    #[test]
    fn a_reconnect_to_a_stalled_server_gives_up_and_a_later_call_retries() {
        // Connection 0 is the store's own; every reconnect after it stalls in setup.
        let server = stand_in::start(vec![Plan::Serve, Plan::StallSetup], None);
        let handle = open_kv(&format!("redis://127.0.0.1:{}/0", server.port)).unwrap();
        let store = get_redis_kv(&handle).unwrap();
        redis::cmd("QUIT")
            .query::<String>(&mut store.lock().unwrap().conn)
            .unwrap();
        let event = server.next();
        assert!(
            matches!(event, Event::Served { connection: 0, .. }),
            "{event:?}"
        );

        // The broken connection starts one background reconnect, which stalls.
        assert_eq!(ping(&handle), Err(StorageFailure::Connection));
        let event = server.next();
        assert!(
            matches!(
                event,
                Event::Stalled {
                    connection: 1,
                    first: b'*',
                    ..
                }
            ),
            "{event:?}"
        );
        // Its deadline ends the attempt: the socket is closed and the store no
        // longer reports a reconnect in progress.
        let event = server.next();
        assert!(
            matches!(event, Event::ClosedByClient { connection: 1 }),
            "{event:?}"
        );
        wait_for_reconnect(&handle);
        // So the next call is free to try again.
        assert_eq!(ping(&handle), Err(StorageFailure::Connection));
        let event = server.next();
        assert!(
            matches!(event, Event::Stalled { connection: 2, .. }),
            "{event:?}"
        );
    }
}
