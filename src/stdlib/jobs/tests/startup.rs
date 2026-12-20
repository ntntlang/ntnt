use super::*;
use crate::stdlib::jobs::startup::Attempt;
use crate::system_fixture::HANG_GUARD;
use std::sync::mpsc;

// One-shot gates travel from this starter to its own staged threads only.
type ReplayGate = Box<dyn FnOnce() + Send>;
type Decision = Box<dyn FnOnce(&[Arc<CancelToken>])>;
thread_local! {
    static REPLAY: RefCell<Vec<ReplayGate>> = const { RefCell::new(Vec::new()) };
    static DECISION: RefCell<Option<Decision>> = const { RefCell::new(None) };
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

fn directory() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}
fn opts(dir: &std::path::Path, count: i64) -> Value {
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
        JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["scale_test"],
        [777]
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
    with_temp_kv("panic", |_| {
        let dir = directory();
        let original = seed_scale_test_band();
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
            err.contains("initialization panicked") && !err.contains("private fixture"),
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
fn stopped_replay_wait_does_not_join_the_silent_worker() {
    with_clean_runtime(|| {
        let signal = AtomicBool::new(false);
        let mut attempt = Attempt::begin(&signal).unwrap();
        let token = Arc::new(CancelToken::new());
        attempt.workers.push(token.clone());
        let (tx, rx) = mpsc::channel();
        token.cancel();
        assert!(attempt
            .next(&rx, std::time::Instant::now() + HANG_GUARD)
            .unwrap()
            .is_none());
        // A genuine failure already reported is not masked by later cancellation.
        tx.send(Err("real setup failure".into())).unwrap();
        assert!(attempt
            .next(&rx, std::time::Instant::now() + HANG_GUARD)
            .unwrap_err()
            .to_string()
            .contains("real setup failure"));
    });
}

// Exercise the real shutdown entry point without cancelling unrelated tests
// or leaving the process-wide host signal policy installed for another case.
#[test]
fn runtime_shutdown_precedes_listener_cleanup() {
    const CHILD: &str = "NTNT_TEST_SHUTDOWN_DURING_REPLAY";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stdlib::jobs::tests::startup::runtime_shutdown_precedes_listener_cleanup",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("NTNT_WORKER_GROUP")
            .env_remove("NTNT_CONTROL_SOCKET")
            .output()
            .unwrap();
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{out:?}"
        );
        return;
    }
    use_host_shutdown_handler();
    for method in ["work_jobs", "work_async"] {
        with_temp_kv("host_shutdown", |_| {
            let dir = directory();
            let (tx, rx) = mpsc::channel();
            REPLAY.set(vec![Box::new(move || {
                // Shutdown cannot take the listener guard until the starter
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
    with_clean_runtime(|| {
        let dir = directory();
        let options = control_options(&[opts(dir.path(), 1)]).unwrap();
        let _first = crate::control_socket::start_control_socket(&options).unwrap();
        let ready = std::cell::Cell::new(false);
        let second =
            crate::control_socket::start_unless_stopped(&options, || ready.replace(true)).unwrap();
        assert!(second.is_none());
        assert!(dir.path().join("staged.sock").exists());
    });
}

#[test]
fn failure_queued_after_wake_but_before_stop_is_not_lost() {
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
        let error = attempt
            .next(&rx, std::time::Instant::now() + HANG_GUARD)
            .unwrap_err();
        assert!(error.to_string().contains("queued failure"));
    });
}
