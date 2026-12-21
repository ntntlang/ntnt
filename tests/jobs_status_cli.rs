//! Job inspection and operator commands through the real binary on persistent SQLite.
//! Due work, lag and expired claims are reported without changing any job.
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "support/bounded_output.rs"]
mod bounded_output;
#[path = "jobs_status_cli/resolution.rs"]
mod resolution;
#[path = "jobs_status_cli/summary.rs"]
mod summary;
use bounded_output::BoundedOutput;

/// Stored in a job payload; the status output must never contain it.
const CANARY: &str = "payload-canary-7f3a";

struct Store {
    _dir: tempfile::TempDir,
    app: PathBuf,
    db: PathBuf,
}

fn store() -> Store {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app.tnt");
    let db = dir.path().join("jobs.db");
    let path = serde_json::to_string(db.to_str().unwrap()).unwrap();
    let source = format!(
        r#"import {{ configure_queue }} from "std/jobs"
unwrap(configure_queue(map {{ "store": {path} }}))
job Noop on default {{
    perform() {{ 1 }}
}}
"#
    );
    std::fs::write(&app, source).unwrap();
    Store { _dir: dir, app, db }
}

// Only the writer creates the schema and the job format marker. Exercise
// inspection in a separate process, like an operator with read-only access.
fn initialize(app: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(app.parent().unwrap())
        .arg("run")
        .arg(app)
        .bounded_output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn status(app: &Path) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(app.parent().unwrap())
        .env_remove("NTNT_STRICT")
        .env("NO_COLOR", "1")
        .args(["jobs", "status"])
        .arg(app)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(!stdout.contains(CANARY), "{stdout}");
    assert!(!stderr.contains(CANARY), "{stderr}");
    stdout.lines().map(str::to_owned).collect()
}

type Row = (String, String, String, Option<i64>);

fn rows(db: &Path) -> Vec<Row> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut rows = conn
        .prepare("SELECT key, value, type, expires_at FROM _kv ORDER BY key")
        .unwrap();
    rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn put(db: &Path, key: &str, value: &str, kind: &str) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO _kv (key, value, type) VALUES (?1, ?2, ?3)",
            [key, value, kind],
        )
        .unwrap();
}

fn job(db: &Path, id: &str, fields: serde_json::Value) {
    let mut data = serde_json::json!({
        "id": id,
        "type": "Noop",
        "queue": "default",
        "attempts": 0,
        "created_at": "00000000000000000001",
        "payload": { "token": CANARY },
    });
    data.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    put(db, &format!("jobs:data:{id}"), &data.to_string(), "map");
}

/// A worker's lease and its due-index entry, as the runtime stores them.
fn lease(db: &Path, id: &str, token: &str, phase: &str, deadline_ms: i64) {
    let lease = serde_json::json!({
        "owner": "worker",
        "token": token,
        "phase": phase,
        "deadline_ms": deadline_ms,
        "pending_key": format!("jobs:pending:50:00000000000000000002:{id}"),
        "ready_status": "pending",
    });
    put(db, &format!("jobs:lease:{id}"), &lease.to_string(), "map");
    let member = format!("jobs:lease_due:{deadline_ms:020}:{id}:{token}");
    put(db, &member, id, "string");
}

fn owned(token: &str, status: &str) -> serde_json::Value {
    serde_json::json!({
        "status": status,
        "claim_token": token,
        "worker_id": "worker",
        "pending_key": "jobs:pending:50:00000000000000000002:owned",
    })
}

fn section(lines: &[String], title: &str) -> Vec<String> {
    let start = lines
        .iter()
        .position(|line| line == title)
        .unwrap_or_else(|| panic!("no {title} section in {lines:#?}"));
    lines[start + 2..]
        .iter()
        .take_while(|line| !line.is_empty())
        .cloned()
        .collect()
}

/// "Oldest due: 20437d 5h since eligible" for a job eligible in 1970.
fn assert_days_and_hours(line: &str, prefix: &str) {
    let wait = line
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(" since eligible"))
        .unwrap_or_else(|| panic!("unexpected wait line: {line}"));
    let (days, hours) = wait.split_once(' ').unwrap();
    let number = |part: &str, unit: char| {
        part.strip_suffix(unit)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    assert!(number(days, 'd') && number(hours, 'h'), "{line}");
}

#[test]
fn queue_mutations_fail_during_cli_and_worker_bootstrap() {
    let store = store();
    initialize(&store.app);
    put(&store.db, "jobs:paused:held", "1", "string");
    for (id, state) in [
        ("waiting", "pending"),
        ("dead", "dead"),
        ("done", "completed"),
    ] {
        job(&store.db, id, serde_json::json!({ "status": state }));
    }
    let source = std::fs::read_to_string(&store.app).unwrap();
    for (name, call) in [
        ("pause_queue", r#"pause_queue("mail")"#),
        (
            "resolve_job",
            r#"let decide = resolve_job
decide("waiting", unwrap(Err("argument ran")))"#,
        ),
        (
            "cancel_job",
            r#"import "std/jobs" as q
q.cancel_job(unwrap(q.job_status("missing"))["id"])"#,
        ),
        (
            "resume_queue",
            r#"let resume = resume_queue
unwrap(resume("held"))"#,
        ),
        ("cancel_job", r#"unwrap(cancel_job("waiting"))"#),
        (
            "cancel_job",
            r#"let stop = cancel_job
"waiting".stop(unwrap(Err("argument ran")))"#,
        ),
        (
            "retry_job",
            r#"let retry = retry_job
retry("dead")"#,
        ),
        (
            "delete_jobs",
            r#"delete_jobs(map { "status": "completed" })"#,
        ),
        (
            "pause_queue",
            r#"let pause = pause_queue
pause(unwrap(Err("argument ran")))"#,
        ),
    ] {
        // Stop even a broken worker before it can enter its polling loop.
        let script =
            format!("{source}\nimport {{ {name} }} from \"std/jobs\"\n{call}\nassert(false)\n");
        std::fs::write(&store.app, script).unwrap();
        for args in [&["jobs", "status"][..], &["worker"][..]] {
            let before = rows(&store.db);
            let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
                .current_dir(store.app.parent().unwrap())
                .env_remove("NTNT_STRICT")
                .env("NTNT_TYPE_MODE", "warn")
                .env_remove("NTNT_CONTROL_SOCKET")
                .env_remove("NTNT_WORKER_GROUP")
                .args(args)
                .arg(&store.app)
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&output.stderr);
            assert_eq!(rows(&store.db), before, "{args:?} replayed {name}: {error}");
            assert!(
                !output.status.success()
                    && error.contains(&format!("{name} is unavailable during queue bootstrap")),
                "{args:?}: {error}"
            );
        }
    }
}

#[test]
fn embedded_pool_reports_replay_failure_instead_of_starting_dead_workers() {
    let store = store();
    let source = std::fs::read_to_string(&store.app).unwrap();
    for entry in ["work_async", "work_jobs"] {
        let script = format!(
            r#"{source}
import {{ pause_queue, {entry} }} from "std/jobs"
unwrap(pause_queue("once"))
{entry}(map {{ "concurrency": 2 }})
print("started")"#
        );
        std::fs::write(&store.app, script).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .current_dir(store.app.parent().unwrap())
            .env_remove("NTNT_CONTROL_SOCKET")
            .env_remove("NTNT_WORKER_GROUP")
            .arg("run")
            .arg(&store.app)
            .bounded_output();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && error.contains("pause_queue is unavailable during queue bootstrap"),
            "{entry}: {error}"
        );
        assert!(!error.contains("panicked"), "{error}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("started"));
    }
}

#[test]
fn caught_selection_error_cannot_redirect_a_queue_command() {
    let store = store();
    initialize(&store.app);
    job(
        &store.db,
        "waiting",
        serde_json::json!({"status":"pending"}),
    );
    let before = rows(&store.db);
    let old = store.app.with_file_name("old.db");
    rusqlite::Connection::open(&old).unwrap().execute_batch(
        "CREATE TABLE _kv(key TEXT PRIMARY KEY,value TEXT NOT NULL,type TEXT NOT NULL,expires_at INTEGER);
         INSERT INTO _kv VALUES('jobs:pending:old','old','string',NULL);").unwrap();
    let rejected = rows(&old);
    for exit in ["return 0", "return Err(err)"] {
        std::fs::write(
            &store.app,
            format!(
                r#"import {{ configure_queue }} from "std/jobs"
unwrap(configure_queue(map {{}}))
let cfg=configure_queue(map {{"store":"old.db"}}) otherwise {{ {exit} }}"#
            ),
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .current_dir(store.app.parent().unwrap())
            .args(["jobs", "cancel"])
            .arg(&store.app)
            .arg("waiting")
            .bounded_output();
        assert!(
            !out.status.success(),
            "{exit}: cancelled in the previous queue"
        );
        assert_eq!(rows(&store.db), before);
        assert_eq!(rows(&old), rejected);
    }
}

#[test]
fn testing_capture_cannot_authorize_a_persistent_command_after_failed_setup() {
    let store = store();
    initialize(&store.app);
    job(&store.db, "keep", serde_json::json!({"status":"completed"}));
    let before = rows(&store.db);
    let source = r#"import { configure_queue } from "std/jobs"
let failed = try { configure_queue(map {"store":"redis://invalid:port", "connect_timeout_ms":500}) }
assert(is_err(failed))
let capture = try { configure_queue(map {"mode":"testing"}) }
0
"#;
    let clear = || {
        Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .current_dir(store.app.parent().unwrap())
            .args(["jobs", "clear"])
            .arg(&store.app)
            .args(["--status", "completed", "--yes"])
            .bounded_output()
    };
    std::fs::write(&store.app, source).unwrap();
    let out = clear();
    assert!(
        !out.status.success(),
        "testing mode authorized a clear of jobs.db"
    );
    assert_eq!(rows(&store.db), before);
    std::fs::write(
        &store.app,
        format!("{source}unwrap(configure_queue(map {{}}))\n"),
    )
    .unwrap();
    assert!(clear().status.success());
    assert!(!rows(&store.db).iter().any(|row| row.0 == "jobs:data:keep"));
}

#[test]
fn inspect_an_existing_queue_with_the_writers_sqlite_uri() {
    let store = store();
    let source = std::fs::read_to_string(&store.app).unwrap();
    let path = serde_json::to_string(store.db.to_str().unwrap()).unwrap();
    for mode in ["mode=rwc", "mode=rw", "%6dode=r%77c"] {
        let uri = format!(r#""sqlite:file:jobs.db?cache=private&{mode}&immutable=0""#);
        std::fs::write(&store.app, source.replace(&path, &uri)).unwrap();
        initialize(&store.app);
        let before = rows(&store.db);
        let report = status(&store.app);
        assert!(report.iter().any(|line| line.contains("Total:      0")));
        assert_eq!(
            reconciliation(&store.app, &[])["items"],
            serde_json::json!([])
        );
        assert_eq!(rows(&store.db), before);
    }
}

#[test]
fn read_commands_do_not_initialize_an_empty_job_namespace() {
    let store = store();
    let db = rusqlite::Connection::open(&store.db).unwrap();
    db.execute_batch("CREATE TABLE _kv(key TEXT PRIMARY KEY,value TEXT NOT NULL,type TEXT NOT NULL,expires_at INTEGER);
        INSERT INTO _kv VALUES('app:key','keep','string',NULL);").unwrap();
    let before = rows(&store.db);
    for command in ["status", "list", "batches", "reconciliation"] {
        let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .current_dir(store.app.parent().unwrap())
            .args(["jobs", command])
            .arg(&store.app)
            .bounded_output();
        assert!(
            out.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            rows(&store.db),
            before,
            "{command} wrote to an empty job namespace"
        );
    }
}

#[test]
fn only_a_matching_claim_can_be_cancelled_or_fenced() {
    let store = store();
    initialize(&store.app);
    let action = |verb: &str, id: &str, force: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        cmd.current_dir(store.app.parent().unwrap())
            .args(["jobs", verb])
            .arg(&store.app)
            .arg(id);
        if force {
            cmd.arg("--force");
        }
        cmd.output().unwrap()
    };
    for state in ["active", "claimed", "outcome_unknown", "unexpected"] {
        job(&store.db, state, owned("orphan", state));
        let before = rows(&store.db);
        for (verb, force) in [("retry", false), ("cancel", false), ("cancel", true)] {
            let out = action(verb, state, force);
            assert!(!out.status.success(), "{verb} {state} force={force}");
            assert_eq!(rows(&store.db), before);
        }
    }
    job(&store.db, "unstarted", owned("claim", "claimed"));
    lease(&store.db, "unstarted", "claim", "claimed", 1);
    assert!(action("cancel", "unstarted", false).status.success());
    let mut running = owned("auth", "active");
    running["dedup_key"] = "jobs:unique:run".into();
    running["batch_id"] = "batch".into();
    running["_batch_v1"] = true.into();
    job(&store.db, "run", running);
    lease(&store.db, "run", "auth", "executing", 1);
    put(&store.db, "jobs:unique:run", "v1:run", "string");
    put(
        &store.db,
        "jobs:batch:batch",
        r#"{"_batch_v1":true,"id":"batch","pending":1,"total":1,"status":"sealed"}"#,
        "map",
    );
    let db = rusqlite::Connection::open(&store.db).unwrap();
    let before = rows(&store.db);
    db.execute_batch("CREATE TRIGGER skip BEFORE DELETE ON _kv WHEN OLD.key='jobs:lease:run' BEGIN SELECT RAISE(IGNORE); END").unwrap();
    let rejected = action("cancel", "run", true);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("jobs:data:run"));
    assert_eq!(
        rows(&store.db),
        before,
        "a failed revocation must roll back"
    );
    db.execute_batch("DROP TRIGGER skip").unwrap();
    let out = action("cancel", "run", true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("outcome_unknown"));
    let after = rows(&store.db);
    let record = |key: &str| after.iter().find(|row| row.0 == key).unwrap();
    let state = |key: &str| serde_json::from_str::<serde_json::Value>(&record(key).1).unwrap();
    assert_eq!(state("jobs:data:unstarted")["status"], "cancelled");
    let stopped = state("jobs:data:run");
    assert_eq!(stopped["status"], "outcome_unknown");
    assert_eq!(stopped["claim_token"], "auth");
    assert!(stopped["force_stopped_at"].is_string());
    assert_eq!(stopped["recovery_reason"], "operator_force_stop");
    assert_eq!(record("jobs:data:run").3, None);
    assert_eq!(record("jobs:unique:run").1, "v1:run");
    assert_eq!(state("jobs:batch:batch")["pending"], 1);
    assert!(!after.iter().any(|row| row.0 == "jobs:batch:batch:done:run"));
    assert!(!after.iter().any(|row| row.0.starts_with("jobs:lease")));
    assert!(!action("cancel", "run", true).status.success());
    assert!(!action("retry", "run", false).status.success());
    assert_eq!(rows(&store.db), after);
    let unresolved = reconciliation(&store.app, &["--job-id", "run"]);
    assert_eq!(unresolved["items"][0]["reason"], "operator_force_stop");
    assert_eq!(unresolved["items"][0]["batch_id"], "batch");
    assert_eq!(rows(&store.db), after);
    let inspected = action("inspect", "run", false);
    assert!(inspected.status.success());
    assert!(String::from_utf8_lossy(&inspected.stdout).contains("operator_force_stop"));
}

#[test]
fn invalid_delete_filters_never_expand_the_scope() {
    let store = store();
    initialize(&store.app);
    job(
        &store.db,
        "done",
        serde_json::json!({"status": "completed"}),
    );
    let before = rows(&store.db);
    let source = std::fs::read_to_string(&store.app).unwrap();
    let checks = r#"
import { delete_jobs } from "std/jobs"
assert(is_err(delete_jobs(map { "status": "completed", "older_than_secs": "7d" })))
assert(is_err(delete_jobs(map { "status": "completed", "older_than_secs": -1 })))
assert(is_err(delete_jobs(map { "status": "failed" })))
assert(unwrap(delete_jobs(map { "status": "dead" })) == 0)
"#;
    std::fs::write(&store.app, source + checks).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(store.app.parent().unwrap())
        .arg("run")
        .arg(&store.app)
        .output()
        .unwrap();
    assert_eq!(rows(&store.db), before);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn clear_accepts_only_terminal_history_and_counts_actual_removals() {
    let store = store();
    initialize(&store.app);
    let clear = |state: &str, opts: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .current_dir(store.app.parent().unwrap())
            .args(["jobs", "clear"])
            .arg(&store.app)
            .args(["--status", state])
            .args(opts)
            .output()
            .unwrap()
    };
    for state in [
        "pending",
        "claimed",
        "active",
        "scheduled",
        "retrying",
        "failed",
        "outcome_unknown",
        "other",
    ] {
        job(&store.db, state, serde_json::json!({"status": state}));
        let before = rows(&store.db);
        for opts in [&["--yes"][..], &[][..]] {
            let out = clear(state, opts);
            assert!(!out.status.success(), "{state} {opts:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("terminal history"));
            assert_eq!(rows(&store.db), before);
        }
    }
    for phase in ["executing", "outcome_unknown"] {
        job(
            &store.db,
            &format!("legacy-{phase}"),
            serde_json::json!({"status":"cancelled", "execution_phase":phase}),
        );
    }
    job(
        &store.db,
        "known",
        serde_json::json!({"status":"cancelled", "execution_phase":"claimed"}),
    );
    let mut retained = rows(&store.db);
    retained.retain(|row| row.0 != "jobs:data:known");
    assert!(clear("cancelled", &["--yes"]).status.success());
    assert_eq!(
        rows(&store.db),
        retained,
        "legacy force-cancel evidence was lost"
    );
    let ready = "jobs:pending:50:00000000000000000001:pending";
    put(&store.db, ready, "pending", "string");
    // Never follow a legacy pointer into another job's readiness.
    job(
        &store.db,
        "done",
        serde_json::json!({"status":"completed", "pending_key":ready}),
    );
    job(
        &store.db,
        "unreadable-age",
        serde_json::json!({"status":"completed", "created_at":"bad"}),
    );
    job(
        &store.db,
        "skipped",
        serde_json::json!({"status":"completed"}),
    );
    job(
        &store.db,
        "owned",
        serde_json::json!({"status":"completed"}),
    );
    lease(&store.db, "owned", "claim", "executing", 1);
    rusqlite::Connection::open(&store.db).unwrap().execute_batch(
        "CREATE TRIGGER skip BEFORE DELETE ON _kv WHEN OLD.key='jobs:data:skipped' BEGIN SELECT RAISE(IGNORE); END"
    ).unwrap();
    let mut expected = rows(&store.db);
    assert!(!clear(
        "completed",
        &["--yes", "--older-than=18446744073709551615d"]
    )
    .status
    .success());
    assert_eq!(rows(&store.db), expected);
    let out = clear("completed", &["--yes", "--older-than=7d"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Cleared 1 completed"));
    expected.retain(|row| row.0 != "jobs:data:done");
    assert_eq!(rows(&store.db), expected);
    rusqlite::Connection::open(&store.db).unwrap().execute_batch(
        "DROP TRIGGER skip; CREATE TRIGGER abort BEFORE DELETE ON _kv WHEN OLD.key='jobs:data:skipped' BEGIN SELECT RAISE(ABORT, 'rejected'); END"
    ).unwrap();
    let error = clear("completed", &["--yes", "--older-than=7d"]);
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("jobs:data:skipped"));
    assert_eq!(rows(&store.db), expected);
}

#[test]
fn status_reports_due_work_lag_and_expired_claims_without_changes() {
    let store = store();
    initialize(&store.app);
    let empty = status(&store.app);
    assert_eq!(
        section(&empty, "Job Queue Status").last().unwrap(),
        "  Total:      0"
    );
    assert_eq!(
        section(&empty, "Due Work"),
        [
            "  Due now:    0",
            "  Oldest due: none",
            "  Recovery:   0 expired claims awaiting recovery",
        ]
    );

    // Eligible since 1970, created at the same time.
    let ready = "jobs:pending:50:00000000000000000001:due";
    job(
        &store.db,
        "due",
        serde_json::json!({ "status": "pending", "pending_key": ready }),
    );
    put(&store.db, ready, "due", "string");
    // Scheduled far in the future.
    let future = "99999999999999999999";
    let later = format!("jobs:pending:50:{future}:future");
    job(
        &store.db,
        "future",
        serde_json::json!({ "status": "scheduled", "scheduled_at": future, "pending_key": later }),
    );
    put(&store.db, &later, "future", "string");
    // A dead worker's claim and execution, both expired in 1970 and not yet
    // recovered, and an execution whose lease runs until 2100.
    job(&store.db, "claimed", owned("token-a", "claimed"));
    lease(&store.db, "claimed", "token-a", "claimed", 1);
    job(&store.db, "running", owned("token-b", "active"));
    lease(&store.db, "running", "token-b", "executing", 1);
    job(&store.db, "live", owned("token-c", "active"));
    lease(&store.db, "live", "token-c", "executing", 4_102_444_800_000);

    let before = rows(&store.db);
    let output = status(&store.app);
    assert_eq!(rows(&store.db), before, "jobs status changed the store");
    assert_eq!(
        section(&output, "Job Queue Status"),
        [
            "  Pending:    1",
            "  Scheduled:  1",
            "  Claimed:    1",
            "  Active:     2",
            "  Unknown:    0 (needs reconciliation)",
            "  Completed:  0",
            "  Retrying:   0",
            "  Dead:       0",
            "  Cancelled:  0",
            "  Expired:    0",
            "  ────────────────",
            "  Total:      5",
        ]
    );
    let due = section(&output, "Due Work");
    assert_eq!(due.len(), 3, "{due:#?}");
    assert_eq!(due[0], "  Due now:    1");
    assert_days_and_hours(&due[1], "  Oldest due: ");
    assert_eq!(
        due[2],
        "  Recovery:   2 expired claims awaiting recovery \
         (1 unstarted, 1 will need reconciliation)"
    );

    // Unreadable records and lease entries turn counts into lower bounds.
    put(&store.db, "jobs:data:corrupt", "{", "map");
    put(
        &store.db,
        &format!("jobs:lease_due:{:020}:broken:token", 1),
        "broken",
        "string",
    );
    put(&store.db, "jobs:lease:broken", "not a lease", "string");
    let before = rows(&store.db);
    let output = status(&store.app);
    assert_eq!(rows(&store.db), before, "jobs status changed the store");
    let counts = section(&output, "Job Queue Status");
    assert_eq!(
        counts[counts.len() - 2..],
        ["  Total:      6", "  Unreadable: 1 (in total only)"]
    );
    let due = section(&output, "Due Work");
    assert_eq!(
        due[0],
        "  Due now:    at least 1 (1 job record could not be classified)"
    );
    assert_days_and_hours(&due[1], "  Oldest due: at least ");
    assert_eq!(
        due[2],
        "  Recovery:   at least 2 expired claims awaiting recovery \
         (1 unstarted, 1 will need reconciliation; 1 lease entry unreadable)"
    );
}

fn reconciliation(app: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(app.parent().unwrap())
        .args(["jobs", "reconciliation"])
        .arg(app)
        .args(args)
        .bounded_output();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains(CANARY) && !stderr.contains(CANARY));
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn reconciliation_is_read_only_redacted_and_matches_std_jobs() {
    let store = store();
    initialize(&store.app);
    let db = &store.db;
    job(
        db,
        "stopped",
        serde_json::json!({"status":"outcome_unknown", "claim_token":CANARY,
        "execution_phase":"outcome_unknown", "error":CANARY, "dedup_key":CANARY,
        "child_admissions": CANARY, // pre-upgrade scalar option, not worker evidence
        "recovery_reason":"operator_force_stop", "force_stopped_at":"00000000001234000000",
        "attempts":2,"batch_id":"group", "worker_id":"slot-1"}),
    );
    job(
        db,
        "overrun",
        serde_json::json!({
            "status":"outcome_unknown", "claim_token":"late", "execution_phase":"outcome_unknown",
            "recovery_reason":"job_timeout", "recovered_at_ms":4567, "attempts":0
        }),
    );
    let child = uuid::Uuid::new_v4().to_string();
    let evidence = serde_json::json!([{"kind":"unconfirmed", "candidate_id":child}]);
    job(
        db,
        "parent",
        serde_json::json!({"status":"outcome_unknown", "claim_token":"parent-attempt",
        "execution_phase":"outcome_unknown", "recovery_reason":"child_admission_unconfirmed",
        "child_admissions":evidence, "recovered_at_ms":4568}),
    );
    job(
        db,
        "bad-evidence",
        serde_json::json!({"status":"outcome_unknown", "recovery_reason":"child_admission_unconfirmed",
        "child_admissions":[{"kind":"unconfirmed", "candidate_id":CANARY}]}),
    );
    job(db, "legacy", serde_json::json!({"status":"active"}));
    job(
        db,
        "missing",
        serde_json::json!({"status":"claimed","claim_token":"token-2"}),
    );
    job(
        db,
        "owned",
        serde_json::json!({"status":"active","claim_token":"t","worker_id":"worker"}),
    );
    // Even when due, lease recovery is the worker's decision, not inspection's.
    lease(db, "owned", "t", "executing", 1);
    job(
        db,
        "mismatch",
        serde_json::json!({"status":"claimed","claim_token":"wrong"}),
    );
    lease(db, "mismatch", "current", "claimed", 1);
    job(
        db,
        "bad",
        serde_json::json!({"id":"alias","status":"outcome_unknown"}),
    );
    job(db, "done", serde_json::json!({"status":"completed"}));
    put(db, "jobs:data:invalid", CANARY, "string");
    let before = rows(db);
    let mut page = reconciliation(&store.app, &[]);
    assert_eq!(page["schema_version"], 1);
    assert_eq!(page["unreadable"], 4);
    assert_eq!(page["next_cursor"], serde_json::Value::Null);
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    let item = |id: &str| items.iter().find(|v| v["id"] == id).unwrap();
    assert_eq!(item("parent")["reason"], "child_admission_unconfirmed");
    assert_eq!(item("parent")["child_admissions"], evidence);
    assert_eq!(item("overrun")["reason"], "job_timeout");
    assert_eq!(item("overrun")["unknown_since_ms"], 4567);
    let stopped = item("stopped");
    assert_eq!(stopped["source"], "stored");
    assert_eq!(stopped["reason"], "operator_force_stop");
    assert!(stopped.get("child_admissions").is_none());
    assert_eq!(stopped["unknown_since_ms"], 1234);
    assert_eq!(
        stopped["age_ms"].as_i64().unwrap(),
        page["sampled_at_ms"].as_i64().unwrap() - 1234
    );
    assert_eq!(stopped["batch_id"], "group");
    assert_eq!(stopped["recorded_failures"], 2);
    assert!(stopped["attempt_id"].is_string());
    assert_eq!(item("legacy")["reason"], "legacy_active_without_lease");
    assert!(item("legacy")["attempt_id"].is_null());
    assert!(item("legacy")["age_ms"].is_null());
    assert_eq!(item("missing")["reason"], "missing_lease");
    for row in items {
        assert_eq!(row["status"], "outcome_unknown");
        assert_eq!(row["next_action"], "verify_external_effects");
        assert_eq!(row["can_replay"], false);
        // A split-counter legacy batch has no reliable membership proof.
        let supported = row["id"] != "stopped";
        assert_eq!(row["can_resolve"], supported);
        assert_eq!(row["observation_id"].is_string(), supported);
    }
    let single = reconciliation(&store.app, &["--job-id", "stopped"]);
    assert_eq!(single["items"].as_array().unwrap().len(), 1);
    assert_eq!(single["items"][0]["attempt_id"], stopped["attempt_id"]);
    let src = std::fs::read_to_string(&store.app).unwrap();
    let script = store.app.with_file_name("agent.tnt");
    std::fs::write(
        &script,
        format!(
            r#"import {{ job_reconciliation }} from "std/jobs"
import {{ stringify }} from "std/json"
{src}
assert(is_err(job_reconciliation(map {{ "unknown_option": "no" }})))
assert(is_err(job_reconciliation(map {{ "queue": 123 }})))
assert(is_err(job_reconciliation(map {{ "job_id": "done" }})))
assert(is_err(job_reconciliation(map {{ "job_id": "bad" }})))
assert(is_err(job_reconciliation(map {{ "cursor": "s:4:1" }})))
let entry = unwrap(job_reconciliation(map {{ "job_id": "stopped", "queue": "default" }}))
assert(entry["items"][0]["reason"] == "operator_force_stop")
assert(is_none(entry["next_cursor"]))
assert(is_none(entry["items"][0]["last_failed_at_ms"]))
print(stringify(unwrap(job_reconciliation())))
"#
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .env("NTNT_TYPE_MODE", "strict")
        .arg("run")
        .arg(script)
        .bounded_output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut native: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for p in [&mut native, &mut page] {
        p.as_object_mut().unwrap().remove("sampled_at_ms");
        for row in p["items"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("age_ms");
        }
    }
    assert_eq!(native, page);
    assert_eq!(rows(db), before);
}

#[test]
fn child_evidence_must_match_reason_and_never_expose_the_claim_token() {
    let store = store();
    initialize(&store.app);
    let child = uuid::Uuid::new_v4().to_string();
    let token = uuid::Uuid::new_v4().to_string();
    for (id, reason, record) in [
        (
            "wrong-kind",
            "on_failure_child_seal_unconfirmed",
            serde_json::json!({"kind":"partial","failed_index":1,"created_ids":[child]}),
        ),
        (
            "token",
            "child_admission_unconfirmed",
            serde_json::json!({"kind":"unconfirmed","candidate_id":token}),
        ),
        (
            "nested-token",
            "child_admission_partial",
            serde_json::json!({"kind":"partial","failed_index":2,"created_ids":[child,token]}),
        ),
    ] {
        job(
            &store.db,
            id,
            serde_json::json!({"status":"outcome_unknown","claim_token":token,"recovery_reason":reason,"child_admissions":[record]}),
        );
    }
    let page = reconciliation(&store.app, &[]);
    assert!(
        !page.to_string().contains(&token),
        "a claim token was projected"
    );
    assert_eq!(page["unreadable"], 3);
    assert!(page["items"].as_array().unwrap().is_empty());
}

#[test]
fn reconciliation_continues_after_empty_pages_and_rejects_invalid_queries() {
    let store = store();
    initialize(&store.app);
    for n in 0..130 {
        job(
            &store.db,
            &format!("done-{n}"),
            serde_json::json!({"status":"completed"}),
        );
    }
    job(
        &store.db,
        "last",
        serde_json::json!({"status":"outcome_unknown","recovery_reason":"execution_lease_expired","recovered_at_ms":4321,"queue":"mail"}),
    );
    let before = rows(&store.db);
    let mut p = reconciliation(&store.app, &["--queue", "mail"]);
    assert_eq!(p["items"], serde_json::json!([]));
    assert!(p["next_cursor"].is_string());
    let mut found = vec![];
    for _ in 0..4 {
        let Some(cursor) = p["next_cursor"].as_str() else {
            break;
        };
        p = reconciliation(&store.app, &["--queue", "mail", "--cursor", cursor]);
        found.extend(p["items"].as_array().unwrap().clone());
    }
    assert!(p["next_cursor"].is_null());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["id"], "last");
    assert_eq!(found[0]["unknown_since_ms"], 4321);
    for args in [
        vec!["--cursor", "bogus"],
        vec!["--job-id", "absent"],
        vec!["--job-id", "done-1"],
        vec!["--job-id", "last", "--cursor", "1"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["jobs", "reconciliation"])
            .arg(&store.app)
            .args(args)
            .bounded_output();
        assert!(!out.status.success() && out.stdout.is_empty());
    }
    assert_eq!(rows(&store.db), before);
}

#[test]
fn reconciliation_distinguishes_legacy_force_stops_from_known_cancellations() {
    let store = store();
    initialize(&store.app);
    for phase in ["executing", "outcome_unknown", "claimed", "unexpected"] {
        job(
            &store.db,
            phase,
            serde_json::json!({"status":"cancelled","execution_phase":phase}),
        );
    }
    job(
        &store.db,
        "pending-cancel",
        serde_json::json!({"status":"cancelled"}),
    );
    let before = rows(&store.db);
    let page = reconciliation(&store.app, &[]);
    let rows_seen = page["items"].as_array().unwrap();
    assert_eq!(rows_seen.len(), 2);
    assert_eq!(page["unreadable"], 1);
    for row in rows_seen {
        assert!(matches!(
            row["id"].as_str(),
            Some("executing" | "outcome_unknown")
        ));
        assert_eq!(row["stored_status"], "cancelled");
        assert_eq!(row["reason"], "legacy_force_cancel");
        assert_eq!(row["source"], "projected");
        assert!(row["unknown_since_ms"].is_null());
    }
    assert_eq!(before, rows(&store.db));
}

#[test]
fn reconciliation_isolates_bad_sqlite_fields_and_filters_before_lease_errors() {
    let store = store();
    initialize(&store.app);
    job(
        &store.db,
        "keep",
        serde_json::json!({"status":"outcome_unknown","recovery_reason":CANARY}),
    );
    job(
        &store.db,
        "other",
        serde_json::json!({"status":"active","queue":"other"}),
    );
    let db = rusqlite::Connection::open(&store.db).unwrap();
    db.execute_batch("INSERT INTO _kv(key,value,type) VALUES ('jobs:data:blob',x'ff','map'), ('jobs:lease:other',x'fe','map')").unwrap();
    job(
        &store.db,
        "other-bad-id",
        serde_json::json!({"queue":"other", "status":"active", "id":"wrong"}),
    );
    let page = reconciliation(&store.app, &[]);
    assert_eq!(page["unreadable"], 3);
    assert_eq!(page["items"][0]["id"], "keep");
    assert_eq!(page["items"][0]["reason"], "unknown");
    assert_eq!(
        reconciliation(&store.app, &["--queue", "default"])["unreadable"],
        1
    );
}

#[test]
fn reconciliation_does_not_create_a_missing_sqlite_queue() {
    let store = store();
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(store.app.parent().unwrap())
        .args(["jobs", "reconciliation"])
        .arg(&store.app)
        .bounded_output();
    assert!(
        !store.db.exists(),
        "inspection created the configured queue"
    );
    assert!(!out.status.success() && out.stdout.is_empty());

    let direct = store.app.with_file_name("direct.tnt");
    std::fs::write(
        &direct,
        "import { job_reconciliation } from \"std/jobs\"\nassert(is_err(job_reconciliation()))\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(store.app.parent().unwrap())
        .arg("run")
        .arg(&direct)
        .bounded_output();
    assert!(
        !store.db.exists(),
        "native inspection created the default queue"
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn reconciliation_opens_existing_sqlite_without_schema_setup() {
    let store = store();
    let conn = rusqlite::Connection::open(&store.db).unwrap();
    conn.execute_batch("CREATE TABLE _kv(key TEXT PRIMARY KEY,value TEXT NOT NULL,type TEXT NOT NULL, expires_at INTEGER);
    INSERT INTO _kv(key,value,type,expires_at) VALUES('jobs:format','ntnt-jobs-v1','string',NULL),('jobs:data:expired','{}','map',1)").unwrap();
    job(
        &store.db,
        "kept",
        serde_json::json!({"status":"outcome_unknown"}),
    );
    let version = || {
        conn.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = (version(), rows(&store.db));
    let page = reconciliation(&store.app, &[]);
    assert_eq!(page["items"][0]["id"], "kept");
    assert_eq!(page["unreadable"], 0);
    assert_eq!(before, (version(), rows(&store.db)));
}

#[test]
fn reconciliation_never_substitutes_the_default_store_for_test_capture() {
    let store = store();
    initialize(&store.app);
    job(
        &store.db,
        "private-real-job",
        serde_json::json!({"status":"outcome_unknown"}),
    );
    let script = store.app.with_file_name("testing.tnt");
    let config = r#"import { configure_queue, job_reconciliation } from "std/jobs"
unwrap(configure_queue(map {"mode":"testing"}))
"#;
    std::fs::write(&script, config).unwrap();
    let cli = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(store.app.parent().unwrap())
        .args(["jobs", "reconciliation"])
        .arg(&script)
        .bounded_output();
    assert!(
        !cli.status.success() && cli.stdout.is_empty(),
        "CLI inspected a different queue"
    );
    std::fs::write(
        &script,
        format!("{config}assert(is_err(job_reconciliation()))\n"),
    )
    .unwrap();
    let native = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(store.app.parent().unwrap())
        .arg("run")
        .arg(&script)
        .bounded_output();
    assert!(
        native.status.success(),
        "native API inspected a different queue"
    );
}
