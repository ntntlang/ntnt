use super::*;
use std::time::{Duration, Instant};

#[test]
fn requeue_detaches_attempt_before_worker_backoff() {
    let parent = Arc::new(CancelToken::new());
    CURRENT_CANCEL_TOKEN.with(|c| *c.borrow_mut() = Some(parent.clone()));
    let h = kv::open_kv(":memory:").unwrap();
    let sent = Instant::now();
    let c = seed(&h);
    let (_keeper, mut scope) = attach(&h, &c, sent);
    let mut expected = Some(c.snapshot);
    reenqueue_job(&h, &mut expected, &c.data, &c.id, &mut scope);
    assert!(scope.cancel.is_cancelled());
    CURRENT_CANCEL_TOKEN
        .with(|cell| assert!(Arc::ptr_eq(cell.borrow().as_ref().unwrap(), &parent)));
    assert!(!sleep_cancellable(Duration::ZERO));
    assert!(!parent.is_cancelled());
    drop(scope);
    parent.cancel();
    assert!(is_current_task_cancelled());
    CURRENT_CANCEL_TOKEN.with(|c| *c.borrow_mut() = None);
}

#[test]
fn deferring_a_legacy_failed_ready_job_keeps_it_runnable() {
    let h = kv::open_kv(":memory:").unwrap();
    let sent = Instant::now();
    let c = seed_status(&h, "failed");
    let (_keeper, mut scope) = attach(&h, &c, sent);
    let mut expected = Some(c.snapshot);
    reenqueue_job(&h, &mut expected, &c.data, &c.id, &mut scope);
    let Value::Map(data) = kv::kv_get(&h, "jobs:data:lease-fixture").unwrap() else {
        panic!()
    };
    assert!(matches!(data.get("status"),Some(Value::String(s)) if s=="pending"));
    let Some(Value::String(pk)) = data.get("pending_key") else {
        panic!()
    };
    assert!(matches!(kv::kv_get(&h,pk).unwrap(),Value::String(s) if s==c.id));
    assert_eq!(kv::kv_ttl(&h, "jobs:data:lease-fixture").unwrap(), None);
}
#[test]
fn inspection_refreshes_a_previous_attempt_snapshot() {
    let h = kv::open_kv(":memory:").unwrap();
    let c = seed(&h);
    let mut previous = c.data;
    previous.insert("claim_token".into(), Value::String("old-attempt".into()));
    retrying("inspection", || leases::inspect(&h, &mut previous));
    assert!(matches!(previous.get("claim_token"),Some(Value::String(s)) if s==&c.token));
    assert!(matches!(previous.get("status"),Some(Value::String(s)) if s=="claimed"));
}
fn seed(h: &Value) -> kv::job_leases::Claim {
    seed_status(h, "pending")
}
fn seed_status(h: &Value, status: &str) -> kv::job_leases::Claim {
    kv::set_sqlite_test_time(h, 100);
    let id = "lease-fixture";
    let pk = "jobs:pending:050:00000000000000000000:lease-fixture";
    let data = HashMap::from([
        ("id".into(), Value::String(id.into())),
        ("status".into(), Value::String(status.into())),
        ("pending_key".into(), Value::String(pk.into())),
    ]);
    kv::kv_set(h, &format!("jobs:data:{id}"), &Value::Map(data), None).unwrap();
    kv::kv_set(h, pk, &Value::String(id.into()), None).unwrap();
    let claim = retrying("seed claim", || {
        kv::job_leases::claim(
            h,
            "jobs:pending:",
            "jobs:pending:zzz",
            "keeper",
            POLICY.duration_ms,
        )
    })
    .expect("seeded job was not claimable");
    assert_eq!(
        claim.observed_now_ms, 100_000,
        "claim ignored the fixture clock"
    );
    assert_eq!(claim.deadline_ms, 112_000);
    claim
}

const HANG_GUARD: Duration = Duration::from_secs(60);

// The background TTL sweeper and parallel tests can hold a local mutex. Never
// mistake that for contention on the SQLite writer exercised by these tests.
pub(super) fn retry_local_busy<T>(what: &str, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        match op() {
            Err(error) if kv::conditional::contention_label(&error) == Some("local_busy") => {
                assert!(
                    Instant::now() < deadline,
                    "{what} remained unavailable: {error}"
                );
                std::thread::yield_now();
            }
            other => return other,
        }
    }
}

fn retrying<T>(what: &str, op: impl FnMut() -> Result<T>) -> T {
    retry_local_busy(what, op)
        .unwrap_or_else(|error| panic!("{what} remained unavailable: {error}"))
}

fn recover_fixture(h: &Value) -> kv::job_leases::RecoveryCounts {
    retrying("recovery", || kv::job_leases::recover(h, 64))
}

#[test]
#[should_panic(expected = "recovery remained unavailable")]
fn recovery_fixture_does_not_hide_permanent_storage_failure() {
    recover_fixture(&Value::Unit);
}

#[test]
fn recovery_fixture_handles_transient_sqlite_writer_contention() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recovery-contention.db");
    let h = kv::open_kv(path.to_str().unwrap()).unwrap();
    let c = seed(&h);
    let locked = rusqlite::Connection::open(&path).unwrap();
    locked.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error =
        retry_local_busy("locked recovery", || kv::job_leases::recover(&h, 64)).unwrap_err();
    assert_eq!(kv::conditional::contention_label(&error), Some("busy"));
    locked.execute_batch("ROLLBACK").unwrap();
    let counts = recover_fixture(&h);
    assert_eq!((counts.requeued, counts.unknown), (0, 0));
    assert_eq!(
        kv::conditional::read(&h, PRIMARY).unwrap().unwrap(),
        c.snapshot
    );
}

#[test]
fn live_invocation_retries_sqlite_entry_contention_without_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("entry.db");
    let h = kv::open_kv(path.to_str().unwrap()).unwrap();
    let c = seed(&h);
    let mut active = c.data;
    active.insert("status".into(), Value::String("active".into()));
    active.insert("execution_phase".into(), Value::String("executing".into()));
    let start = history::Prepared::new(&h, PRIMARY, Some(c.snapshot), active).unwrap();
    assert!(retrying("activate", || start.apply_owned(&h)));
    let locked = rusqlite::Connection::open(path).unwrap();
    locked.execute_batch("BEGIN IMMEDIATE").unwrap();
    let authorize =
        || kv::job_leases::authorize_invocation(&h, &c.id, "keeper", &c.token, &start.next);
    let saw_busy = std::cell::Cell::new(false);
    let authorized = retry_worker_contention(
        || {
            if !saw_busy.get() {
                locked.execute_batch("ROLLBACK").unwrap();
                saw_busy.set(true);
            }
            false
        },
        || {
            let result = retry_local_busy("entry", authorize);
            if !saw_busy.get() {
                assert!(
                    matches!(&result, Err(e) if kv::conditional::contention_label(e) == Some("busy"))
                );
            }
            result
        },
    );
    assert!(saw_busy.get());
    assert!(authorized.unwrap());
}

const PRIMARY: &str = "jobs:data:lease-fixture";
const POLICY: leases::Policy = leases::Policy {
    duration_ms: 12_000,
};
const INTERVAL: Duration = Duration::from_secs(4);
const RETRY: Duration = Duration::from_millis(25);

fn attach(h: &Value, c: &kv::job_leases::Claim, sent: Instant) -> (leases::Keeper, leases::Scope) {
    let keeper = leases::Keeper::controlled(extract_kv_handle_info(h).unwrap(), sent);
    let scope = keeper.attach(c, sent, POLICY);
    waiting(&keeper, sent, sent + INTERVAL);
    (keeper, scope)
}

fn waiting(keeper: &leases::Keeper, at: Instant, expected: Instant) {
    match keeper.tick(at) {
        leases::Tick::Waiting(next) => assert_eq!(next, expected),
        event => panic!("expected keeper to wait, got {event:?}"),
    }
}

fn attempt(keeper: &leases::Keeper, at: Instant, delay: Duration) -> Result<bool> {
    match keeper.tick(at) {
        leases::Tick::Attempt { next, result } => {
            assert_eq!(next, at + delay, "incorrect keeper retry schedule");
            result
        }
        event => panic!("expected renewal attempt, got {event:?}"),
    }
}

// Called with a real producer holding the shared connection. The fixture's
// server authorization outlives the watchdog. The longer policy lets the test
// distinguish an actual extension from a successful no-op.
pub(crate) fn renew_during_production(h: &Value, claim: &kv::job_leases::Claim) {
    let sent = Instant::now();
    let keeper = leases::Keeper::shared_redis(extract_kv_handle_info(h).unwrap()).unwrap();
    keeper.freeze(sent);
    let scope = keeper.attach(claim, sent, leases::Policy::default());
    let interval = Duration::from_secs(30);
    waiting(&keeper, sent, sent + interval);
    // Before body entry no extra connection is eligible, even on an
    // executing lease. During the body the same lock miss can start setup.
    let mut at = sent + interval;
    let blocked = attempt(&keeper, at, RETRY).unwrap_err();
    assert_eq!(
        kv::conditional::contention_label(&blocked),
        Some("local_busy")
    );
    at += RETRY;
    scope
        .invoke(|| {
            let dispatched = at;
            let first = attempt(&keeper, at, RETRY).unwrap_err();
            assert_eq!(
                kv::conditional::contention_label(&first),
                Some("local_busy")
            );
            at += RETRY;
            let result = retry_local_busy("private renewal", || {
                let leases::Tick::Attempt { next, result } = keeper.tick(at) else {
                    panic!("expected renewal")
                };
                assert_eq!(
                    next,
                    if result.is_ok() {
                        dispatched + interval
                    } else {
                        at + RETRY
                    }
                );
                at = next;
                result
            });
            assert!(result.unwrap());
        })
        .expect("live renewal window");
    scope.cancel.set_test_now(
        sent + Duration::from_millis((claim.deadline_ms - claim.observed_now_ms) as u64),
    );
    assert!(!scope.cancel.is_cancelled());
}

fn blocked(keeper: &leases::Keeper, at: Instant) {
    let error = attempt(keeper, at, RETRY).unwrap_err();
    assert_eq!(kv::conditional::contention_label(&error), Some("busy"));
}

#[test]
fn keeper_renews_claim_without_changing_primary_snapshot() {
    let h = kv::open_kv(":memory:").unwrap();
    let c = seed(&h);
    let sent = Instant::now();
    let (keeper, scope) = attach(&h, &c, sent);
    kv::set_sqlite_test_time(&h, 104);
    assert!(attempt(&keeper, sent + INTERVAL, INTERVAL).unwrap());
    let lease = retrying("renewal", || kv::job_leases::get(&h, &c.id)).unwrap();
    assert_eq!(lease.deadline_ms, 116_000);
    assert_eq!(
        kv::conditional::read(&h, PRIMARY).unwrap().unwrap(),
        c.snapshot
    );
    assert!(!scope.cancel.is_cancelled());
    drop(scope);
    assert!(!is_current_task_cancelled());
    kv::set_sqlite_test_time(&h, 112);
    let counts = recover_fixture(&h);
    assert_eq!((counts.requeued, counts.unknown), (0, 0));
    kv::set_sqlite_test_time(&h, 116);
    let counts = recover_fixture(&h);
    assert_eq!((counts.requeued, counts.unknown), (1, 0));
}

fn keeper_after_contention(lost: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keeper-contention.db");
    let h = kv::open_kv(path.to_str().unwrap()).unwrap();
    let c = seed(&h);
    let sent = Instant::now();
    let (keeper, scope) = attach(&h, &c, sent);
    let locked = rusqlite::Connection::open(path).unwrap();
    locked.execute_batch("BEGIN IMMEDIATE").unwrap();
    let due = sent + INTERVAL;
    blocked(&keeper, due);
    assert!(!scope.cancel.is_cancelled());
    if lost {
        assert_eq!(
            locked
                .execute(
                    "DELETE FROM _kv WHERE key = ?",
                    [format!("jobs:lease:{}", c.id)]
                )
                .unwrap(),
            1
        );
    }
    locked.execute_batch("COMMIT").unwrap();
    kv::set_sqlite_test_time(&h, 104);
    waiting(&keeper, due + Duration::from_millis(24), due + RETRY);
    assert_eq!(attempt(&keeper, due + RETRY, INTERVAL).unwrap(), !lost);
    assert_eq!(scope.cancel.is_cancelled(), lost);
    let lease = retrying("lease after contention", || kv::job_leases::get(&h, &c.id));
    if lost {
        assert!(lease.is_none(), "retry resurrected a lost lease");
    } else {
        let lease = lease.expect("renewed lease disappeared");
        assert_eq!(lease.token, c.token);
        assert_eq!(lease.deadline_ms, 116_000);
        // Prove both deadlines moved beyond the original expiry.
        scope.cancel.set_test_now(sent + Duration::from_secs(12));
        assert!(!scope.cancel.is_cancelled());
        scope
            .cancel
            .set_test_now(due + RETRY + Duration::from_secs(12));
        assert!(scope.cancel.is_cancelled());
        kv::set_sqlite_test_time(&h, 112);
        let counts = recover_fixture(&h);
        assert_eq!((counts.requeued, counts.unknown), (0, 0));
    }
    assert_eq!(
        kv::conditional::read(&h, PRIMARY).unwrap().unwrap(),
        c.snapshot
    );
    drop(scope);
    assert!(!is_current_task_cancelled());
}

#[test]
fn keeper_retries_contention_before_next_normal_interval() {
    keeper_after_contention(false);
}

#[test]
fn keeper_contention_retry_cancels_a_lost_lease() {
    keeper_after_contention(true);
}

#[test]
fn expired_child_stops_even_when_backend_cannot_renew() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("expiry.db");
    let h = kv::open_kv(path.to_str().unwrap()).unwrap();
    let c = seed(&h);
    let mut active = c.data.clone();
    active.insert("status".into(), Value::String("active".into()));
    let prepared = history::Prepared::new(&h, PRIMARY, Some(c.snapshot.clone()), active).unwrap();
    assert!(retrying("activate", || prepared.apply_owned(&h)));
    let sent = Instant::now();
    let (keeper, scope) = attach(&h, &c, sent);
    let locked = rusqlite::Connection::open(path).unwrap();
    locked.execute_batch("BEGIN IMMEDIATE").unwrap();
    blocked(&keeper, sent + INTERVAL);
    let expiry = sent + Duration::from_secs(12);
    blocked(&keeper, expiry - RETRY);
    assert!(!scope.cancel.is_cancelled());
    // The child's own send-time deadline must fire independently of the keeper
    // or SQLite accepting another write. Storage time is still before expiry.
    scope.cancel.set_test_now(expiry);
    assert!(is_current_task_cancelled());
    assert!(scope.cancel.wait_timeout(Duration::ZERO));
    assert!(matches!(keeper.tick(expiry), leases::Tick::Cancelled));
    drop(scope);
    assert!(!is_current_task_cancelled());
    locked.execute_batch("ROLLBACK").unwrap();
    let lease = retrying("expired lease", || kv::job_leases::get(&h, &c.id)).unwrap();
    assert_eq!(lease.deadline_ms, c.deadline_ms);
    kv::set_sqlite_test_time(&h, 111);
    let counts = recover_fixture(&h);
    assert_eq!((counts.requeued, counts.unknown), (0, 0));
    kv::set_sqlite_test_time(&h, 112);
    let counts = recover_fixture(&h);
    assert_eq!((counts.requeued, counts.unknown), (0, 1));
    let again = recover_fixture(&h);
    assert_eq!((again.requeued, again.unknown), (0, 0));
    let Value::Map(data) = kv::kv_get(&h, PRIMARY).unwrap() else {
        panic!()
    };
    assert!(matches!(data.get("status"), Some(Value::String(s)) if s == "outcome_unknown"));
}

#[test]
fn restoring_unstarted_work_requires_the_same_execution() {
    let h = kv::open_kv(":memory:").unwrap();
    let c = seed(&h);
    let ready = leases::ready_data(&c.data);
    let mut active = c.data;
    active.insert("status".into(), Value::String("active".into()));
    active.insert("execution_phase".into(), Value::String("executing".into()));
    let start = history::Prepared::new(&h, PRIMARY, Some(c.snapshot), active).unwrap();
    assert!(retrying("activate", || start.apply_owned(&h)));
    let restore = history::Prepared::new(&h, PRIMARY, Some(start.next), ready).unwrap();
    let key = format!("jobs:lease:{}", c.id);
    let Value::Map(original) = kv::kv_get(&h, &key).unwrap() else {
        panic!()
    };
    for (field, value) in [("owner", "other"), ("phase", "claimed")] {
        let mut changed = original.clone();
        changed.insert(field.into(), Value::String(value.into()));
        kv::kv_set(&h, &key, &Value::Map(changed), None).unwrap();
        assert!(
            !retrying("restore", || restore.apply_owned(&h)),
            "overwrote changed {field}"
        );
    }
    kv::kv_set(&h, &key, &Value::Map(original), None).unwrap();
    assert!(retrying("renew", || kv::job_leases::renew(
        &h, &c.id, &c.token, 24_000
    )));
    assert!(retrying("restore", || restore.apply_owned(&h)));
}

#[test]
fn worker_unknown_requires_the_same_live_execution() {
    let h = kv::open_kv(":memory:").unwrap();
    let c = seed(&h);
    let prepare = |prior: &kv::conditional::Snapshot, mut data: HashMap<String, Value>| {
        data.insert("status".into(), Value::String("outcome_unknown".into()));
        data.insert(
            "execution_phase".into(),
            Value::String("outcome_unknown".into()),
        );
        history::Prepared::new(&h, PRIMARY, Some(prior.clone()), data).unwrap()
    };
    let unstarted = prepare(&c.snapshot, c.data.clone());
    assert!(!retrying("unstarted", || unstarted.apply_owned(&h)));
    let mut active = c.data;
    active.insert("status".into(), Value::String("active".into()));
    active.insert("execution_phase".into(), Value::String("executing".into()));
    let start = history::Prepared::new(&h, PRIMARY, Some(c.snapshot), active.clone()).unwrap();
    assert!(retrying("activate", || start.apply_owned(&h)));
    for field in ["worker_id", "claim_token"] {
        let mut changed = active.clone();
        changed.insert(field.into(), Value::String("different".into()));
        let other = prepare(&start.next, changed);
        assert!(!retrying("other attempt", || other.apply_owned(&h)));
    }
    let late = prepare(&start.next, active);
    kv::set_sqlite_test_time(&h, 112);
    assert!(!retrying("expired", || late.apply_owned(&h)));
    assert_eq!(recover_fixture(&h).unknown, 1);
    assert!(!retrying("recovered", || late.apply_owned(&h)));
}

#[test]
fn legacy_active_is_visible_as_unknown_and_not_retryable() {
    // retry_job_by_id and job_status_counts read the global JOB_RUNTIME
    // handle; hold the shared lock so parallel runtime tests cannot replace
    // or reset it mid-test.
    let _guard = tests::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    JOB_RUNTIME.reset();
    let h = kv::open_kv(":memory:").unwrap();
    *JOB_RUNTIME.kv_handle_info.lock().unwrap() = Some(extract_kv_handle_info(&h).unwrap());
    let mut data = HashMap::from([
        ("id".into(), Value::String("legacy".into())),
        ("status".into(), Value::String("active".into())),
    ]);
    kv::kv_set(&h, "jobs:data:legacy", &Value::Map(data.clone()), None).unwrap();
    retrying("inspection", || leases::inspect(&h, &mut data));
    assert!(matches!(data.get("status"),Some(Value::String(s)) if s=="outcome_unknown"));
    assert!(matches!(
        retry_job_by_id("legacy").unwrap(),
        RetryResult::NotRetryable(_)
    ));
    assert_eq!(job_status_counts().unwrap().outcome_unknown, 1);
    assert_eq!(recover_fixture(&h).requeued, 0);
}
