use super::lease_tests::retry_local_busy;
use super::*;
use crate::system_fixture::HANG_GUARD;
use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Duration;

struct FaultGate {
    rejected: mpsc::Sender<(String, Option<Arc<CancelToken>>)>,
    release: mpsc::Receiver<()>,
    observed: bool,
    body_elapsed: Option<Duration>,
}

thread_local! {
    static GATE: RefCell<Option<FaultGate>> = const { RefCell::new(None) };
}

pub(super) fn body_elapsed(actual: Duration) -> Duration {
    GATE.with_borrow(|gate| gate.as_ref().and_then(|g| g.body_elapsed).unwrap_or(actual))
}

pub(super) fn controlled() -> bool {
    GATE.with_borrow(Option::is_some)
}

// Stop after handling this attempt, before even a now-due retry can be claimed.
pub(super) fn finished_attempt() -> bool {
    GATE.with_borrow(|gate| gate.as_ref().is_some_and(|g| g.observed))
}

// Called after SQLite has rolled back and released its connection lock.
pub(super) fn rejected(next: &kv::conditional::Snapshot) {
    GATE.with_borrow_mut(|slot| {
        let Some(gate) = slot else { return };
        assert!(!gate.observed, "unexpected second storage failure");
        let Value::Map(record) = next.value() else {
            panic!("missing rejected job")
        };
        let Some(Value::String(status)) = record.get("status") else {
            panic!("missing rejected status")
        };
        gate.observed = true;
        let token = CURRENT_CANCEL_TOKEN.with_borrow(Clone::clone);
        gate.rejected.send((status.clone(), token)).unwrap();
        gate.release
            .recv_timeout(HANG_GUARD)
            .expect("fault not released");
    });
}

fn fault_case(target: &str, competing_cancel: bool) {
    run_case(
        target,
        competing_cancel,
        None,
        matches!(target, "dead" | "retrying"),
    );
}

fn run_case(target: &str, competing_cancel: bool, body_elapsed: Option<Duration>, fails: bool) {
    run_fixture(target, competing_cancel, body_elapsed, fails, None);
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    Rethrow,
    Handler,
    Deferred,
    DeferredRethrow,
    Handled,
    Partial,
    PartialHandler,
    RejectFirst,
}

const BULK: &str = r#"unwrap(enqueue_batch("Child", [map { "n": 1 }, map { "n": 2 }]))"#;

fn run_fixture(
    target: &str,
    competing_cancel: bool,
    body_elapsed: Option<Duration>,
    fails: bool,
    loss: Option<Fault>,
) {
    let interrupted = target == "interrupted";
    let target = if interrupted { "active" } else { target };
    let _guard = tests::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    JOB_RUNTIME.reset();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fault.db");
    let source_file = dir.path().join("worker.tnt");
    // App handles use wall time. Their TTL sweeper must never see the queue's
    // frozen-clock reservations or history as already expired.
    let effects_path = dir.path().join("effects.db");
    let effects = kv::open_scoped_kv(effects_path.to_str().unwrap(), None).unwrap();
    let path_literal = serde_json::to_string(effects_path.to_str().unwrap()).unwrap();
    use crate::stdlib::redis_test_server::{start, Event, Plan};
    let bulk = matches!(
        loss,
        Some(Fault::Partial | Fault::PartialHandler | Fault::RejectFirst)
    );
    let server = loss
        .filter(|_| !bulk)
        .map(|_| start(vec![Plan::LoseSetReply], None));
    let helper = server
        .as_ref()
        .map(|server| {
            format!(
                r#"
import {{ set, close }} from "std/kv"
fn lose() {{
    let store = unwrap(open("redis://127.0.0.1:{}/0"))
    defer close(store)
    unwrap(set(store, "private-key", 1))
}}
"#,
                server.port
            )
        })
        .unwrap_or_default();
    let body = match loss {
        Some(Fault::Rethrow) => "let r = try { lose() }\n unwrap(Err(\"different message\"))",
        Some(Fault::Handler | Fault::PartialHandler) => "1 / 0",
        Some(Fault::Partial | Fault::RejectFirst) => BULK,
        Some(Fault::Deferred) => "defer lose()\n 1",
        Some(Fault::DeferredRethrow) => "let r = try { lose() }\n defer unwrap(r)\n 1",
        Some(Fault::Handled) => "let r = try { lose() }\n return r",
        None if fails => "1 / 0",
        None => "1",
    };
    let handler = match loss {
        Some(Fault::Handler) => "lose()",
        Some(Fault::PartialHandler) => BULK,
        _ => "",
    };
    let retries = if target == "retrying" || loss.is_some() || (body_elapsed.is_some() && !fails) {
        2
    } else {
        0
    };
    let timeout = if body_elapsed.is_some() {
        ", timeout: 1"
    } else {
        ""
    };
    let source = format!(
        r#"
import {{ open, incr }} from "std/kv"
{helper}
import {{ enqueue_batch }} from "std/jobs"
job Child on other {{ perform(n) {{ 1 }} }}
let db=unwrap(open({path_literal}))
job Fault on default (retry: {retries}, backoff: "constant", backoff_base: 60{timeout}) {{
 perform() {{ unwrap(incr(db,"runs"))
 {body} }}
 on_failure(error,attempt) {{ unwrap(incr(db,"failures"))
 {handler} }}
}}
"#
    );
    std::fs::write(&source_file, &source).unwrap();
    let ast = crate::parser::Parser::new(crate::lexer::Lexer::new(&source).collect())
        .parse()
        .unwrap();
    crate::interpreter::Interpreter::new().eval(&ast).unwrap();
    JOB_RUNTIME.set_source_file(source_file.to_str().unwrap().into());
    *JOB_RUNTIME.kv_url.lock().unwrap() = path.to_str().unwrap().into();
    let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
    kv::set_sqlite_test_time(&handle, 100);
    let EnqueueResult::Created(id) =
        enqueue_internal("Fault", Value::Map(HashMap::new()), &timestamp_key(), None).unwrap()
    else {
        panic!()
    };
    let key = format!("jobs:data:{id}");
    let Value::Map(mut record) = kv::kv_get(&handle, &key).unwrap() else {
        panic!()
    };
    let Some(Value::String(pending)) = record.get("pending_key").cloned() else {
        panic!()
    };
    let unique = "jobs:unique:fault";
    record.insert("dedup_key".into(), Value::String(unique.into()));
    kv::kv_set(
        &handle,
        unique,
        &Value::String("new-owner".into()),
        Some(3600),
    )
    .unwrap();
    // Only the expiry case should ever expire, even on a stalled worker.
    if target == "expired" {
        record.insert("expires".into(), Value::Int(10));
        record.insert(
            "created_at".into(),
            Value::String("00000000000000000000".into()),
        );
    }
    history::save(&handle, &key, record).unwrap();
    let observer = rusqlite::Connection::open(&path).unwrap();
    if bulk {
        let reject = if loss == Some(Fault::RejectFirst) {
            1
        } else {
            2
        };
        observer
            .execute_batch(&format!(
                "CREATE TRIGGER stop_child BEFORE INSERT ON _kv
            WHEN NEW.key GLOB 'jobs:data:*' AND json_extract(NEW.value,'$.type')='Child'
            AND json_extract(NEW.value,'$.payload.n')={reject}
            BEGIN SELECT RAISE(ABORT,'child rejected'); END"
            ))
            .unwrap();
    }
    // Real backend rejection: every matching state write fails until unblocked.
    // Catch the actual post-body decision, even if a regression sends it
    // down the ordinary failure path. Don't block the competing operator.
    let condition = if body_elapsed.is_some() || loss.is_some() {
        "json_extract(NEW.value,'$.status') IN ('completed','dead','retrying','outcome_unknown')
         AND json_extract(NEW.value,'$.recovery_reason') IS NOT 'operator_force_stop'"
            .to_owned()
    } else {
        format!("json_extract(NEW.value,'$.status')='{target}'")
    };
    observer.execute_batch(&format!("CREATE TRIGGER fault BEFORE INSERT ON _kv WHEN NEW.key='{key}' AND {condition} BEGIN SELECT RAISE(ABORT,'injected write failure'); END")).unwrap();
    let cancel = Arc::new(CancelToken::new());
    let stop = cancel.clone();
    let info = extract_kv_handle_info(&handle).unwrap();
    let (rejected, failure) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        GATE.set(Some(FaultGate {
            rejected,
            release,
            observed: false,
            body_elapsed,
        }));
        CURRENT_CANCEL_TOKEN.with(|c| *c.borrow_mut() = Some(stop));
        // Setup isn't the fault under test. Its only limit should be the
        // fixture watchdog, not the shorter production setup deadline.
        crate::stdlib::redis_tls::with_default_connect_timeout(HANG_GUARD, || {
            worker_loop(
                info,
                BandConfig {
                    name: "fault".into(),
                    min_priority: 0,
                    max_priority: 99,
                    concurrency: 1,
                    poll_interval_ms: 10,
                },
                None,
            )
        });
        done.send(()).unwrap();
    });
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (status, token) = failure.recv_timeout(HANG_GUARD).expect("no rejected write");
        assert_eq!(status, target);
        if target == "expired" {
            // The original worker token is restored only after detaching the
            // claim. A rejected expiry write must not keep renewing that lease.
            assert!(
                token.is_some_and(|active| Arc::ptr_eq(&active, &cancel)),
                "expiry persistence still has its renewal scope attached"
            );
        }
        assert!(matches!(
            kv::kv_get(&handle, &pending).unwrap(),
            Value::Unit
        ));
        let ran = !matches!(target, "active" | "expired");
        if ran {
            assert!(matches!(
                kv::kv_get(effects.value(), "runs").unwrap(),
                Value::Int(1)
            ));
        }
        let Value::Map(blocked) = kv::kv_get(&handle, &key).unwrap() else {
            panic!()
        };
        let expected = if ran { "active" } else { "claimed" };
        assert!(
            matches!(blocked.get("status"),Some(Value::String(s)) if s==expected),
            "write must still be blocked"
        );
        if competing_cancel {
            let cancelled = retry_local_busy("force-stop", || cancel_job_by_id(&id, true)).unwrap();
            assert!(
                matches!(cancelled, CancelResult::Cancelled { was_active } if was_active == ran)
            );
        }
        if interrupted {
            cancel.cancel();
        } else {
            observer.execute_batch("DROP TRIGGER fault").unwrap();
        }
    }));
    if outcome.is_err() {
        cancel.cancel();
    }
    let _ = resume.send(());
    finished
        .recv_timeout(HANG_GUARD)
        .expect("worker did not finish the attempt");
    worker.join().unwrap();
    if let Some(server) = server {
        let Event::Served { commands, .. } = server.next() else {
            panic!("no SET")
        };
        assert_eq!(commands.last().map(String::as_str), Some("SET"));
    }
    outcome.unwrap();
    let final_status = if interrupted {
        assert!(matches!(kv::kv_get(&handle,&pending).unwrap(),Value::String(s) if s==id));
        "pending"
    } else if competing_cancel && matches!(target, "completed" | "outcome_unknown") {
        "outcome_unknown"
    } else if competing_cancel {
        "cancelled"
    } else if target == "active" {
        "completed"
    } else {
        target
    };
    assert!(
        matches!(kv::kv_get(&handle,&key).unwrap(),Value::Map(m) if matches!(m.get("status"),Some(Value::String(s)) if s==final_status))
    );
    if target == "outcome_unknown" {
        let reason = if competing_cancel {
            "operator_force_stop"
        } else if loss == Some(Fault::Partial) {
            "child_admission_partial"
        } else if loss == Some(Fault::PartialHandler) {
            "on_failure_child_admission_partial"
        } else if loss == Some(Fault::Handler) {
            "on_failure_kv_reply_lost"
        } else if loss.is_some() && body_elapsed.is_none() {
            "kv_reply_lost"
        } else {
            "job_timeout"
        };
        let page = job_reconciliation(Some(&id), None, None).unwrap();
        let item = &page["items"][0];
        assert_eq!(item["reason"], reason);
        if bulk {
            let child: String = observer
                .query_row(
                    "SELECT json_extract(value,'$.id') FROM _kv
                WHERE key GLOB 'jobs:data:*' AND json_extract(value,'$.type')='Child'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                kv::kv_list(&handle, Some("jobs:pending:")).unwrap().len(),
                1
            );
            if competing_cancel {
                assert!(item["child_admissions"].is_null());
            } else {
                assert_eq!(
                    item["child_admissions"],
                    serde_json::json!([
                        {"kind":"partial", "failed_index":1, "created_ids":[child]}
                    ])
                );
            }
        }
        assert_eq!(item["recorded_failures"], 0);
        assert!(item["attempt_id"].is_string() && item["unknown_since_ms"].is_number());
        assert_eq!(item["can_replay"], false);
        assert_eq!(item["can_resolve"], true);
        assert!(matches!(
            retry_job_by_id(&id).unwrap(),
            RetryResult::NotRetryable(_)
        ));
        assert_eq!(kv::kv_ttl(&handle, &key).unwrap(), None);
        assert!(matches!(
            kv::kv_get(&handle, &pending).unwrap(),
            Value::Unit
        ));
        let lease =
            retry_local_busy("check revoked lease", || kv::job_leases::get(&handle, &id)).unwrap();
        assert!(lease.is_none());
    }
    if target == "retrying" && !competing_cancel {
        let Value::Map(m) = kv::kv_get(&handle, &key).unwrap() else {
            panic!()
        };
        let Some(Value::String(pk)) = m.get("pending_key") else {
            panic!()
        };
        assert!(
            matches!(kv::kv_get(&handle,pk).unwrap(),Value::String(s) if s==id),
            "retry state and its queue entry must commit together"
        );
    }

    assert!(
        matches!(kv::kv_get(&handle, unique).unwrap(), Value::String(id) if id == "new-owner"),
        "stale terminal cleanup must not release a new owner's reservation"
    );
    let expected_runs =
        if interrupted || target == "expired" || (target == "active" && competing_cancel) {
            0
        } else {
            1
        };
    let runs = match kv::kv_get(effects.value(), "runs").unwrap() {
        Value::Int(n) => n,
        Value::Unit => 0,
        _ => panic!(),
    };
    assert_eq!(
        runs, expected_runs,
        "storage retries must not replay perform"
    );
    let failures = match kv::kv_get(effects.value(), "failures").unwrap() {
        Value::Int(n) => n,
        Value::Unit => 0,
        _ => panic!(),
    };
    assert_eq!(
        failures,
        if matches!(target, "dead" | "retrying")
            || matches!(loss, Some(Fault::Handler | Fault::PartialHandler))
        {
            1
        } else {
            0
        },
        "storage retries must not replay on_failure"
    );
    JOB_RUNTIME.reset();
}

#[test]
fn child_prefix_survives_parent_persistence_failure_without_replay() {
    run_fixture("outcome_unknown", false, None, false, Some(Fault::Partial));
    run_fixture("outcome_unknown", true, None, false, Some(Fault::Partial));
}
#[test]
fn child_prefix_in_handler_prevents_parent_retry() {
    run_fixture(
        "outcome_unknown",
        false,
        None,
        false,
        Some(Fault::PartialHandler),
    );
}
#[test]
fn child_rejection_before_publication_preserves_parent_retry() {
    run_fixture("retrying", false, None, false, Some(Fault::RejectFirst));
}

#[test]
fn lost_reply_rethrow_skips_handler_and_retries_only_persistence() {
    run_fixture("outcome_unknown", false, None, false, Some(Fault::Rethrow));
}

#[test]
fn lost_reply_reraised_in_defer_is_still_unknown() {
    run_fixture(
        "outcome_unknown",
        false,
        None,
        false,
        Some(Fault::DeferredRethrow),
    );
}

#[test]
fn job_timeout_takes_precedence_over_lost_reply() {
    run_fixture(
        "outcome_unknown",
        false,
        Some(Duration::from_secs(1)),
        false,
        Some(Fault::Rethrow),
    );
}

#[test]
fn lost_reply_in_handler_prevents_whole_job_retry() {
    run_fixture("outcome_unknown", false, None, false, Some(Fault::Handler));
}

#[test]
fn lost_reply_in_defer_is_not_an_explicitly_handled_return() {
    run_fixture("outcome_unknown", false, None, false, Some(Fault::Deferred));
    run_fixture("completed", false, None, false, Some(Fault::Handled));
}

#[test]
fn job_timeout_boundary_is_unknown_even_after_success() {
    run_case(
        "outcome_unknown",
        false,
        Some(Duration::from_secs(1)),
        false,
    );
}

#[test]
fn job_timeout_overrides_failure_even_with_no_retries() {
    run_case("outcome_unknown", false, Some(Duration::from_secs(2)), true);
}

#[test]
fn force_stop_wins_while_job_timeout_write_is_blocked() {
    run_case("outcome_unknown", true, Some(Duration::from_secs(1)), false);
}

#[test]
fn just_before_job_timeout_preserves_success_and_ordinary_retry() {
    let elapsed = Some(Duration::from_secs(1) - Duration::from_nanos(1));
    run_case("completed", false, elapsed, false);
    run_case("retrying", false, elapsed, true);
}

#[test]
fn interrupted_active_write_restores_unexecuted_queue_entry() {
    fault_case("interrupted", false);
}

#[test]
fn transient_active_write_recovers() {
    fault_case("active", false)
}
#[test]
fn transient_completed_write_recovers_without_reexecution() {
    fault_case("completed", false)
}
#[test]
fn transient_retry_write_publishes_queue_atomically() {
    fault_case("retrying", false)
}
#[test]
fn transient_dead_write_recovers_without_reexecution() {
    fault_case("dead", false)
}
#[test]
fn transient_expired_write_recovers_without_execution() {
    fault_case("expired", false)
}
#[test]
fn cancel_during_active_write_failure_wins() {
    fault_case("active", true)
}
#[test]
fn cancel_during_completed_write_failure_wins() {
    fault_case("completed", true)
}
