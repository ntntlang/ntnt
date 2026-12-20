use super::*;
use serde_json::{json, Value};
use std::process::Output;

fn cli(store: &Store, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(store.app.parent().unwrap())
        .args(["jobs", args[0]])
        .arg(&store.app)
        .args(&args[1..])
        .bounded_output()
}
fn ok(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains(CANARY));
    serde_json::from_slice(&out.stdout).unwrap()
}
fn decide(store: &Store, id: &str, obs: &str, outcome: &str) -> Output {
    cli(
        store,
        &[
            "resolve",
            id,
            "--observation-id",
            obs,
            "--outcome",
            outcome,
            "--actor",
            "ops:7",
            "--reason",
            "provider verified",
            "--evidence-ref",
            "case-8",
        ],
    )
}
fn inspect(store: &Store, id: &str) -> Value {
    reconciliation(&store.app, &["--job-id", id])["items"][0].clone()
}
fn data(store: &Store, id: &str) -> Value {
    let raw: String = rusqlite::Connection::open(&store.db)
        .unwrap()
        .query_row(
            "SELECT value FROM _kv WHERE key=?",
            [format!("jobs:data:{id}")],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}
fn unknown(store: &Store, id: &str) {
    job(
        &store.db,
        id,
        json!({"status":"outcome_unknown","execution_phase":"outcome_unknown","recovery_reason":"execution_lease_expired","claim_token":"original","dedup_key":format!("jobs:unique:{id}")}),
    );
    put(
        &store.db,
        &format!("jobs:unique:{id}"),
        &format!("v1:{id}"),
        "string",
    );
}

#[test]
fn resolution_success_receipt_survives_clear_and_refuses_replay() {
    let store = store();
    initialize(&store.app);
    unknown(&store, "x");
    let conn = rusqlite::Connection::open(&store.db).unwrap();
    conn.execute(
        "UPDATE _kv SET expires_at=4102444800 WHERE key='jobs:unique:x'",
        [],
    )
    .unwrap();
    let view = inspect(&store, "x");
    assert_eq!(view["can_resolve"], true);
    let obs = view["observation_id"].as_str().unwrap();
    let receipt = ok(decide(&store, "x", obs, "success"));
    assert_eq!(receipt["job_id"], "x");
    assert_eq!(receipt["outcome"], "success");
    assert_eq!(receipt["actor"], "ops:7");
    assert_eq!(receipt["reason"], "provider verified");
    assert_eq!(receipt["evidence_ref"], "case-8");
    assert_eq!(receipt["attempt_id"], view["attempt_id"]);
    assert!(receipt["decision_id"].is_string());
    let state = data(&store, "x");
    assert_eq!(state["status"], "completed");
    assert!(!state.to_string().contains("provider verified"));
    assert!(!cli(&store, &["retry", "x"]).status.success());
    assert!(cli(&store, &["clear", "--status=completed", "--yes"])
        .status
        .success());
    let saved = rows(&store.db);
    assert!(!saved.iter().any(|r| r.0.starts_with("jobs:data:")));
    assert!(saved
        .iter()
        .any(|r| r.0 == "jobs:unique:x" && r.3 == Some(4102444800)));
    assert_eq!(ok(cli(&store, &["resolution", "x"])), receipt);
    assert_eq!(ok(decide(&store, "x", obs, "success")), receipt);
    assert!(!decide(&store, "x", obs, "non_success").status.success());
    assert_eq!(saved, rows(&store.db));
    conn.execute(
        "UPDATE _kv SET expires_at=1 WHERE key='jobs:resolution:x'",
        [],
    )
    .unwrap();
    let missing = cli(&store, &["resolution", "x"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("job 'x'"));
    assert!(!decide(&store, "x", obs, "success").status.success());
    assert!(!rows(&store.db)
        .iter()
        .any(|r| r.0.starts_with("jobs:pending:")));
}

#[test]
fn resolution_requires_unchanged_state_and_no_lease() {
    let store = store();
    initialize(&store.app);
    unknown(&store, "x");
    let row = inspect(&store, "x");
    let obs = row["observation_id"].as_str().unwrap();
    let db = rusqlite::Connection::open(&store.db).unwrap();
    db.execute(
        "UPDATE _kv SET value=json_set(value,'$.attempts',2) WHERE key='jobs:data:x'",
        [],
    )
    .unwrap();
    let fresh = inspect(&store, "x");
    assert_eq!(fresh["attempt_id"], row["attempt_id"]);
    assert_ne!(fresh["observation_id"], row["observation_id"]);
    let before = rows(&store.db);
    let stale = decide(&store, "x", obs, "success");
    assert!(!stale.status.success());
    let message = String::from_utf8_lossy(&stale.stderr);
    assert!(message.contains("job 'x'") && !message.contains(CANARY));
    assert_eq!(before, rows(&store.db));
    lease(&store.db, "x", "another", "executing", 1);
    let before = rows(&store.db);
    assert!(!decide(
        &store,
        "x",
        fresh["observation_id"].as_str().unwrap(),
        "non_success"
    )
    .status
    .success());
    assert_eq!(before, rows(&store.db));
    job(
        &store.db,
        "old",
        json!({"status":"active","batch_id":"split"}),
    );
    let legacy = inspect(&store, "old");
    assert_eq!(legacy["can_resolve"], false);
    assert!(legacy["observation_id"].is_null());
}

#[test]
fn resolve_rejects_testing_configuration_before_opening_the_default_store() {
    let store = store();
    std::fs::write(
        &store.app,
        r#"import { configure_queue } from "std/jobs"
unwrap(configure_queue(map { "mode": "testing" }))
"#,
    )
    .unwrap();
    let out = decide(&store, "test", &"a".repeat(64), "success");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("testing mode"));
    assert!(!store.db.exists());
}

#[test]
fn legacy_pending_pointer_is_guarded_even_without_an_id_suffix() {
    let store = store();
    initialize(&store.app);
    let key = "jobs:pending:50:00000000000000000001";
    job(
        &store.db,
        "old",
        json!({"status":"active","pending_key":key}),
    );
    let row = inspect(&store, "old");
    let obs = row["observation_id"].as_str().unwrap();
    put(&store.db, key, "old", "string");
    assert_eq!(inspect(&store, "old")["can_resolve"], false);
    let before = rows(&store.db);
    assert!(!decide(&store, "old", obs, "success").status.success());
    assert_eq!(before, rows(&store.db));
    let db = rusqlite::Connection::open(&store.db).unwrap();
    db.execute("DELETE FROM _kv WHERE key=?", [key]).unwrap();
    assert_eq!(
        ok(decide(&store, "old", obs, "success"))["outcome"],
        "success"
    );
}

#[test]
fn lease_less_observation_does_not_invent_an_attempt_or_disable_audit_expiry() {
    let store = store();
    let src = std::fs::read_to_string(&store.app).unwrap();
    std::fs::write(
        &store.app,
        src.replace(
            r#""store":"#,
            r#""retention": map { "enabled": false, "resolution_days": 365000 }, "store":"#,
        ),
    )
    .unwrap();
    initialize(&store.app);
    job(&store.db, "legacy", json!({"status":"active"}));
    let row = inspect(&store, "legacy");
    let obs = row["observation_id"].as_str().unwrap();
    put(&store.db, "jobs:active:legacy", "marker", "string");
    let blocked = inspect(&store, "legacy");
    assert_eq!(blocked["can_resolve"], false);
    assert!(blocked["observation_id"].is_null());
    let before = rows(&store.db);
    assert!(!decide(&store, "legacy", obs, "non_success")
        .status
        .success());
    assert_eq!(before, rows(&store.db));
    let conn = rusqlite::Connection::open(&store.db).unwrap();
    conn.execute("DELETE FROM _kv WHERE key='jobs:active:legacy'", [])
        .unwrap();
    let receipt = ok(decide(&store, "legacy", obs, "non_success"));
    assert!(receipt["attempt_id"].is_null());
    assert_eq!(receipt["prior_status"], "active");
    assert_eq!(receipt, ok(cli(&store, &["resolution", "legacy"])));
    let records = rows(&store.db);
    assert!(records
        .iter()
        .any(|r| r.0 == "jobs:data:legacy" && r.3.is_none()));
    let earliest = receipt["resolved_at_ms"].as_i64().unwrap() / 1000 + 365000_i64 * 86400;
    assert!(records
        .iter()
        .any(|r| r.0 == "jobs:resolution:legacy" && r.3.is_some_and(|t| t >= earliest)));
    assert!(status(&store.app)
        .iter()
        .any(|s| s.trim() == "Resolved non-success: 1"));
}

#[test]
fn native_resolution_and_cli_share_the_same_decision() {
    let store = store();
    initialize(&store.app);
    unknown(&store, "y");
    let obs = inspect(&store, "y")["observation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let file = store.app.with_file_name("agent.tnt");
    let src = std::fs::read_to_string(&store.app).unwrap();
    std::fs::write(&file,format!(r#"import {{ resolve_job, job_resolution, job_reconciliation }} from "std/jobs"
import {{ stringify }} from "std/json"
{src}
let row = unwrap(job_reconciliation(map {{"job_id":"y"}}))["items"][0]
let observed = row["observation_id"]
assert(is_err(resolve_job("y",map {{ "observation_id": observed, "outcome":"non_success", "actor":"ops:7", "reason":" " }})))
assert(is_err(resolve_job("y",map {{ "observation_id": observed, "outcome":"retry", "actor":"ops:7", "reason":"no" }})))
let decision=unwrap(resolve_job("y",map {{ "observation_id": observed, "outcome":"non_success", "actor":"ops:7", "reason":"provider verified", "evidence_ref":"case-8" }}))
assert(unwrap(job_resolution("y"))["decision_id"] == decision["decision_id"])
print(stringify(decision))
"#)).unwrap();
    let receipt = ok(Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .env("NTNT_TYPE_MODE", "strict")
        .arg("run")
        .arg(&file)
        .bounded_output());
    assert_eq!(data(&store, "y")["status"], "resolved_non_success");
    assert_eq!(ok(decide(&store, "y", &obs, "non_success")), receipt);
    assert!(!cli(&store, &["retry", "y"]).status.success());
    assert!(!cli(&store, &["cancel", "y", "--force"]).status.success());
    assert!(rows(&store.db)
        .iter()
        .all(|r| !r.0.starts_with("jobs:unique:") && !r.0.starts_with("jobs:pending:")));
    assert!(
        cli(&store, &["clear", "--status=resolved_non_success", "--yes"])
            .status
            .success()
    );
    assert_eq!(ok(cli(&store, &["resolution", "y"])), receipt);
}
