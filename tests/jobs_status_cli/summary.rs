use super::*;
use serde_json::{json, Value};
use std::process::Output;

fn command(app: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ntnt"));
    cmd.current_dir(app.parent().unwrap())
        .env_remove("NTNT_STRICT")
        .env("NTNT_TYPE_MODE", "strict");
    cmd
}
fn summary(app: &Path) -> Output {
    command(app)
        .args(["jobs", "status"])
        .arg(app)
        .arg("--json")
        .bounded_output()
}
fn report(out: Output) -> Value {
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(CANARY));
    }
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
fn exact(n: u64) -> Value {
    json!({"quality":"exact","value":n})
}
fn unknown() -> Value {
    json!({"quality":"unknown","value":null})
}

#[test]
fn shared_status_matches_native_and_distinguishes_claims_from_unknowns() {
    let store = store();
    initialize(&store.app);
    put(&store.db, "jobs:data:old:__type", "map", "string");
    let empty = report(summary(&store.app));
    assert_eq!(empty["schema_version"], 1);
    assert_eq!(empty["scope"], "shared_queue");
    assert_eq!(empty["complete"], true);
    assert_eq!(empty["counts"]["total"], 0);
    assert_eq!(empty["due"]["now"], exact(0));
    assert_eq!(
        empty["due"]["oldest_wait_ms"],
        json!({"quality":"exact","value":null})
    );
    assert_eq!(empty["recovery"]["expired"], exact(0));
    let db = &store.db;
    job(db, "claimed", owned("a", "claimed"));
    lease(db, "claimed", "a", "claimed", 1);
    job(db, "running", owned(CANARY, "active"));
    lease(db, "running", CANARY, "executing", 1);
    job(db, "lost", json!({"status":"active"}));
    job(
        db,
        "legacy",
        json!({"status":"cancelled","execution_phase":"executing"}),
    );
    job(
        db,
        "uncertain",
        json!({"status":"outcome_unknown","error":CANARY}),
    );
    job(db, "resolved", json!({"status":"resolved_non_success"}));
    job(db, "done", json!({"status":"completed"}));
    let ready = "jobs:pending:50:00000000001000000000:retry";
    job(db, "retry", json!({"status":"failed","pending_key":ready}));
    put(db, ready, "retry", "string");
    put(db, "jobs:resolution:resolved", CANARY, "string");
    let before = rows(db);
    let mut cli = report(summary(&store.app));
    assert_eq!(before, rows(db));
    assert_eq!(cli["complete"], true);
    assert_eq!(cli["counts"]["total"], 8);
    for (state, n) in [
        ("claimed", 1),
        ("active", 1),
        ("outcome_unknown", 3),
        ("resolved_non_success", 1),
        ("cancelled", 0),
        ("failed", 1),
        ("completed", 1),
    ] {
        assert_eq!(cli["counts"][state], exact(n), "{state}");
    }
    assert_eq!(cli["recovery"]["expired"], exact(2));
    for phase in ["unstarted", "executing"] {
        assert_eq!(cli["recovery"][phase], exact(1));
    }
    assert_eq!(cli["due"]["now"], exact(1));
    let script = store.app.with_file_name("agent.tnt");
    std::fs::write(
        &script,
        format!(
            r#"import {{ jobs_status }} from "std/jobs"
import {{ stringify }} from "std/json"
{}
let report=unwrap(jobs_status())
assert(report["counts"]["outcome_unknown"]["value"] == 3)
print(stringify(report))
"#,
            std::fs::read_to_string(&store.app).unwrap()
        ),
    )
    .unwrap();
    let mut native = report(command(&script).arg("run").arg(&script).bounded_output());
    for sample in [&mut cli, &mut native] {
        let at = sample
            .as_object_mut()
            .unwrap()
            .remove("sampled_at_ms")
            .unwrap()
            .as_u64()
            .unwrap();
        assert_eq!(
            sample["due"]
                .as_object_mut()
                .unwrap()
                .remove("oldest_wait_ms")
                .unwrap(),
            exact(at - 1000)
        );
    }
    assert_eq!(cli, native);
    assert!(status(&store.app)
        .iter()
        .any(|s| s.contains("Unknown:    3")));
}

#[test]
fn shared_status_does_not_invent_zero_or_hide_a_failed_index() {
    let store = store();
    initialize(&store.app);
    let db = &store.db;
    job(db, "bad", json!({"status":CANARY}));
    job(db, "alias", json!({"id":"another","status":"dead"}));
    job(db, "mismatch", owned("wrong", "active"));
    lease(db, "mismatch", "current", "executing", 1);
    job(db, "done", json!({"status":"completed"}));
    put(
        db,
        "jobs:lease_due:00000000000000000001:broken:t",
        "broken",
        "string",
    );
    put(db, "jobs:lease:broken", CANARY, "string");
    let r = report(summary(&store.app));
    assert_eq!(r["complete"], false);
    assert_eq!(r["counts"]["unreadable"], 3);
    assert_eq!(
        r["counts"]["completed"],
        json!({"quality":"lower_bound","value":1})
    );
    assert_eq!(r["counts"]["pending"], unknown());
    assert_eq!(r["due"]["unclassified"], 3);
    assert_eq!(r["due"]["now"], unknown());
    assert_eq!(r["due"]["oldest_wait_ms"], unknown());
    assert_eq!(r["recovery"]["expired"], unknown());
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "UPDATE _kv SET value=x'ff' WHERE key LIKE 'jobs:lease_due:%'",
        [],
    )
    .unwrap();
    let r = report(summary(&store.app));
    assert_eq!(r["counts"]["total"], 4);
    for field in ["expired", "unstarted", "executing"] {
        assert_eq!(
            r["recovery"][field],
            json!({"quality":"unavailable","value":null})
        );
    }
    assert!(r["recovery"]["truncated"].is_null() && r["recovery"]["unreadable"].is_null());
}

#[test]
fn default_status_rejects_old_queue_without_reporting_an_empty_store() {
    let store = store();
    std::fs::write(&store.app, "import { jobs_status } from \"std/jobs\"\n").unwrap();
    let db = rusqlite::Connection::open(&store.db).unwrap();
    db.execute_batch("CREATE TABLE _kv(key TEXT PRIMARY KEY,value TEXT NOT NULL,type TEXT NOT NULL,expires_at INTEGER);
        INSERT INTO _kv VALUES('jobs:pending:old','old','string',NULL);").unwrap();
    let before = rows(&store.db);
    let out = summary(&store.app);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("incompatible job store"));
    assert_eq!(rows(&store.db), before);
}

#[test]
fn failed_configuration_cannot_fall_back_to_an_existing_default_queue() {
    let store = store();
    initialize(&store.app);
    job(&store.db, "other", json!({"status":"pending"}));
    let before = rows(&store.db);
    for exit in ["return Err(err)", "return 0"] {
        std::fs::write(
            &store.app,
            format!(
                r#"import {{ configure_queue }} from "std/jobs"
let cfg = configure_queue(map {{"store":"missing.db"}}) otherwise {{ {exit} }}
"#
            ),
        )
        .unwrap();
        let out = summary(&store.app);
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{exit} selected another store"
        );
    }
    // Reject caught failures before the native handler is entered, including
    // through aliases and after a previous successful selection.
    for expression in [
        r#"select_store(map {"store":"other.db"}, 0)"#,
        r#"select_store(unwrap(Err("no config")))"#,
    ] {
        std::fs::write(
            &store.app,
            format!(
                r#"import {{ configure_queue }} from "std/jobs"
unwrap(configure_queue(map {{}}))
let select_store = configure_queue
let cfg = {expression} otherwise {{ return 0 }}
"#
            ),
        )
        .unwrap();
        let out = summary(&store.app);
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{expression} used the prior queue"
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("app.tnt"));
    }
    // Even a successfully opened reader must not override a failed setup.
    std::fs::write(
        &store.app,
        r#"import { configure_queue } from "std/jobs"
unwrap(configure_queue(map {}))
return Err("configuration incomplete")
"#,
    )
    .unwrap();
    let out = summary(&store.app);
    assert!(!out.status.success() && out.stdout.is_empty());
    let text = command(&store.app)
        .args(["jobs", "status"])
        .arg(&store.app)
        .bounded_output();
    assert!(!text.status.success() && String::from_utf8_lossy(&text.stderr).contains("app.tnt"));
    assert_eq!(rows(&store.db), before);
    assert!(!store.app.with_file_name("missing.db").exists());
}

#[test]
fn failed_outer_queue_selection_does_not_accept_the_inner_store() {
    let store = store();
    initialize(&store.app);
    job(&store.db, "original", json!({"status": "pending"}));
    let other = store.app.with_file_name("other.db");
    std::fs::write(
        &store.app,
        r#"import { configure_queue } from "std/jobs"
unwrap(configure_queue(map {"store":"other.db"}))"#,
    )
    .unwrap();
    initialize(&store.app);
    job(&other, "one", json!({"status": "pending"}));
    job(&other, "two", json!({"status": "pending"}));
    let original_rows = rows(&store.db);
    let other_rows = rows(&other);
    for (binding, selector, rejects) in [
        ("let select = configure_queue", "select(settings())", true),
        ("", "jobs.configure_queue(settings())", true),
        (
            "let select = configure_queue",
            "map {}.select(settings())",
            true,
        ),
        ("let select = configure_queue", "settings().select()", true),
        (
            "let mut select = fn(x) { x }\nfn rebind() { select = configure_queue; 0 }",
            "map {}.select(rebind(), settings())",
            true,
        ),
        (
            "let mut select = configure_queue\nfn rebind() { select = fn(x) { x }; 0 }",
            "map {}.select(rebind(), settings())",
            false,
        ),
        ("let select = fn(x) { x }", "settings().select()", false),
    ] {
        let source = format!(
            r#"
import {{ configure_queue }} from "std/jobs"
import "std/jobs" as jobs
unwrap(configure_queue(map {{}}))
{binding}
let mut visited = false
fn settings() {{
    unwrap(configure_queue(map {{"store":"other.db"}}))
    visited = true
    unwrap(Err("could not compute settings"))
}}
let caught = try {{ {selector} }}
assert(is_err(caught))
assert(visited)
0
"#
        );
        std::fs::write(&store.app, &source).unwrap();
        let out = summary(&store.app);
        if rejects {
            assert!(
                !out.status.success() && out.stdout.is_empty(),
                "{selector}: returned the inner queue: {}",
                String::from_utf8_lossy(&out.stdout),
            );
        } else {
            // An unrelated call failing after a successful selection does not
            // roll it back; method lookup uses the binding current at failure.
            assert_eq!(report(out)["counts"]["total"], 2, "{selector}");
        }
        // Verify the input itself is valid and that an intentional selection
        // after the caught error restores the original queue.
        std::fs::write(&store.app, source + "unwrap(map {}.configure_queue())\n").unwrap();
        assert_eq!(
            report(summary(&store.app))["counts"]["total"],
            1,
            "{selector}"
        );
        assert_eq!(rows(&store.db), original_rows);
        assert_eq!(rows(&other), other_rows);
    }
}

#[test]
fn jobs_status_never_treats_filter_arguments_as_a_global_read() {
    let store = store();
    initialize(&store.app);
    let script = store.app.with_file_name("filter.tnt");
    std::fs::write(
        &script,
        r#"import { jobs_status } from "std/jobs"
assert(is_err(jobs_status(map {"queue":"mail"})))
"#,
    )
    .unwrap();
    let out = command(&script)
        .env("NTNT_TYPE_MODE", "warn")
        .arg("run")
        .arg(&script)
        .bounded_output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn shared_status_never_creates_or_repairs_a_store_or_reads_test_capture() {
    let store = store();
    let out = summary(&store.app);
    assert!(!out.status.success() && out.stdout.is_empty() && !store.db.exists());
    let broken = store.app.with_file_name("broken.tnt");
    std::fs::write(&broken, format!(r#"unwrap(Err("{CANARY}"))"#)).unwrap();
    let failure = summary(&broken);
    assert!(!failure.status.success() && failure.stdout.is_empty());
    let error = String::from_utf8_lossy(&failure.stderr);
    assert!(error.contains("broken.tnt") && !error.contains(CANARY));
    let script = store.app.with_file_name("reader.tnt");
    std::fs::write(
        &script,
        r#"import { configure_queue, jobs_status } from "std/jobs"
assert(is_err(jobs_status()))
unwrap(configure_queue(map {"mode":"testing"}))
assert(is_err(jobs_status()))
"#,
    )
    .unwrap();
    let out = command(&script).arg("run").arg(&script).bounded_output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!store.db.exists());
    std::fs::write(
        &script,
        r#"import { configure_queue, jobs_status } from "std/jobs"
unwrap(configure_queue(map {"store":"sqlite::memory:"}))
let s = unwrap(jobs_status())
assert(s["complete"])
assert(is_none(s["due"]["oldest_wait_ms"]["value"]))
assert(s["due"]["now"]["value"] == 0)
"#,
    )
    .unwrap();
    let out = command(&script).arg("run").arg(&script).bounded_output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let conn = rusqlite::Connection::open(&store.db).unwrap();
    conn.execute_batch("CREATE TABLE _kv(key TEXT PRIMARY KEY,value TEXT NOT NULL,type TEXT NOT NULL,expires_at INTEGER);
    INSERT INTO _kv VALUES('jobs:format','ntnt-jobs-v1','string',NULL),('jobs:data:expired','{}','map',1);").unwrap();
    job(&store.db, "owned", owned("t", "claimed"));
    lease(&store.db, "owned", "t", "claimed", 1);
    let before = rows(&store.db);
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let r = report(summary(&store.app));
    conn.execute_batch("ROLLBACK").unwrap();
    assert_eq!(r["counts"]["total"], 1);
    assert_eq!(r["counts"]["claimed"], exact(1));
    assert_eq!(rows(&store.db), before);
}
