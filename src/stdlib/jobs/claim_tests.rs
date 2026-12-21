//! Two real worker processes share a queue but not a keeper, clock or interpreter.
use super::*;
use crate::system_fixture::{Fixture, HANG_GUARD};
use std::cell::Cell;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

const WORKER: &str = "NTNT_TEST_CLAIM_WORKER";
const APP: &str = r#"
import { append_file } from "std/fs"
import { get_env } from "std/env"
job Once on default (retry: 0, concurrency: 1) {
    perform() { unwrap(append_file("effect.txt", unwrap(get_env("NTNT_TEST_CLAIM_WORKER")) + "\n")) }
}
"#;

thread_local! {
    pub(super) static AFTER_CLAIM: Cell<Option<fn()>> = const { Cell::new(None) };
    pub(super) static AFTER_STARTED: Cell<Option<fn(&str)>> = const { Cell::new(None) };
    pub(super) static RATE_TIME: Cell<Option<i64>> = const { Cell::new(None) };
    pub(super) static ACTIVATION: Cell<Option<bool>> = const { Cell::new(None) };
}

pub(super) fn before_activation(scope: &leases::Scope) {
    if let Some(gate) = AFTER_CLAIM.get() {
        gate();
        assert!(!scope.cancel.is_cancelled());
    }
}

// Stop on the next loop iteration, after the normal handling of this result.
pub(super) fn observe_activation(result: &Result<bool>) {
    if AFTER_CLAIM.take().is_some() {
        ACTIVATION.set(Some(*result.as_ref().expect("activation storage error")));
    }
}

fn hold_claim() {
    // The claim has committed, and the activation transaction has not begun.
    std::fs::write("claimed", b"1").unwrap();
    let mut release = [0];
    std::io::stdin().read_exact(&mut release).unwrap();
    assert_eq!(release, [1]);
}

fn worker(role: &str) {
    let first = role == "first";
    assert!(first || role == "replacement");
    let source = std::env::current_dir().unwrap().join("job.tnt");
    assert_eq!(std::fs::read_to_string(&source).unwrap(), APP);
    JOB_RUNTIME.set_source_file(source.to_str().unwrap().into());
    *JOB_RUNTIME.kv_url.lock().unwrap() = "jobs.db".into();
    *JOB_RUNTIME.lease_policy.write().unwrap() = leases::Policy {
        duration_ms: 10_000,
    };
    let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
    // The replacement starts at the exact expiry of the original claim.
    kv::set_sqlite_test_time(&handle, if first { 100 } else { 110 });
    if first {
        drop(create_job_interpreter(JOB_RUNTIME.get_source_file().as_deref()).unwrap());
        let created =
            enqueue_internal("Once", Value::Map(HashMap::new()), &timestamp_key(), None).unwrap();
        assert!(matches!(created, EnqueueResult::Created(_)));
    }
    AFTER_CLAIM.set(Some(if first { hold_claim } else { || {} }));
    worker_loop(
        extract_kv_handle_info(&handle).unwrap(),
        BandConfig {
            name: role.into(),
            min_priority: 0,
            max_priority: 99,
            concurrency: 1,
            poll_interval_ms: 10,
        },
        None,
    );
    assert_eq!(
        ACTIVATION.take(),
        Some(!first),
        "wrong activation result for {role}"
    );
    assert!(!is_current_task_cancelled());
}

#[test]
fn resumed_stale_process_cannot_execute_recovered_claim() {
    if let Ok(role) = std::env::var(WORKER) {
        return worker(&role);
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("job.tnt"), APP).unwrap();
    let start = |role: &str| {
        Fixture::start_with_command("", &[(WORKER, role)], |_| {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.current_dir(root).stdin(Stdio::piped()).args([
                "--exact",
                "stdlib::jobs::claim_tests::resumed_stale_process_cannot_execute_recovered_claim",
                "--nocapture",
            ]);
            cmd
        })
    };
    let mut first = start("first");
    let limit = Instant::now() + HANG_GUARD;
    while !root.join("claimed").try_exists().unwrap() {
        assert!(
            first.child.try_wait().unwrap().is_none() && Instant::now() < limit,
            "worker did not reach the gate: {} {}",
            first.stdout(),
            first.stderr()
        );
        std::thread::yield_now();
    }
    let db = rusqlite::Connection::open(root.join("jobs.db")).unwrap();
    let record = || -> serde_json::Value {
        let raw: String = db
            .query_row(
                "SELECT value FROM _kv WHERE key GLOB 'jobs:data:*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    };
    let claimed = record();
    assert_eq!(claimed["status"], "claimed");
    assert_eq!(claimed["lease_expires_at_ms"], 110_000);
    let effect = root.join("effect.txt");
    assert!(!effect.try_exists().unwrap());

    let mut replacement = start("replacement");
    assert!(
        replacement.wait().success(),
        "{} {}",
        replacement.stdout(),
        replacement.stderr()
    );
    let completed = record();
    assert_eq!(completed["status"], "completed");
    assert_ne!(
        completed["claim_token"].as_str().unwrap(),
        claimed["claim_token"].as_str().unwrap()
    );
    assert_eq!(std::fs::read_to_string(&effect).unwrap(), "replacement\n");

    first.child.stdin.take().unwrap().write_all(&[1]).unwrap();
    assert!(
        first.wait().success(),
        "{} {}",
        first.stdout(),
        first.stderr()
    );

    assert_eq!(std::fs::read_to_string(&effect).unwrap(), "replacement\n");
    assert_eq!(
        record(),
        completed,
        "stale worker changed the winning record"
    );
    let remaining: i64 = db
        .query_row(
            "SELECT count(*) FROM _kv WHERE key GLOB 'jobs:lease:*' OR key GLOB 'jobs:pending:*'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0, "completed job still leased or runnable");
}
