use super::*;
use crate::stdlib::jobs::startup::Attempt;
use crate::system_fixture::HANG_GUARD;
use std::sync::mpsc;

// One-shot gates travel from this starter to its own staged threads only.
type ReplayGate = Box<dyn FnOnce() + Send>;
type Decision = Box<dyn FnOnce(&[Arc<CancelToken>])>;
thread_local! {
    pub(super) static REPLAY: RefCell<Vec<ReplayGate>> = const { RefCell::new(Vec::new()) };
    static DECISION: RefCell<Option<Decision>> = const { RefCell::new(None) };
    pub(in crate::stdlib::jobs) static ON_CONTENTION: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    pub(in crate::stdlib::jobs) static ON_WAKE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}
pub(in crate::stdlib::jobs) fn take_replay_gate() -> Option<ReplayGate> {
    REPLAY.with_borrow_mut(Vec::pop)
}
pub(in crate::stdlib::jobs) fn before_decision(workers: &[Arc<CancelToken>]) {
    if let Some(f) = DECISION.take() {
        f(workers);
    }
}

// Re-execute tests that hold a worker, own a listener, or shut down the
// runtime. The parent can still kill and reap a deadlocked starter.
pub(super) fn isolated() -> bool {
    use crate::bounded_output::BoundedOutput;
    const CHILD: &str = "NTNT_TEST_PENDING_START";
    let thread = std::thread::current();
    let name = thread.name().expect("named Rust test");
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return false;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name)
        .env("NTNT_MAX_TASKS", "8")
        .env_remove("NTNT_WORKER_GROUP")
        .env_remove("NTNT_CONTROL_SOCKET")
        .bounded_output();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
    true
}

pub(super) fn directory() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}
pub(super) fn opts(dir: &std::path::Path, count: i64) -> Value {
    let mut opts = HashMap::from([("concurrency".into(), Value::Int(count))]);
    if cfg!(unix) {
        opts.insert(
            "control_socket".into(),
            Value::String(dir.join("staged.sock").to_string_lossy().into_owned()),
        );
    }
    Value::Map(opts)
}
fn no_publication(dir: &std::path::Path, original: &Arc<CancelToken>) {
    assert_eq!(
        *JOB_RUNTIME.band_worker_task_ids.lock().unwrap(),
        HashMap::from([("scale_test".into(), vec![777])])
    );
    let tokens = JOB_RUNTIME.band_cancel_arcs.lock().unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens["scale_test"].len(), 1);
    assert!(Arc::ptr_eq(&tokens["scale_test"][0], original));
    drop(tokens);
    let bands = JOB_RUNTIME.active_bands.lock().unwrap();
    assert_eq!(bands.len(), 1);
    let band = &bands[0];
    assert_eq!(
        (
            band.name.as_str(),
            band.min_priority,
            band.max_priority,
            band.concurrency,
            band.poll_interval_ms
        ),
        ("scale_test", 0, 99, 1, 10)
    );
    drop(bands);
    assert_eq!(
        JOB_RUNTIME.active_queues.lock().unwrap().as_deref(),
        Some(["original".to_owned()].as_slice())
    );
    assert!(!original.is_cancelled());
    assert!(!JOB_RUNTIME
        .band_stats
        .read()
        .unwrap()
        .contains_key("normal"));
    assert!(JOB_RUNTIME.get_job("Late").unwrap().is_none());
    assert!(!dir.join("staged.sock").exists());
}

#[test]
fn cancelled_async_caller_cannot_replace_the_current_pool() {
    with_temp_kv("cancel_caller", |_| {
        let original = seed_scale_test_band();
        *JOB_RUNTIME.active_queues.lock().unwrap() = Some(vec!["original".to_owned()]);
        let dir = directory();
        let caller = Arc::new(CancelToken::new());
        caller.cancel();
        let previous = CURRENT_CANCEL_TOKEN.with(|t| t.replace(Some(caller)));
        let result = get_fn(&init(), "work_async")(&[opts(dir.path(), 1)]);
        CURRENT_CANCEL_TOKEN.with(|t| t.replace(previous));
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("startup cancelled"));
        no_publication(dir.path(), &original);
    });
}

#[test]
fn stop_after_last_report_prevents_publication_including_declarations() {
    for cause in ["caller", "worker", "signal", "shutdown"] {
        with_temp_kv("last_report", |_| {
            let original = seed_scale_test_band();
            *JOB_RUNTIME.active_queues.lock().unwrap() = Some(vec!["original".to_owned()]);
            let dir = directory();
            let file = dir.path().join("app.tnt");
            std::fs::write(&file, "job Late on default { perform() { 1 } }").unwrap();
            JOB_RUNTIME.set_source_file(file.to_string_lossy().into_owned());
            let caller = Arc::new(CancelToken::new());
            let previous = CURRENT_CANCEL_TOKEN.with(|t| t.replace(Some(caller.clone())));
            let signal = Arc::new(AtomicBool::new(false));
            let stop = signal.clone();
            let (tx, rx) = mpsc::channel();
            DECISION.set(Some(Box::new(move |workers| {
                match cause {
                    "caller" => caller.cancel(),
                    "worker" => workers[0].cancel(),
                    "signal" => stop.store(true, AtomicOrdering::Release),
                    _ => drop(begin_shutdown()),
                }
                tx.send(workers.to_vec()).unwrap();
            })));
            let result = start_async_workers(&[opts(dir.path(), 2)], &signal);
            CURRENT_CANCEL_TOKEN.with(|t| t.replace(previous));
            assert!(result.unwrap().is_none(), "{cause}");
            let staged = rx.try_recv().expect("reached final decision");
            assert_eq!(staged.len(), 2);
            assert!(staged.iter().all(|t| t.is_cancelled()));
            no_publication(dir.path(), &original);
        });
    }
}

#[test]
fn successful_start_transfers_workers_out_of_caller_cancellation() {
    if isolated() {
        return;
    }
    with_temp_kv("after_publication", |_| {
        let dir = directory();
        let caller = Arc::new(CancelToken::new());
        let previous = CURRENT_CANCEL_TOKEN.with(|t| t.replace(Some(caller.clone())));
        let result = get_fn(&init(), "work_async")(&[opts(dir.path(), 1)]);
        caller.cancel();
        CURRENT_CANCEL_TOKEN.with(|t| t.replace(previous));
        let Value::Array(handles) = result.unwrap() else {
            panic!()
        };
        let Value::TaskHandle(id) = handles[0] else {
            panic!()
        };
        let worker = JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["normal"][0].clone();
        assert!(!worker.is_cancelled());
        assert!(RUNTIME.task_is_running(id));
        worker.cancel();
        let limit = std::time::Instant::now() + HANG_GUARD;
        while RUNTIME.task_is_running(id) {
            assert!(std::time::Instant::now() < limit);
            std::thread::yield_now();
        }
        crate::control_socket::stop_control_socket();
    });
}

#[test]
fn initializer_panic_reaches_starter_despite_silent_sibling() {
    if isolated() {
        return;
    }
    with_temp_kv("panic", |_| {
        let dir = directory();
        let original = seed_scale_test_band();
        *JOB_RUNTIME.active_queues.lock().unwrap() = Some(vec!["original".to_owned()]);
        JOB_RUNTIME.set_source_file(dir.path().join("panic.tnt").to_string_lossy().into_owned());
        let (held, entered) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (done, late) = mpsc::channel();
        REPLAY.set(vec![
            Box::new(move || {
                entered.recv().unwrap();
                panic!("private fixture panic");
            }),
            Box::new(move || {
                held.send(()).unwrap();
                if gate.recv().is_ok() {
                    done.send(is_current_task_cancelled()).unwrap();
                }
            }),
        ]);
        let err = get_fn(&init(), "work_async")(&[opts(dir.path(), 2)])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("initialization panicked")
                && err.contains("normal")
                && err.contains("panic.tnt")
                && !err.contains("private fixture"),
            "{err}"
        );
        no_publication(dir.path(), &original);
        release.send(()).unwrap();
        assert!(late.recv_timeout(HANG_GUARD).unwrap());
    });
}

#[test]
fn shutdown_covers_queued_callers_and_allows_later_starts() {
    with_clean_runtime(|| {
        let signal = AtomicBool::new(false);
        let queued = Attempt::begin(&signal).unwrap();
        let first = begin_shutdown();
        let second = begin_shutdown();
        drop(first);
        assert!(Attempt::begin(&signal).is_none());
        drop(second);
        assert!(queued.stopped());
        assert!(!Attempt::begin(&signal).unwrap().stopped());
    });
}

#[test]
fn source_less_start_does_not_need_the_callers_stderr_lock() {
    if isolated() {
        return;
    }
    with_temp_kv("bare", |_| {
        let dir = directory();
        assert!(JOB_RUNTIME.get_source_file().is_none());
        // The embedding application can hold stderr until startup returns.
        // A worker cannot acquire that lock before reporting readiness.
        let result = {
            let _stderr = std::io::stderr().lock();
            get_fn(&init(), "work_async")(&[opts(dir.path(), 1)])
        };
        let Value::Array(handles) = result.unwrap() else {
            panic!()
        };
        assert_eq!(handles.len(), 1);
        assert!(matches!(handles[0], Value::TaskHandle(_)));
        JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["normal"][0].cancel();
        super::ownership::wait_stopped();
        crate::control_socket::stop_control_socket();
    });
}

#[test]
fn a_wake_without_a_report_is_not_an_initialization_failure() {
    if isolated() {
        return;
    }
    with_clean_runtime(|| {
        let signal = AtomicBool::new(false);
        let attempt = Attempt::begin(&signal).unwrap();
        let (tx, rx) = mpsc::channel();
        let (start, gate) = mpsc::channel();
        // Keep the channel open but empty until the starter observes a wake.
        // Only then can the initializer report success.
        ON_WAKE.set(Some(Box::new(move || {
            tx.send(Ok(Some((start, Vec::new())))).unwrap();
        })));
        let (activate, _) = attempt.next(&rx).unwrap().unwrap();
        activate.send(()).unwrap();
        gate.try_recv().unwrap();
    });
}

#[test]
fn lost_startup_channel_fails_instead_of_waiting_again() {
    if isolated() {
        return;
    }
    with_clean_runtime(|| {
        let signal = AtomicBool::new(false);
        let attempt = Attempt::begin(&signal).unwrap();
        let (tx, rx) = mpsc::channel();
        drop(tx);
        let error = attempt.next(&rx).unwrap_err();
        assert!(error
            .to_string()
            .contains("job worker initialization failed"));
    });
}

#[test]
fn stopped_replay_wait_does_not_join_the_silent_worker() {
    if isolated() {
        return;
    }
    with_clean_runtime(|| {
        let signal = AtomicBool::new(false);
        let mut attempt = Attempt::begin(&signal).unwrap();
        let token = Arc::new(CancelToken::new());
        attempt.workers.push(token.clone());
        let (tx, rx) = mpsc::channel();
        token.cancel();
        assert!(attempt.next(&rx).unwrap().is_none());
        // A genuine failure already reported is not masked by later cancellation.
        tx.send(Err("real setup failure".into())).unwrap();
        assert!(attempt
            .next(&rx)
            .unwrap_err()
            .to_string()
            .contains("real setup failure"));
    });
}

// Exercise the real shutdown entry point without cancelling unrelated tests
// or leaving the process-wide host signal policy installed for another case.
#[test]
fn runtime_shutdown_precedes_listener_cleanup() {
    if isolated() {
        return;
    }
    use_host_shutdown_handler();
    for method in ["work_jobs", "work_async"] {
        with_temp_kv("host_shutdown", |_| {
            let dir = directory();
            let (tx, rx) = mpsc::channel();
            REPLAY.set(vec![Box::new(move || {
                // Shutdown cannot take the startup guard until the starter
                // abandons this initializer. The report cannot arrive first.
                crate::stdlib::shutdown_runtimes();
                tx.send(is_current_task_cancelled()).unwrap();
            })]);
            let result = get_fn(&init(), method)(&[opts(dir.path(), 1)]);
            if method == "work_async" {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("startup cancelled"));
            } else {
                assert!(matches!(result, Ok(Value::Unit)), "{result:?}");
            }
            assert!(rx.recv_timeout(HANG_GUARD).unwrap());
            assert!(!dir.path().join("staged.sock").exists());
            assert!(JOB_RUNTIME.active_bands.lock().unwrap().is_empty());
        });
    }
}

#[cfg(unix)]
#[test]
fn queued_listener_wait_observes_cancellation_before_first_start_returns() {
    if isolated() {
        return;
    }
    with_temp_kv("queued", |_| {
        for shutdown in [false, true] {
            let first = directory();
            let queued = directory();
            let result = start_workers(&[opts(first.path(), 1)], &AtomicBool::new(false), || {
                // The second attempt must queue even on a different path.
                // Stop it only after it has contended on the first start.
                let signal = Arc::new(AtomicBool::new(false));
                let stop = signal.clone();
                ON_CONTENTION.set(Some(Box::new(move || {
                    if shutdown {
                        drop(begin_shutdown());
                    } else {
                        stop.store(true, AtomicOrdering::Release);
                    }
                })));
                let second = start_async_workers(&[opts(queued.path(), 1)], &signal).unwrap();
                assert!(second.is_none());
                assert!(!queued.path().join("staged.sock").exists());
                assert!(first.path().join("staged.sock").exists());
                Ok(())
            })
            .unwrap();
            if shutdown {
                assert!(result.is_none());
            } else {
                let (_, owner) = result.expect("local stop cancelled the earlier start");
                owner.cancel().unwrap();
                crate::control_socket::stop_pool_socket(&owner);
            }
            assert!(!first.path().join("staged.sock").exists());
            super::ownership::wait_stopped();
        }
    });
}

#[test]
fn failure_queued_after_wake_but_before_stop_is_not_lost() {
    if isolated() {
        return;
    }
    with_clean_runtime(|| {
        let signal = Arc::new(AtomicBool::new(false));
        let attempt = Attempt::begin(&signal).unwrap();
        let (tx, rx) = mpsc::channel();
        let stop = signal.clone();
        ON_WAKE.set(Some(Box::new(move || {
            let (gate, _) = mpsc::channel();
            tx.send(Ok(Some((gate, Vec::new())))).unwrap();
            tx.send(Err("queued failure".into())).unwrap();
            stop.store(true, AtomicOrdering::Release);
        })));
        let error = attempt.next(&rx).unwrap_err();
        assert!(error.to_string().contains("queued failure"));
    });
}

#[cfg(unix)]
#[test]
fn stop_while_host_is_configuring_does_not_wait_for_the_store_lock() {
    if isolated() {
        return;
    }
    with_temp_kv("store_wait", |_| {
        let dir = directory();
        let signal = Arc::new(AtomicBool::new(false));
        let stop = signal.clone();
        // A host configuration writer owns this lock across its store open.
        // Stop only after the starter actually encounters contention. Hold it through rollback.
        let store = JOB_RUNTIME.kv_handle_info.lock().unwrap();
        let path = dir.path().join("staged.sock");
        let marker = path.clone();
        ON_CONTENTION.set(Some(Box::new(move || {
            assert!(marker.exists());
            stop.store(true, AtomicOrdering::Release);
        })));
        let cancelled = start_async_workers(&[opts(dir.path(), 1)], &signal)
            .unwrap()
            .is_none();
        drop(store);
        assert!(cancelled);
        assert!(!path.exists());
    });
}
