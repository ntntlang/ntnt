//! Task limits and worker globals are isolated in child test processes.
use ntnt::interpreter::Value;
use ntnt::stdlib::jobs::{self, JOB_RUNTIME};

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bounds every wait for a fixture event. Only a hang or a bug reaches it.
const HANG_GUARD: Duration = Duration::from_secs(60);

fn map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    )
}
fn call(name: &str, args: &[Value]) -> ntnt::error::Result<Value> {
    match jobs::init().remove(name).unwrap() {
        Value::NativeFunction { func, .. } => func(args),
        _ => unreachable!(),
    }
}
/// Every worker, staged or published, holds one task slot until it returns.
fn active_tasks() -> i64 {
    let Value::NativeFunction { func, .. } = ntnt::stdlib::concurrent::init()
        .remove("task_stats")
        .unwrap()
    else {
        unreachable!()
    };
    let Value::Map(stats) = func(&[]).unwrap() else {
        unreachable!()
    };
    let Value::Int(active) = stats["active_tasks"] else {
        unreachable!()
    };
    active
}
/// Wait for state that stays true once reached; the guard bounds only a hang.
fn wait_for(mut condition: impl FnMut() -> bool) {
    let limit = Instant::now() + HANG_GUARD;
    while !condition() {
        assert!(Instant::now() < limit, "worker startup fixture hung");
        std::thread::yield_now();
    }
}
fn band(name: &str, min: i64, max: i64, count: i64) -> Value {
    map(vec![
        ("name", Value::String(name.into())),
        (
            "range",
            Value::array(vec![Value::Int(min), Value::Int(max)]),
        ),
        ("concurrency", Value::Int(count)),
        ("poll", Value::Int(100)),
    ])
}
fn options(bands: Vec<Value>, queue: &str, socket: &str) -> Value {
    let mut opts = match map(vec![
        ("bands", Value::array(bands)),
        ("queues", Value::array(vec![Value::String(queue.into())])),
    ]) {
        Value::Map(m) => m,
        _ => unreachable!(),
    };
    // Windows has no listener, but must retain the same worker transaction semantics.
    if cfg!(unix) {
        opts.insert("control_socket".into(), Value::String(socket.into()));
    }
    Value::Map(opts)
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn isolated(name: &str, method: &str, existing: bool) {
    run_child(name, || scenario(method, existing));
}
fn run_child(name: &str, run: impl FnOnce()) {
    if std::env::var("NTNT_STARTUP_CHILD").as_deref() == Ok(name) {
        run();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let output = tempfile::tempfile().unwrap();
    let mut child = Process(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .current_dir(dir.path())
            .env("NTNT_STARTUP_CHILD", name)
            .env("NTNT_MAX_TASKS", "8")
            .env("XDG_RUNTIME_DIR", dir.path())
            .env_remove("NTNT_CONTROL_SOCKET")
            .env_remove("NTNT_WORKER_GROUP")
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output.try_clone().unwrap()))
            .spawn()
            .unwrap(),
    );
    wait_for(|| child.0.try_wait().unwrap().is_some());
    let status = child.0.wait().unwrap();
    use std::io::{Read, Seek};
    let mut output = output;
    output.rewind().unwrap();
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();
    assert!(status.success(), "{name}: {text}");
}
fn scenario(method: &str, existing: bool) {
    jobs::use_host_shutdown_handler();
    call(
        "configure_queue",
        &[map(vec![(
            "store",
            Value::String("sqlite::memory:".into()),
        )])],
    )
    .unwrap();
    if existing {
        call(
            "work_async",
            &[options(
                vec![band("old", 0, 99, 1)],
                "old-queue",
                "old.sock",
            )],
        )
        .unwrap();
    }
    let before = format!("{:?}", JOB_RUNTIME.active_bands.lock().unwrap());
    let ids = JOB_RUNTIME.band_worker_task_ids.lock().unwrap().clone();
    let cancels = JOB_RUNTIME.band_cancel_arcs.lock().unwrap().clone();
    let queues = JOB_RUNTIME.active_queues.lock().unwrap().clone();
    let baseline = active_tasks();
    let returned = Arc::new(AtomicBool::new(false));
    // Race status and no-op scaling against publication. Sample once staged workers hold
    // slots (or startup has already returned), then again after it returns.
    // Each snapshot must describe the original pool, never staged bands paired
    // with old task IDs.
    let observer = {
        let returned = Arc::clone(&returned);
        std::thread::spawn(move || {
            let check = || {
                let status = call("worker_status", &[]).unwrap();
                let Value::Map(status) = status else {
                    panic!("expected status map")
                };
                let Value::Array(bands) = &status["bands"] else {
                    panic!("expected bands")
                };
                assert_eq!(bands.len(), usize::from(existing));
                if existing {
                    let Value::Map(band) = &bands[0] else {
                        panic!("expected band")
                    };
                    assert!(matches!(&band["name"], Value::String(name) if name == "old"));
                    assert!(matches!(&band["workers"], Value::Int(1)));
                    assert!(matches!(&band["concurrency"], Value::Int(1)));
                    call(
                        "scale_workers",
                        &[Value::String("old".into()), Value::Int(1)],
                    )
                    .unwrap();
                }
            };
            wait_for(|| active_tasks() > baseline || returned.load(Ordering::Acquire));
            check();
            wait_for(|| returned.load(Ordering::Acquire));
            check();
        })
    };
    // The first band completely spawns, then a later spawn in band two hits
    // the real process task limit. This covers both rollback collections.
    let err = call(
        method,
        &[options(
            vec![band("staged-a", 0, 49, 6), band("staged-b", 50, 99, 4)],
            "rejected-queue",
            "rejected.sock",
        )],
    )
    .unwrap_err();
    returned.store(true, Ordering::Release);
    assert!(
        err.to_string()
            .contains("Maximum concurrent task limit reached (8)"),
        "{err}"
    );
    observer.join().unwrap();
    // A rejected batch must never enter worker_loop (which initializes stats
    // before touching the queue), not merely notice cancellation on a later
    // poll. Join every staged worker through its task slot, and stop at the
    // first loop entry: such a worker is not cancelled and never returns.
    let entered = || {
        let stats = JOB_RUNTIME.band_stats.read().unwrap();
        ["staged-a", "staged-b"]
            .into_iter()
            .filter(|band| stats.contains_key(*band))
            .count()
    };
    wait_for(|| {
        assert_eq!(entered(), 0, "rejected workers entered the consuming loop");
        active_tasks() == baseline
    });
    assert_eq!(entered(), 0, "rejected workers entered the consuming loop");
    assert_eq!(
        format!("{:?}", JOB_RUNTIME.active_bands.lock().unwrap()),
        before,
        "failed startup changed active bands"
    );
    assert_eq!(
        *JOB_RUNTIME.active_queues.lock().unwrap(),
        queues,
        "failed startup changed queue filter"
    );
    assert_eq!(*JOB_RUNTIME.band_worker_task_ids.lock().unwrap(), ids);
    let now = JOB_RUNTIME.band_cancel_arcs.lock().unwrap();
    assert_eq!(
        now.keys().collect::<std::collections::HashSet<_>>(),
        cancels.keys().collect()
    );
    for (band, arcs) in &cancels {
        assert_eq!(now[band].len(), arcs.len());
        for (a, b) in now[band].iter().zip(arcs) {
            assert!(std::sync::Arc::ptr_eq(a, b));
            assert!(!a.is_cancelled(), "rejected startup cancelled the old pool");
        }
    }
    drop(now);
    #[cfg(unix)]
    {
        assert!(!std::path::Path::new("rejected.sock").exists());
        if existing {
            use std::io::{BufRead, BufReader, Write};
            let mut stream = std::os::unix::net::UnixStream::connect("old.sock").unwrap();
            stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
            stream.write_all(b"{\"cmd\":\"status\"}\n").unwrap();
            let mut response = String::new();
            BufReader::new(stream).read_line(&mut response).unwrap();
            let status: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(status["bands"][0]["name"], "old", "{response}");
            assert_eq!(status["bands"][0]["workers"], 1, "{response}");
        }
    }
    if existing {
        // Scaling still resolves the old band and reuses its original filter.
        call(
            "scale_workers",
            &[Value::String("old".into()), Value::Int(2)],
        )
        .unwrap();
        assert_eq!(
            JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["old"].len(),
            2
        );
        assert_eq!(*JOB_RUNTIME.active_queues.lock().unwrap(), queues);
        // Exercise the preserved pool, not just its descriptive metadata.
        JOB_RUNTIME
            .register_job(jobs::JobDefinition {
                name: "OldPoolProbe".into(),
                queue: "old-queue".into(),
                options: Default::default(),
                perform_params: vec![],
                perform_contract: None,
                perform_body: ntnt::ast::Block { statements: vec![] },
                on_failure: None,
            })
            .unwrap();
        call(
            "enqueue",
            &[Value::String("OldPoolProbe".into()), map(vec![])],
        )
        .unwrap();
        // Wait on the band's own counter first: it does not contend with the
        // live workers for the in-memory store.
        let stats = JOB_RUNTIME.get_or_create_band_stats("old");
        wait_for(|| {
            assert_eq!(
                stats.failed.load(Ordering::Acquire),
                0,
                "old pool failed its probe job"
            );
            stats.completed.load(Ordering::Acquire) == 1
        });
        // The worker commits completion right after counting it. Status can
        // be briefly unavailable while a live worker holds the store.
        wait_for(|| {
            jobs::job_status_counts().is_ok_and(|counts| {
                assert_eq!(counts.dead, 0, "old pool failed its probe job");
                counts.completed == 1
            })
        });
    } else {
        // A rejected first startup must not prevent a subsequent valid startup.
        call(
            "work_async",
            &[options(
                vec![band("recovered", 0, 99, 1)],
                "recovered",
                "recovered.sock",
            )],
        )
        .unwrap();
    }
    for arcs in JOB_RUNTIME.band_cancel_arcs.lock().unwrap().values() {
        for arc in arcs {
            arc.cancel();
        }
    }
    ntnt::control_socket::stop_control_socket();
}
#[test]
fn cancelled_start_preserves_pool() {
    run_child("cancelled_start_preserves_pool", || {
        use ntnt::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
        jobs::use_host_shutdown_handler();
        call(
            "configure_queue",
            &[map(vec![(
                "store",
                Value::String("sqlite::memory:".into()),
            )])],
        )
        .unwrap();
        call(
            "work_async",
            &[options(vec![band("old", 0, 99, 1)], "live", "live.sock")],
        )
        .unwrap();
        let ids = JOB_RUNTIME.band_worker_task_ids.lock().unwrap().clone();
        let original = JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["old"][0].clone();
        let caller = Arc::new(CancelToken::new());
        caller.cancel();
        CURRENT_CANCEL_TOKEN.set(Some(caller));
        let opts = options(vec![band("new", 0, 99, 1)], "rejected", "new.sock");
        let async_start = call("work_async", std::slice::from_ref(&opts));
        assert!(async_start.unwrap_err().to_string().contains("cancelled"));
        assert!(matches!(call("work_jobs", &[opts]).unwrap(), Value::Unit));
        CURRENT_CANCEL_TOKEN.set(None);
        wait_for(|| active_tasks() == 1);
        assert_eq!(*JOB_RUNTIME.band_worker_task_ids.lock().unwrap(), ids);
        assert!(!original.is_cancelled());
        assert!(!JOB_RUNTIME.band_stats.read().unwrap().contains_key("new"));
        #[cfg(unix)]
        {
            assert!(std::path::Path::new("live.sock").exists());
            assert!(!std::path::Path::new("new.sock").exists());
        }
        original.cancel();
        ntnt::control_socket::stop_control_socket();
    });
}

#[test]
fn cancellation_at_publication_keeps_ready_workers_out_of_the_loop() {
    run_child(
        "cancellation_at_publication_keeps_ready_workers_out_of_the_loop",
        || {
            use ntnt::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
            call(
                "configure_queue",
                &[map(vec![(
                    "store",
                    Value::String("sqlite::memory:".into()),
                )])],
            )
            .unwrap();
            // Hold the last publication lock until the starter has every report
            // and owns the first lock. No other task in this child touches either.
            let queues = JOB_RUNTIME.active_queues.lock().unwrap();
            let caller = Arc::new(CancelToken::new());
            let token = caller.clone();
            let starter = std::thread::spawn(move || {
                CURRENT_CANCEL_TOKEN.set(Some(token));
                call(
                    "work_async",
                    &[options(
                        vec![band("staged", 0, 99, 2)],
                        "ignored",
                        "late.sock",
                    )],
                )
                .unwrap_err()
                .to_string()
            });
            wait_for(|| {
                assert!(!starter.is_finished());
                JOB_RUNTIME.band_worker_task_ids.try_lock().is_err()
            });
            caller.cancel();
            drop(queues);
            assert!(starter.join().unwrap().contains("cancelled"));
            wait_for(|| active_tasks() == 0);
            assert!(JOB_RUNTIME.band_worker_task_ids.lock().unwrap().is_empty());
            assert!(JOB_RUNTIME.active_bands.lock().unwrap().is_empty());
            assert!(JOB_RUNTIME.band_stats.read().unwrap().is_empty());
            assert!(!std::path::Path::new("late.sock").exists());
        },
    );
}

#[test]
fn retired_blocking_caller_drains_only_its_scaled_workers() {
    run_child(
        "retired_blocking_caller_drains_only_its_scaled_workers",
        || {
            use ntnt::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
            jobs::use_host_shutdown_handler();
            call(
                "configure_queue",
                &[map(vec![(
                    "store",
                    Value::String("sqlite::memory:".into()),
                )])],
            )
            .unwrap();
            let caller = Arc::new(CancelToken::new());
            let token = caller.clone();
            let old = std::thread::spawn(move || {
                CURRENT_CANCEL_TOKEN.set(Some(token));
                call(
                    "work_jobs",
                    &[options(vec![band("old", 0, 99, 1)], "old", "same.sock")],
                )
                .unwrap();
            });
            wait_for(|| {
                JOB_RUNTIME
                    .active_bands
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|b| b.name == "old")
            });
            call(
                "scale_workers",
                &[Value::String("old".into()), Value::Int(2)],
            )
            .unwrap();
            wait_for(|| active_tasks() == 2);
            let old_tokens = JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["old"].clone();
            assert_eq!(old_tokens.len(), 2);
            call(
                "work_async",
                &[options(vec![band("next", 0, 99, 1)], "next", "same.sock")],
            )
            .unwrap();
            let new_token = JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["next"][0].clone();
            caller.cancel();
            wait_for(|| old.is_finished());
            old.join().unwrap();
            assert!(old_tokens.iter().all(|token| token.is_cancelled()));
            assert!(!new_token.is_cancelled());
            wait_for(|| active_tasks() == 1);
            #[cfg(unix)]
            assert!(std::path::Path::new("same.sock").exists());
            new_token.cancel();
            ntnt::control_socket::stop_control_socket();
        },
    );
}

#[test]
#[cfg(unix)]
fn listener_only_recommit_keeps_live_pool_scalable() {
    run_child("listener_only_recommit_keeps_live_pool_scalable", || {
        use ntnt::control_socket::{connect_client, start_control_socket, ControlOptions};
        use std::io::{BufRead, BufReader, Write};
        let path = std::env::current_dir().unwrap().join("live.sock");
        call(
            "configure_queue",
            &[map(vec![(
                "store",
                Value::String("sqlite::memory:".into()),
            )])],
        )
        .unwrap();
        call(
            "work_async",
            &[options(vec![band("live", 0, 99, 1)], "live", "live.sock")],
        )
        .unwrap();
        let options = ControlOptions {
            control_socket: Some(path.clone()),
            worker_group: None,
        };
        start_control_socket(&options)
            .unwrap()
            .try_commit()
            .unwrap();
        let mut client = connect_client(&path, HANG_GUARD).unwrap();
        client.set_read_timeout(Some(HANG_GUARD)).unwrap();
        client
            .write_all(b"{\"cmd\":\"scale\",\"band\":\"live\",\"count\":2}\n")
            .unwrap();
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["live"].len(),
            2
        );
        ntnt::stdlib::shutdown_runtimes();
    });
}

#[test]
fn failed_async_start_preserves_pool() {
    isolated("failed_async_start_preserves_pool", "work_async", true);
}
#[test]
fn failed_blocking_start_preserves_pool() {
    isolated("failed_blocking_start_preserves_pool", "work_jobs", true);
}
#[test]
fn failed_async_first_start_is_unpublished() {
    isolated(
        "failed_async_first_start_is_unpublished",
        "work_async",
        false,
    );
}
#[test]
fn failed_blocking_first_start_is_unpublished() {
    isolated(
        "failed_blocking_first_start_is_unpublished",
        "work_jobs",
        false,
    );
}
