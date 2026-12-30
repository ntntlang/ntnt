//! Exercise the public producer, including the reservation before publication.
#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::DEADLINE;
use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, store: &str, body: &str) -> Output {
    let file = dir.join("producer.tnt");
    std::fs::write(
        &file,
        format!(
            r#"
import {{ configure_queue, enqueue, enqueue_batch, enqueue_at, enqueue_in }} from "std/jobs"
import {{ get_env }} from "std/env"
unwrap(configure_queue(map {{ "store": unwrap(get_env("TEST_QUEUE")) }}))
job Member on default (retry: 0, unique: 315360000) {{ perform() {{ 1 }} }}
{body}
"#
        ),
    )
    .unwrap();
    produce(dir, store)
}

fn produce(dir: &Path, store: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ntnt"));
    child
        .current_dir(dir)
        .env("TEST_QUEUE", store)
        .arg("run")
        .arg("producer.tnt");
    // The default stalled-command diagnostic includes the environment.
    bounded_output::try_output_within(&mut child, &[], DEADLINE)
        .unwrap()
        .unwrap_or_else(|_| panic!("producer timed out and was reaped"))
}

// Both processes open their own store. Neither one rewrites the fixture.
fn compete(dir: &Path, store: &str) -> String {
    let start = std::sync::Barrier::new(2);
    let submit = || {
        start.wait();
        produce(dir, store)
    };
    let (a, b) = std::thread::scope(|s| {
        let first = s.spawn(submit);
        (submit(), first.join().unwrap())
    });
    let events = [&a, &b]
        .iter()
        .filter(|o| String::from_utf8_lossy(&o.stderr).contains("job.enqueued"))
        .count();
    let id = success(a);
    assert_eq!(id, success(b));
    assert_eq!(events, 1);
    id
}

const SUBMIT: &str = r#"print(unwrap(enqueue("Member", map { "n": 1 })))"#;
fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn rejected(out: Output) -> String {
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        !out.status.success() && !err.contains("job.enqueued"),
        "expected rejection: {err}; stdout: {:?}",
        out.stdout
    );
    err
}
fn count(db: &rusqlite::Connection, prefix: &str) -> i64 {
    db.query_row(
        "SELECT count(*) FROM _kv WHERE key GLOB ?",
        [format!("jobs:{prefix}:*")],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn sqlite_rejected_publication_leaves_no_reservation() {
    for fault in ["RAISE(ABORT,'reject')", "RAISE(IGNORE)"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        success(run(dir, "jobs.db", ""));
        let db = rusqlite::Connection::open(dir.join("jobs.db")).unwrap();
        db.execute_batch(&format!("CREATE TRIGGER reject BEFORE INSERT ON _kv WHEN NEW.key GLOB 'jobs:pending:*' BEGIN SELECT {fault}; END")).unwrap();
        let error = rejected(run(dir, "jobs.db", SUBMIT));
        assert!(error.contains("storage"), "{error}");
        for k in ["unique", "data", "pending"] {
            assert_eq!(count(&db, k), 0, "{fault}: {k}");
        }
        db.execute_batch("DROP TRIGGER reject").unwrap();
        let id = compete(dir, "jobs.db");
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        for k in ["unique", "data", "pending"] {
            assert_eq!(count(&db, k), 1, "{k}");
        }
    }
}

const LEGACY_ADD: &str = r#"import { enqueue_into } from "std/jobs"
print(unwrap(enqueue_into("old", "Member", map { "n": 2 })))"#;

#[test]
fn capture_rejects_a_durable_add_without_opening_the_default_store() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("producer.tnt"),
        format!(
            r#"import {{ configure_queue }} from "std/jobs"
unwrap(configure_queue(map {{"mode":"testing"}}))
job Member on default {{ perform() {{ 1 }} }}
{LEGACY_ADD}"#
        ),
    )
    .unwrap();
    let err = rejected(produce(dir.path(), "unused"));
    assert!(err.contains("capture mode"), "{err}");
    assert!(!dir.path().join("jobs.db").exists());
}

#[test]
fn old_job_namespace_is_not_adopted_or_modified() {
    let dir = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(r#"CREATE TABLE _kv(key TEXT PRIMARY KEY, value TEXT NOT NULL, type TEXT NOT NULL, expires_at INTEGER);
        INSERT INTO _kv(key,value,type) VALUES ('jobs:data:old','{"id":"old","status":"pending","batch_id":"expired"}','map');"#).unwrap();
    let err = rejected(run(dir.path(), "jobs.db", SUBMIT));
    assert!(
        err.contains("incompatible job store") && err.contains("0.6.10"),
        "{err}"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM _kv", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute("UPDATE _kv SET key='application:old'", [])
        .unwrap();
    let created = compete(dir.path(), "jobs.db");
    assert_eq!(success(produce(dir.path(), "jobs.db")), created);
    assert_eq!(
        db.execute("UPDATE _kv SET value='unknown' WHERE key='jobs:format'", [])
            .unwrap(),
        1
    );
    assert!(rejected(produce(dir.path(), "jobs.db")).contains("incompatible job store"));
    assert_eq!(count(&db, "data"), 1);
}

#[test]
fn an_unversioned_batch_in_a_current_queue_cannot_be_extended() {
    let dir = tempfile::tempdir().unwrap();
    success(run(dir.path(), "jobs.db", ""));
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(
        r#"INSERT INTO _kv(key,value,type) VALUES
       ('jobs:batch:old','{"id":"old","status":"sealed","total":1}','map'),
       ('jobs:batch:old:counter:pending','1','int');"#,
    )
    .unwrap();
    let err = rejected(run(dir.path(), "jobs.db", LEGACY_ADD));
    assert!(err.contains("unsupported batch"), "{err}");
    rejected(run(
        dir.path(),
        "jobs.db",
        r#"import { batch_status } from "std/jobs"
print(unwrap(batch_status("old")))"#,
    ));
    assert_eq!(count(&db, "data"), 0);
    assert_eq!(count(&db, "unique"), 0);
    assert_eq!(count(&db, "batch"), 2);
}

#[test]
fn job_options_cannot_replace_queue_fields() {
    let tmp = tempfile::tempdir().unwrap();
    for field in ["id", "force_stopped_at", "child_admissions"] {
        let src = format!(r#"job Bad on default ({field}: "other") {{ perform() {{ 1 }} }}"#);
        let err = rejected(run(tmp.path(), "jobs.db", &src));
        assert!(err.contains("reserved") && err.contains(field), "{err}");
    }
}

#[test]
fn invalid_priority_does_not_open_the_default_store() {
    let tmp = tempfile::tempdir().unwrap();
    let source = r#"import { enqueue, enqueue_batch } from "std/jobs"
job Invalid on default (priority: 100) { perform() { 1 } }
print(is_err(try { enqueue("Invalid", map {}) }))
print(is_err(try { enqueue_batch("Invalid", [map {}]) }))"#;
    std::fs::write(tmp.path().join("producer.tnt"), source).unwrap();
    let output = success(produce(tmp.path(), "unused"));
    assert_eq!(output.lines().collect::<Vec<_>>(), ["true", "true"]);
    assert!(!tmp.path().join("jobs.db").exists());
}

// The store has to read the job record, not just its payload.
fn nested_batch(lists: usize) -> String {
    format!(
        r#"
let nested = [7]
for i in 1..{lists} {{ nested = [nested] }}
let ids = unwrap(enqueue_batch("Member", [map {{ "n": 1 }}, map {{ "n": Some(Ok(nested)) }}]))
print(len(ids))
"#
    )
}

#[test]
fn sqlite_batch_checks_the_job_record_before_publishing_any_item() {
    let tmp = tempfile::tempdir().unwrap();
    let submit = |lists| run(tmp.path(), "jobs.db", &nested_batch(lists));
    let out = submit(126);
    let db = rusqlite::Connection::open(tmp.path().join("jobs.db")).unwrap();
    for prefix in ["data", "pending", "dispatch", "unique"] {
        assert_eq!(count(&db, prefix), 0, "unexpected {prefix} after rejection");
    }
    let err = rejected(out);
    assert!(err.contains("item 1") && err.contains("nesting"), "{err}");
    assert_eq!(success(submit(125)), "2");
    assert_eq!(count(&db, "data"), 2);
}

#[test]
fn batch_rejects_maps_the_json_reader_would_reinterpret() {
    let tmp = tempfile::tempdir().unwrap();
    let src = r#"
let bad = map { "$serde_json::private::RawValue": 7 }
unwrap(enqueue_batch("Member", [map { "n": 1 }, map { "n": [Some(Ok(bad))] }]))
"#;
    let err = rejected(run(tmp.path(), "jobs.db", src));
    assert!(err.contains("item 1") && err.contains("reserved"), "{err}");
    let db = rusqlite::Connection::open(tmp.path().join("jobs.db")).unwrap();
    assert_eq!(count(&db, "data"), 0);
    assert_eq!(count(&db, "unique"), 0);
}

#[test]
fn testing_batch_checks_the_payload_without_a_store_wrapper() {
    let tmp = tempfile::tempdir().unwrap();
    let src = r#"
import { drain_jobs } from "std/jobs"
unwrap(configure_queue(map { "mode": "testing" }))
job Capture on mail {
    perform(n: Any) {
        if typeof(n) == "Map" {
            print(n["!"])
            print(n["$serde_json::private::RawValue"])
        } else {
            print(typeof(n))
        }
    }
}
let nested = [7]
for i in 1..126 { nested = [nested] }
let valid = map { "n": nested }
let _prior = unwrap(enqueue_batch("Capture", [valid]))
let bad = try { enqueue_batch("Capture", [valid, map { "n": [nested] }]) }
print(is_err(bad))
let marker = map { "$serde_json::private::RawValue": "42" }
let changed = try { enqueue_batch("Capture", [valid, map { "n": marker }]) }
print(is_err(changed))
// Only a first key in serialized order is special. The text itself is ordinary data.
let data = map { "!": "$serde_json::private::RawValue", "$serde_json::private::RawValue": 7 }
let _accepted = unwrap(enqueue_batch("Capture", [map { "n": data }]))
print(unwrap(drain_jobs()))
"#;
    let output = success(run(tmp.path(), "jobs.db", src));
    assert_eq!(
        output.lines().collect::<Vec<_>>(),
        [
            "true",
            "true",
            "Array",
            "$serde_json::private::RawValue",
            "7",
            "2"
        ]
    );
}

#[test]
#[ignore = "requires a disposable NTNT_ADMISSION_REDIS database (cleared)"]
fn redis_rejected_publication_leaves_no_reservation() {
    let url = std::env::var("NTNT_ADMISSION_REDIS").unwrap();
    let mut db = redis::Client::open(url.as_str())
        .and_then(|client| client.get_connection_with_timeout(DEADLINE))
        .unwrap_or_else(|_| panic!("cannot open disposable Redis fixture"));
    db.set_read_timeout(Some(DEADLINE)).unwrap();
    db.set_write_timeout(Some(DEADLINE)).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    redis::cmd("FLUSHDB").query::<()>(&mut db).unwrap();
    success(run(dir, &url, ""));
    // The Redis type envelope takes one more level than SQLite.
    let err = rejected(run(dir, &url, &nested_batch(125)));
    assert!(err.contains("item 1") && err.contains("nesting"), "{err}");
    assert_eq!(redis::cmd("DBSIZE").query::<usize>(&mut db).unwrap(), 1);
    redis::cmd("SET")
        .arg("jobs:ready")
        .arg("wrong type")
        .query::<()>(&mut db)
        .unwrap();
    let err = rejected(run(dir, &url, SUBMIT));
    assert!(err.contains("wrong_type"), "{err}");
    redis::cmd("DEL")
        .arg("jobs:ready")
        .query::<()>(&mut db)
        .unwrap();
    assert_eq!(
        redis::cmd("KEYS")
            .arg("jobs:*")
            .query::<Vec<String>>(&mut db)
            .unwrap(),
        ["jobs:format"]
    );
    let id = compete(dir, &url);
    let ready = redis::cmd("ZRANGE")
        .arg("jobs:ready")
        .arg(0)
        .arg(-1)
        .query::<Vec<String>>(&mut db)
        .unwrap();
    // One job, indexed once in each ordering. The queue projection must
    // point at that exact global entry, not an independently admitted ID.
    let [scoped, global] = ready.as_slice() else {
        panic!("expected one ready pair: {ready:?}")
    };
    assert!(global.starts_with("jobs:pending:50:"));
    assert!(scoped.starts_with(&format!(
        "jobs:dispatch:v1:{}:i:50:",
        hex::encode("default")
    )));
    assert!(scoped.ends_with(&format!(":{global}")));
    assert_eq!(
        redis::cmd("GET")
            .arg(global)
            .query::<String>(&mut db)
            .unwrap(),
        id
    );
    assert!(redis::cmd("EXISTS")
        .arg(format!("jobs:data:{id}"))
        .query::<bool>(&mut db)
        .unwrap());
    let reservation = redis::cmd("KEYS")
        .arg("jobs:unique:*")
        .query::<Vec<String>>(&mut db)
        .unwrap();
    assert_eq!(reservation.len(), 1);
    let key = &reservation[0];
    let expires =
        |db: &mut redis::Connection| redis::cmd("PEXPIRETIME").arg(key).query::<i64>(db).unwrap();
    let end = expires(&mut db);
    assert!(end > 0);
    assert_eq!(success(produce(dir, &url)), id);
    assert_eq!(expires(&mut db), end);
    success(run(
        dir,
        &url,
        &format!(
            r#"import {{ cancel_job }} from "std/jobs"
unwrap(cancel_job("{id}"))"#
        ),
    ));
    assert!(!redis::cmd("EXISTS")
        .arg(key)
        .query::<bool>(&mut db)
        .unwrap());
    assert_eq!(
        redis::cmd("ZCARD")
            .arg("jobs:ready")
            .query::<usize>(&mut db)
            .unwrap(),
        0
    );
    assert_eq!(success(run(dir, &url, &nested_batch(124))), "2");
}

#[test]
fn scheduled_and_bulk_admissions_are_per_item() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = success(run(
        dir,
        "jobs.db",
        r#"print(unwrap(enqueue_at("Member",9223372036854775807,map { "n": 1 })))"#,
    ));
    assert_eq!(
        success(run(
            dir,
            "jobs.db",
            r#"print(unwrap(enqueue_in("Member",60,map { "n": 1 })))"#
        )),
        id
    );
    let db = rusqlite::Connection::open(dir.join("jobs.db")).unwrap();
    let ready: String = db
        .query_row(
            "SELECT key FROM _kv WHERE key GLOB 'jobs:pending:*'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ready, format!("jobs:pending:50:s09223372036854775807:{id}"));
    db.execute_batch("CREATE TRIGGER stop_third BEFORE INSERT ON _kv WHEN NEW.key GLOB 'jobs:data:*' AND json_extract(NEW.value,'$.payload.n')=3 BEGIN SELECT RAISE(ABORT,'stop'); END").unwrap();
    let partial = run(
        dir,
        "jobs.db",
        r#"unwrap(enqueue_batch("Member", [map { "n":2 }, map { "n":3 }, map { "n":4 }]))"#,
    );
    assert!(!partial.status.success());
    let log = String::from_utf8(partial.stderr).unwrap();
    assert!(log.contains("item 1 failed"), "{log}");
    assert_eq!(log.matches("job.enqueued").count(), 1);
    for k in ["unique", "data", "pending"] {
        assert_eq!(count(&db, k), 2, "{k}");
    }
}

#[test]
fn oversized_window_is_rejected_before_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let err = rejected(run(
        tmp.path(),
        "jobs.db",
        r#"job Huge on default (unique: 9223372036854775807) { perform() { 1 } }
unwrap(enqueue("Huge", map {}))"#,
    ));
    assert!(err.contains("TTL"), "{err}");
    let db = rusqlite::Connection::open(tmp.path().join("jobs.db")).unwrap();
    for k in ["unique", "data", "pending"] {
        assert_eq!(count(&db, k), 0);
    }
}

#[test]
fn bare_reservation_is_not_a_current_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let submit = || run(dir.path(), "jobs.db", SUBMIT);
    let id = success(submit());
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let set_owner = |s: &str| {
        assert_eq!(
            db.execute("UPDATE _kv SET value=? WHERE key GLOB 'jobs:unique:*'", [s])
                .unwrap(),
            1
        )
    };
    set_owner(&id);
    assert!(rejected(submit()).contains("unconfirmed"));
    db.execute("DELETE FROM _kv WHERE key GLOB 'jobs:pending:*'", [])
        .unwrap();
    assert!(rejected(submit()).contains("unconfirmed"));
    db.execute("DELETE FROM _kv WHERE key GLOB 'jobs:data:*'", [])
        .unwrap();
    assert!(rejected(submit()).contains("unconfirmed"));
    assert_eq!(count(&db, "unique"), 1);
    assert_eq!(count(&db, "data"), 0);
    set_owner(&format!("v1:{id}"));
    assert_eq!(success(submit()), id);
    assert_eq!(count(&db, "pending"), 0);
}

#[test]
fn explicit_unique_window_must_be_positive_integer_seconds() {
    let tmp = tempfile::tempdir().unwrap();
    for literal in ["0", "-1", r#""60""#] {
        let src = format!(
            r#"job Invalid on default (unique: {literal}) {{ perform() {{ 1 }} }}
unwrap(enqueue("Invalid",map {{}}))"#
        );
        assert!(rejected(run(tmp.path(), "jobs.db", &src)).contains("unique"));
    }
}

#[test]
fn distinct_values_must_not_collapse_into_a_null_dedup_key() {
    let tmp = tempfile::tempdir().unwrap();
    let bad = r#"unwrap(enqueue("Member",map { "n": [Err(1)] }))"#;
    let error = rejected(run(tmp.path(), "jobs.db", bad));
    assert!(error.contains(r#"A job can't store "n[0]""#), "{error}");
    let bulk = r#"unwrap(enqueue_batch("Member", [map {"n":1}, map {"n":[Err(2)]}]))"#;
    let err = rejected(run(tmp.path(), "jobs.db", bulk));
    assert!(err.contains("item 1") && err.contains(r#""n[0]""#), "{err}");
    let db = rusqlite::Connection::open(tmp.path().join("jobs.db")).unwrap();
    assert_eq!(count(&db, "data"), 0);

    let some = |n| format!(r#"print(unwrap(enqueue("Member", map {{ "n": Some({n}) }})))"#);
    let one = success(run(tmp.path(), "jobs.db", &some(1)));
    assert_eq!(success(run(tmp.path(), "jobs.db", SUBMIT)), one);
    assert_ne!(success(run(tmp.path(), "jobs.db", &some(2))), one);
}

#[test]
fn cancelling_a_malformed_legacy_record_cannot_release_another_owner() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = success(run(dir, "jobs.db", SUBMIT));
    let db = rusqlite::Connection::open(dir.join("jobs.db")).unwrap();
    // Prior versions allowed options to overwrite the ID inside the record.
    db.execute(
        "INSERT INTO _kv(key,type,value) SELECT 'jobs:data:legacy',type,value FROM _kv WHERE key=?",
        [format!("jobs:data:{id}")],
    )
    .unwrap();
    let error = rejected(run(
        dir,
        "jobs.db",
        r#"import { cancel_job } from "std/jobs"
unwrap(cancel_job("legacy"))"#,
    ));
    assert!(
        error.contains("identity") && error.contains("jobs:data:legacy") && error.contains(&id),
        "{error}"
    );
    assert_eq!(count(&db, "pending"), 1);
    assert_eq!(success(run(dir, "jobs.db", SUBMIT)), id);
}

#[test]
fn skipped_sqlite_cancellation_rolls_back_the_entire_transition() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = success(run(dir, "jobs.db", SUBMIT));
    let db = rusqlite::Connection::open(dir.join("jobs.db")).unwrap();
    for (event, prefix) in [
        ("UPDATE", "data"),
        ("DELETE", "unique"),
        ("DELETE", "pending"),
    ] {
        db.execute_batch(&format!("CREATE TRIGGER skip BEFORE {event} ON _kv WHEN OLD.key GLOB 'jobs:{prefix}:*' BEGIN SELECT RAISE(IGNORE); END")).unwrap();
        let error = rejected(run(
            dir,
            "jobs.db",
            &format!(
                r#"import {{ cancel_job }} from "std/jobs"
unwrap(cancel_job("{id}"))"#
            ),
        ));
        assert!(error.contains("storage"), "{error}");
        db.execute_batch("DROP TRIGGER skip").unwrap();
        for k in ["pending", "data", "unique"] {
            assert_eq!(count(&db, k), 1);
        }
        let status: String = db
            .query_row(
                "SELECT json_extract(value,'$.status') FROM _kv WHERE key GLOB 'jobs:data:*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending");
    }
}
