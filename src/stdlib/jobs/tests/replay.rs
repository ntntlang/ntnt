use super::*;
use crate::system_fixture::HANG_GUARD;
use std::sync::mpsc;

fn configure(store: &str, lease: i64) -> Value {
    get_fn(&init(), "configure_queue")(&[Value::Map(HashMap::from([
        ("store".into(), Value::String(store.into())),
        ("lease_seconds".into(), Value::Int(lease)),
        (
            "retention".into(),
            Value::Map(HashMap::from([(
                "completed_days".into(),
                Value::Int(lease),
            )])),
        ),
    ]))])
    .unwrap();
    JOB_RUNTIME.get_or_init_kv().unwrap()
}

#[test]
fn late_replay_cannot_redirect_host_enqueues() {
    with_clean_runtime(|| {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("app.tnt");
        std::fs::write(&src, r#"import { configure_queue } from "std/jobs"
            unwrap(configure_queue(map { "store": "sqlite::memory:", "lease_seconds": 12, "retention": map {"completed_days": 12} }))
            job ReplayOnly on other { perform() { 1 } }"#).unwrap();
        JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
        JOB_RUNTIME
            .register_job(test_job_def("Proof", "other"))
            .unwrap();
        let a = configure("sqlite::memory:", 12);
        let module = init();
        let first = enqueue_job(&module, "Proof", HashMap::new());
        let (go, wait) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let (task, _) = spawn_worker_task(
            Setup::capture().unwrap(),
            default_bands().remove(0),
            None,
            Some(wait),
            Some(tx),
        )
        .unwrap();
        let Value::TaskHandle(id) = task else {
            unreachable!()
        };
        let b = configure(dir.path().join("current.db").to_str().unwrap(), 48);
        let second = enqueue_job(&module, "Proof", HashMap::new());
        go.send(()).unwrap();
        // The worker has evaluated the old source, but never receives permission to claim.
        drop(rx.recv_timeout(HANG_GUARD).unwrap().unwrap());
        let limit = std::time::Instant::now() + HANG_GUARD;
        while RUNTIME.task_is_running(id) {
            assert!(std::time::Instant::now() < limit);
            std::thread::yield_now();
        }
        let third = enqueue_job(&module, "Proof", HashMap::new());
        for (handle, id) in [(&a, first), (&b, second), (&b, third)] {
            let Value::Map(data) = kv::kv_get(handle, &format!("jobs:data:{id}")).unwrap() else {
                panic!("enqueue landed in the wrong store")
            };
            assert!(matches!(data.get("attempts"), Some(Value::Int(0))));
        }
        assert_eq!(JOB_RUNTIME.lease_policy.read().unwrap().duration_ms, 48_000);
        assert_eq!(
            JOB_RUNTIME.history_retention.read().unwrap().completed_secs,
            Some(48 * 86400)
        );
        assert!(JOB_RUNTIME.get_job("ReplayOnly").unwrap().is_none());
    });
}

#[test]
fn replay_testing_helpers_do_not_observe_or_drain_host_captures() {
    with_temp_kv("replay_capture", |_| {
        let module = init();
        activate_testing_mode(&module);
        JOB_RUNTIME
            .register_job(test_job_def("Captured", "other"))
            .unwrap();
        enqueue_job(&module, "Captured", HashMap::new());
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("testing.tnt");
        std::fs::write(&src, r#"import { configure_queue, drain_jobs, clear_jobs, assert_not_enqueued } from "std/jobs"
            unwrap(configure_queue(map { "mode": "testing" }))
            unwrap(assert_not_enqueued("Captured"))
            assert(unwrap(drain_jobs()) == 0)
            unwrap(clear_jobs())"#).unwrap();
        JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
        Setup::capture().unwrap().evaluate().unwrap();
        get_fn(&module, "assert_enqueued")(&[Value::String("Captured".into())]).unwrap();
    });
}

#[test]
fn only_final_selection_must_match_and_replay_keeps_memory_identity() {
    with_temp_kv("replay_settings", |original| {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("options.tnt");
        JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
        let host = Setup::capture().unwrap();
        JOB_RUNTIME
            .register_job(test_job_def("Marker", "other"))
            .unwrap();
        enqueue_job(&init(), "Marker", HashMap::new());
        let target = dir.path().join("not-selected.db");
        let url = serde_json::to_string(&target).unwrap();
        let select = format!(
            r#"import {{ configure_queue, jobs_status }} from "std/jobs"
            unwrap(configure_queue(map {{ "store": {url} }}))
            assert(unwrap(jobs_status())["counts"]["total"] == 0)"#
        );
        std::fs::write(
            &src,
            format!(
                r#"{select}
            fn original_settings() {{
                assert(unwrap(jobs_status())["counts"]["total"] == 0)
                return map {{ "store": "sqlite::memory:" }}
            }}
            unwrap(configure_queue(original_settings()))
            assert(unwrap(jobs_status())["counts"]["total"] == 1)"#
            ),
        )
        .unwrap();
        host.evaluate().unwrap();
        for opts in [
            format!(r#""store": {url}"#),
            r#""store": "sqlite::memory:", "lease_seconds": 12"#.to_owned(),
            r#""store": "sqlite::memory:", "retention": map {"completed_days": 7}"#.to_owned(),
            r#""mode": "testing""#.to_owned(),
        ] {
            std::fs::write(
                &src,
                format!(
                    r#"import {{ configure_queue }} from "std/jobs"
                unwrap(configure_queue(map {{ {opts} }}))"#
                ),
            )
            .unwrap();
            let error = host
                .evaluate()
                .err()
                .expect("divergence must fail")
                .to_string();
            assert!(
                error.contains("options.tnt")
                    && error.contains("differs from the host")
                    && !error.contains("not-selected"),
                "{error}"
            );
        }
        // A failed configuration must remain catchable, not a successful
        // selection that first reports a mismatch after setup has returned.
        let missing = serde_json::to_string(&dir.path().join("missing").join("jobs.db")).unwrap();
        std::fs::write(
            &src,
            format!(
                r#"import {{ configure_queue }} from "std/jobs"
            fn select_store() {{
                let cfg = configure_queue(map {{ "store": {missing} }}) otherwise {{
                    return configure_queue(map {{ "store": "sqlite::memory:" }})
                }}
                return Err("unexpected success")
            }}
            unwrap(select_store())"#
            ),
        )
        .unwrap();
        host.evaluate().unwrap();
        assert_eq!(
            extract_kv_handle_info(original).unwrap().store_id,
            Setup::capture().unwrap().store.store_id
        );
        assert!(JOB_RUNTIME.test_queue.lock().unwrap().is_none());
    });
}

#[test]
fn queue_command_options_are_validated_before_open() {
    with_temp_kv("queue_exchange_validation", |_| {
        let module = init();
        let select = get_fn(&module, "configure_queue");
        let host = Setup::capture().unwrap();
        for name in [
            "connect_timeout_ms",
            "operation_timeout_ms",
            "idle_timeout_ms",
        ] {
            for invalid in [
                Value::Int(0),
                Value::Int(-1),
                Value::Float(1.5),
                Value::Int(i64::from(u32::MAX) + 1),
                Value::String("private-value".into()),
            ] {
                let error = select(&[Value::Map(HashMap::from([
                    (
                        "store".into(),
                        Value::String("valkey://invalid:port".into()),
                    ),
                    (name.into(), invalid),
                ]))])
                .unwrap_err()
                .to_string();
                assert!(
                    error.contains(name) && !error.contains("private-value"),
                    "{error}"
                );
            }
            for (key, value) in [("mode", "testing"), ("store", "sqlite::memory:")] {
                let error = select(&[Value::Map(HashMap::from([
                    (key.into(), Value::String(value.into())),
                    (name.into(), Value::Int(1)),
                ]))])
                .unwrap_err()
                .to_string();
                assert!(
                    error.contains(name) && !error.contains("private-value"),
                    "{error}"
                );
            }
        }
        assert!(Setup::capture().unwrap() == host);
    });
}

#[test]
fn queue_connection_policy_survives_reselection_replay_and_inspection() {
    use crate::stdlib::redis_test_server::{self as stand_in, Plan};
    with_clean_runtime(|| {
        let server = stand_in::start(vec![Plan::Queue], None);
        let url = format!("valkey://127.0.0.1:{}/4", server.port);
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("setup.tnt");
        JOB_RUNTIME.set_source_file(entry.to_str().unwrap().to_owned());
        let configure = |ms: Option<u32>| {
            let mut opts = HashMap::from([
                ("store".into(), Value::String(url.clone())),
                ("idle_timeout_ms".into(), Value::Int(30000)),
                ("operation_timeout_ms".into(), Value::Int(60000)),
            ]);
            if let Some(n) = ms {
                opts.insert("connect_timeout_ms".into(), Value::Int(n.into()));
            }
            get_fn(&init(), "configure_queue")(&[Value::Map(opts)])
        };
        let limit = Some(u32::MAX);
        configure(limit).unwrap();
        let host = Setup::capture().unwrap();
        assert_eq!(
            host.store.endpoint.timeouts.connect,
            Some(std::time::Duration::from_millis(u32::MAX.into()))
        );
        assert_eq!(
            host.store.endpoint.timeouts.idle,
            Some(std::time::Duration::from_secs(30))
        );
        assert_eq!(
            host.store.endpoint.timeouts.operation,
            Some(std::time::Duration::from_secs(60))
        );
        for (idle, operation) in [(30001, 60000), (30000, 60001)] {
            let same_url = Value::Map(HashMap::from([
                ("store".into(), Value::String(url.clone())),
                ("connect_timeout_ms".into(), Value::Int(u32::MAX.into())),
                ("idle_timeout_ms".into(), Value::Int(idle)),
                ("operation_timeout_ms".into(), Value::Int(operation)),
            ]));
            assert!(get_fn(&init(), "configure_queue")(&[same_url]).is_err());
            assert!(Setup::capture().unwrap() == host);
        }
        for conflicting in [None, Some(u32::MAX - 1)] {
            configure(limit).unwrap();
            let err = configure(conflicting).unwrap_err().to_string();
            assert!(err.contains("connect_timeout_ms") && !err.contains(&url));
            assert!(Setup::capture().unwrap() == host);
        }
        let select = format!(
            r#"unwrap(configure_queue(map {{"store":"{url}", "connect_timeout_ms":4294967295, "operation_timeout_ms":60000, "idle_timeout_ms":30000}}))"#
        );
        let omitted = format!(r#"unwrap(configure_queue(map {{"store":"{url}"}}))"#);
        let run = |body: &str| {
            std::fs::write(
                &entry,
                format!("import {{ configure_queue }} from \"std/jobs\"\n{body}\n0"),
            )
            .unwrap();
            host.evaluate()
        };
        run(&format!("{select}\n{select}")).unwrap();
        let err = run(&omitted).err().expect("mismatched replay accepted");
        assert!(err.to_string().contains("differs from the host"), "{err}");
        let conflict =
            format!("{select}\nlet caught = try {{ {omitted} }}\nassert(is_err(caught))");
        for recovered in [false, true] {
            let body = if recovered {
                format!("{conflict}\n{select}")
            } else {
                conflict.clone()
            };
            assert_eq!(run(&body).is_ok(), recovered);
            let result = with_reconciliation_config(|| create_job_interpreter(entry.to_str()));
            assert_eq!(result.is_ok(), recovered);
        }
        assert!(Setup::capture().unwrap() == host);
        with_reconciliation_config(|| {
            configure(limit).unwrap();
            let reader_id = || {
                extract_kv_handle_info(&JOB_RUNTIME.get_or_init_kv().unwrap())
                    .unwrap()
                    .store_id
            };
            let original = reader_id();
            invalidate_queue_selection();
            assert!(JOB_RUNTIME.get_or_init_kv().is_err());
            configure(limit).unwrap();
            assert_eq!(
                reader_id(),
                original,
                "identical CLI setup opened another connection"
            );
        });
    });
}

#[test]
fn failed_outer_selection_cannot_admit_a_replay() {
    with_temp_kv("replay_nested_config", |original| {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("app.tnt");
        JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
        let host = Setup::capture().unwrap();
        for call in [
            "configure_queue(settings())",
            "settings().configure_queue()",
        ] {
            let fixture = format!(
                r#"
import {{ configure_queue, jobs_status }} from "std/jobs"
fn settings() {{
    unwrap(configure_queue(map {{ "store": "sqlite::memory:" }}))
    unwrap(Err("could not compute settings"))
}}
let result = try {{ {call} }}
assert(is_err(result))
0
"#
            );
            std::fs::write(&src, &fixture).unwrap();
            let error = host
                .evaluate()
                .err()
                .unwrap_or_else(|| panic!("{call}: accepted failed outer selection"));
            assert!(
                error.to_string().contains("job queue configuration failed"),
                "{call}: {error}"
            );
            std::fs::write(
                &src,
                format!(
                    r#"{fixture}
assert(is_err(jobs_status()))
unwrap(configure_queue(map {{ "store": "sqlite::memory:" }}))
assert(is_ok(jobs_status()))"#
                ),
            )
            .unwrap();
            host.evaluate().unwrap();
        }
        assert!(Setup::capture().unwrap() == host);
        assert_eq!(
            host.store.store_id,
            extract_kv_handle_info(original).unwrap().store_id
        );
    });
}

#[test]
fn imported_declarations_wait_for_admission_and_host_definitions_win() {
    with_temp_kv("replay_declarations", |original| {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("app.tnt");
        let imported = dir.path().join("helper.tnt");
        std::fs::write(
            &imported,
            r#"import { configure_queue } from "std/jobs"
            let select = configure_queue
            unwrap(select(map {"store": "sqlite::memory:"}))
            job Imported on mail { perform() { 1 } }
            job Duplicate on ignored { perform() {} }
            export fn loaded() { true }"#,
        )
        .unwrap();
        let source = r#"import { loaded } from "./helper.tnt"
            assert(loaded())
            job Local on work { perform() { 2 } }"#;
        std::fs::write(&src, source).unwrap();
        JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
        let setup = Setup::capture().unwrap();
        let (_, pending) = setup.evaluate().unwrap();
        assert!(JOB_RUNTIME.get_job("Imported").unwrap().is_none());
        JOB_RUNTIME
            .register_job(test_job_def("Duplicate", "host"))
            .unwrap();
        setup
            .additions(pending)
            .unwrap()
            .unwrap()
            .publish()
            .unwrap();
        for (name, queue) in [
            ("Imported", "mail"),
            ("Local", "work"),
            ("Duplicate", "host"),
        ] {
            assert_eq!(JOB_RUNTIME.get_job(name).unwrap().unwrap().queue, queue);
        }
        assert_eq!(
            extract_kv_handle_info(original).unwrap().store_id,
            Setup::capture().unwrap().store.store_id
        );
        std::fs::write(
            &src,
            r#"job Dropped on work { perform() { 1 } }
            import { configure_queue } from "std/jobs"
            unwrap(configure_queue(map { "lease_seconds": 1 }))"#,
        )
        .unwrap();
        assert!(setup
            .evaluate()
            .err()
            .unwrap()
            .to_string()
            .contains("lease_seconds"));
        assert!(JOB_RUNTIME.get_job("Dropped").unwrap().is_none());
        std::fs::write(
            &src,
            r#"import { configure_queue } from "std/jobs"
            unwrap(configure_queue(map { "store": "redis://localhost:bad-port" }))
            unwrap(configure_queue(map { "store": "sqlite::memory:" }))"#,
        )
        .unwrap();
        assert!(setup
            .evaluate()
            .err()
            .expect("malformed intermediate selector")
            .to_string()
            .contains("Invalid Redis URL"));
        assert!(!bootstrap::active());
    });
}

#[test]
fn scaled_replay_uses_its_captured_entry_and_cannot_install_stale_declarations() {
    with_clean_runtime(|| {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("app.tnt");
        let mark = dir.path().join("replayed");
        std::fs::write(&src, format!(r#"import {{ write_file }} from "std/fs"
            import {{ configure_queue }} from "std/jobs"
            unwrap(configure_queue(map {{ "store": "sqlite::memory:", "lease_seconds": 12, "retention": map {{"completed_days": 12}} }}))
            job Stale on other {{ perform() {{ 1 }} }}
            unwrap(write_file({}, "old"))"#,serde_json::to_string(&mark).unwrap())).unwrap();
        JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
        configure("sqlite::memory:", 12);
        let (send, recv) = mpsc::channel();
        let (task, _cancel) = spawn_worker_task(
            Setup::capture().unwrap(),
            default_bands().remove(0),
            None,
            Some(recv),
            None,
        )
        .unwrap();
        let Value::TaskHandle(id) = task else {
            unreachable!()
        };
        let b = configure(dir.path().join("new.db").to_str().unwrap(), 48);
        JOB_RUNTIME.set_source_file("replacement.tnt".into());
        send.send(()).unwrap();
        let limit = std::time::Instant::now() + HANG_GUARD;
        while RUNTIME.task_is_running(id) {
            assert!(std::time::Instant::now() < limit);
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read_to_string(mark).unwrap(), "old");
        let current = Setup::capture().unwrap();
        assert_eq!(
            current.store.store_id,
            extract_kv_handle_info(&b).unwrap().store_id
        );
        assert_eq!(current.lease.duration_ms, 48_000);
        assert_eq!(
            JOB_RUNTIME.get_source_file().as_deref(),
            Some("replacement.tnt")
        );
        assert!(JOB_RUNTIME.get_job("Stale").unwrap().is_none());
    });
}

#[test]
fn replay_worker_status_never_replaces_the_host_pause_cache() {
    with_temp_kv("replay_pause_cache", |_| {
        pause_queue_impl("host").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pause.tnt");
        JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
        let alt = dir.path().join("private.db");
        let store = kv::open_queue(alt.to_str().unwrap(), Default::default()).unwrap();
        kv::kv_set(
            &store,
            "jobs:paused:private",
            &Value::String("1".into()),
            None,
        )
        .unwrap();
        let setup = Setup::capture().unwrap();
        // An unavailable refresh exposes the last successful snapshot. The
        // first explicit selection here still uses the captured memory store.
        std::fs::write(
            &src,
            r#"import {configure_queue, worker_status} from "std/jobs"
            assert(worker_status()["paused_queues"][0] == "host")
            unwrap(configure_queue(map {"store":"sqlite::memory:"}))
            let failed = try { configure_queue(map {"lease_seconds":1}) }
            assert(is_err(failed))
            assert(worker_status()["paused_queues"][0] == "host")
            unwrap(configure_queue(map {"store":"sqlite::memory:"}))"#,
        )
        .unwrap();
        setup.evaluate().unwrap();
        let select = format!(
            r#"import {{ configure_queue, worker_status }} from "std/jobs"
            unwrap(configure_queue(map {{ "store": {} }}))
            assert(worker_status()["paused_queues"][0] == "private")"#,
            serde_json::to_string(&alt).unwrap()
        );
        std::fs::write(&src, &select).unwrap();
        assert!(setup
            .evaluate()
            .err()
            .unwrap()
            .to_string()
            .contains("differs from the host"));
        // Inspect the fallback directly: a successful host refresh would hide the leak.
        assert_eq!(read_paused_cache(&JOB_RUNTIME.paused_queues), ["host"]);
        std::fs::write(
            &src,
            format!(
                r#"{select}
            unwrap(configure_queue(map {{ "store": "sqlite::memory:" }}))"#
            ),
        )
        .unwrap();
        setup.evaluate().unwrap();
        assert_eq!(read_paused_cache(&JOB_RUNTIME.paused_queues), ["host"]);
    });
}

#[test]
fn only_a_current_scaled_worker_can_publish_new_jobs() {
    for keep in [false, true] {
        with_temp_kv("scaled_membership", |_| {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("scale.tnt");
            std::fs::write(&src, "job Added on other { perform() { 1 } }").unwrap();
            JOB_RUNTIME.set_source_file(src.to_str().unwrap().into());
            let band = default_bands().remove(0);
            let name = band.name.clone();
            let (go, gate) = mpsc::channel();
            let (task, token) = spawn_worker_task(
                Setup::capture().unwrap(),
                band,
                Some(vec![]),
                Some(gate),
                None,
            )
            .unwrap();
            let Value::TaskHandle(id) = task else {
                unreachable!()
            };
            {
                let mut members = JOB_RUNTIME.band_worker_task_ids.lock().unwrap();
                members.insert(name.clone(), vec![id]);
                if !keep {
                    members.remove(&name);
                }
            }
            go.send(()).unwrap();
            // Publication and terminal task state are both stable. Wait for
            // either outcome before cancelling, so cancellation cannot mask it.
            let limit = std::time::Instant::now() + HANG_GUARD;
            while RUNTIME.task_is_running(id) && JOB_RUNTIME.get_job("Added").unwrap().is_none() {
                assert!(std::time::Instant::now() < limit);
                std::thread::yield_now();
            }
            token.cancel();
            while RUNTIME.task_is_running(id) {
                assert!(std::time::Instant::now() < limit);
                std::thread::yield_now();
            }
            assert_eq!(JOB_RUNTIME.get_job("Added").unwrap().is_some(), keep);
        });
    }
}
