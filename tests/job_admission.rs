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
fn legacy_zero_pending_fences_new_and_duplicate_members_before_closed() {
    let dir = tempfile::tempdir().unwrap();
    success(run(dir.path(), "jobs.db", ""));
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(
        r#"INSERT INTO _kv(key,value,type) VALUES
       ('jobs:batch:old','{"id":"old","status":"sealing","total":1}','map'),
       ('jobs:batch:old:counter:pending','1','int');"#,
    )
    .unwrap();
    let owner = success(run(dir.path(), "jobs.db", LEGACY_ADD));
    assert_eq!(success(produce(dir.path(), "jobs.db")), owner);
    // The last decrement won, but the closer has not written its NX marker yet.
    db.execute(
        "UPDATE _kv SET value='0' WHERE key='jobs:batch:old:counter:pending'",
        [],
    )
    .unwrap();
    let duplicate = produce(dir.path(), "jobs.db");
    let fresh = run(dir.path(), "jobs.db", &LEGACY_ADD.replace(": 2", ": 3"));
    assert!(rejected(fresh).contains("closing"));
    assert!(rejected(duplicate).contains("closing"));
    for k in ["data", "pending", "unique"] {
        assert_eq!(count(&db, k), 1);
    }
}

#[test]
fn legacy_rejection_commits_no_counter_changes() {
    let dir = tempfile::tempdir().unwrap();
    success(run(dir.path(), "jobs.db", ""));
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(
        r#"INSERT INTO _kv(key,value,type) VALUES
       ('jobs:batch:old','{"id":"old","status":"sealed","total":1}','map'),
       ('jobs:batch:old:counter:pending','1','int');
       CREATE TABLE changes(n);
       CREATE TRIGGER changed AFTER UPDATE ON _kv WHEN NEW.key GLOB 'jobs:batch:old:counter:*'
       BEGIN INSERT INTO changes VALUES(NEW.value); END;
       CREATE TRIGGER reject BEFORE INSERT ON _kv WHEN NEW.key GLOB 'jobs:data:*'
       BEGIN SELECT RAISE(IGNORE); END;"#,
    )
    .unwrap();
    rejected(run(dir.path(), "jobs.db", LEGACY_ADD));
    assert_eq!(
        db.query_row("SELECT count(*) FROM changes", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM _kv WHERE key='jobs:batch:old:counter:total'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn legacy_invalid_total_rejects_before_changing_pending() {
    let dir = tempfile::tempdir().unwrap();
    success(run(dir.path(), "jobs.db", ""));
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    // Decimal strings are valid bare Redis counters, not SQLite integer rows.
    // Looking only at the final pending count would miss a compensating write.
    db.execute_batch(
        r#"INSERT INTO _kv(key,value,type) VALUES
        ('jobs:batch:old','{"id":"old","status":"sealed","total":2}','map'),
        ('jobs:batch:old:counter:total','1','string'),
        ('jobs:batch:old:counter:pending','1','int');
        CREATE TABLE changes(n);
        CREATE TRIGGER changed AFTER UPDATE ON _kv
        WHEN NEW.key='jobs:batch:old:counter:pending'
        BEGIN INSERT INTO changes VALUES(NEW.value); END;"#,
    )
    .unwrap();
    let error = rejected(run(dir.path(), "jobs.db", LEGACY_ADD));
    assert!(error.contains("total"), "{error}");
    assert_eq!(
        db.query_row("SELECT count(*) FROM changes", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(count(&db, "data"), 0);
    assert_eq!(count(&db, "unique"), 0);
}

#[test]
fn legacy_add_requires_a_seed_and_a_confirmed_reservation() {
    for (key, fault) in [
        ("jobs:batch:old:counter:total", "RAISE(ABORT,'no seed')"),
        ("jobs:batch:old:counter:total", "RAISE(IGNORE)"),
        ("jobs:unique:*", "RAISE(ABORT,'no owner')"),
        ("jobs:unique:*", "RAISE(IGNORE)"),
        ("jobs:unique:*", "RAISE(FAIL,'lost reply')"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        success(run(dir.path(), "jobs.db", ""));
        let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
        let when = if fault.starts_with("RAISE(FAIL,") {
            "AFTER"
        } else {
            "BEFORE"
        };
        db.execute_batch(&format!(
            r#"
            INSERT INTO _kv(key,value,type) VALUES
              ('jobs:batch:old','{{"id":"old","status":"sealed","total":3}}','map'),
              ('jobs:batch:old:counter:pending','1','int');
            CREATE TRIGGER reject {when} INSERT ON _kv WHEN NEW.key GLOB '{key}'
              BEGIN SELECT {fault}; END;
        "#
        ))
        .unwrap();
        rejected(run(dir.path(), "jobs.db", LEGACY_ADD));
        for k in ["data", "pending", "unique"] {
            assert_eq!(count(&db, k), 0, "{key}: {fault}: {k}");
        }
        let counter = |name: &str| {
            db.query_row(
                "SELECT value FROM _kv WHERE key='jobs:batch:old:counter:'||?",
                [name],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        assert_eq!(counter("pending"), "1");
        db.execute_batch("DROP TRIGGER reject").unwrap();
        let created = success(produce(dir.path(), "jobs.db"));
        assert_eq!(success(produce(dir.path(), "jobs.db")), created);
        assert_eq!(counter("pending"), "2");
        assert_eq!(counter("total"), "4");
        let owner: String = db
            .query_row(
                "SELECT value FROM _kv WHERE key GLOB 'jobs:unique:*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(owner, created);
    }
}

#[test]
fn legacy_owner_and_ready_record_publish_together() {
    let dir = tempfile::tempdir().unwrap();
    success(run(dir.path(), "jobs.db", ""));
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(
        r#"INSERT INTO _kv(key,value,type) VALUES
       ('jobs:batch:old','{"id":"old","status":"sealed","total":1}','map'),
       ('jobs:batch:old:counter:pending','1','int');
       CREATE TRIGGER require_member BEFORE INSERT ON _kv
       WHEN NEW.key GLOB 'jobs:unique:*' AND (
         NOT EXISTS(SELECT 1 FROM _kv WHERE key='jobs:data:'||NEW.value) OR
         NOT EXISTS(SELECT 1 FROM _kv WHERE key GLOB 'jobs:pending:*' AND value=NEW.value))
       BEGIN SELECT RAISE(ABORT,'visible reservation without member'); END;"#,
    )
    .unwrap();
    let original = success(run(dir.path(), "jobs.db", LEGACY_ADD));
    assert_eq!(success(produce(dir.path(), "jobs.db")), original);
    for k in ["unique", "data", "pending"] {
        assert_eq!(count(&db, k), 1);
    }
}

#[test]
fn legacy_duplicate_needs_a_member_or_its_done_marker() {
    let dir = tempfile::tempdir().unwrap();
    success(run(dir.path(), "jobs.db", ""));
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(
        r#"INSERT INTO _kv(key,value,type) VALUES
       ('jobs:batch:old','{"id":"old","status":"sealed","total":1}','map'),
       ('jobs:batch:old:counter:pending','1','int');"#,
    )
    .unwrap();
    let original = success(run(dir.path(), "jobs.db", LEGACY_ADD));
    // Completed history can expire while the reservation and batch stay live.
    db.execute_batch(
        "DELETE FROM _kv WHERE key GLOB 'jobs:data:*' OR key GLOB 'jobs:pending:*';
        UPDATE _kv SET value='1' WHERE key='jobs:batch:old:counter:pending';
        INSERT INTO _kv(key,value,type) VALUES ('jobs:batch:old:counter:succeeded','1','int');",
    )
    .unwrap();
    assert!(rejected(produce(dir.path(), "jobs.db")).contains("unconfirmed"));
    db.execute(
        "INSERT INTO _kv(key,value,type) VALUES('jobs:batch:old:done:'||?,'true','bool')",
        [&original],
    )
    .unwrap();
    assert_eq!(success(produce(dir.path(), "jobs.db")), original);
    assert_eq!(count(&db, "data"), 0);
    assert_eq!(count(&db, "pending"), 0);
    assert_eq!(
        db.query_row(
            "SELECT value FROM _kv WHERE key='jobs:batch:old:counter:total'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "2"
    );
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
    assert_eq!(redis::cmd("DBSIZE").query::<usize>(&mut db).unwrap(), 0);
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
fn legacy_reservation_requires_an_independent_ready_job() {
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
    assert_eq!(success(submit()), id);
    let update = |status: &str| {
        db.execute(
            "UPDATE _kv SET value=json_set(value,'$.status',?) WHERE key GLOB 'jobs:data:*'",
            [status],
        )
        .unwrap()
    };
    update("failed");
    assert_eq!(success(submit()), id);
    update("dead");
    let err = rejected(submit());
    assert!(
        err.contains("unconfirmed") && err.contains("jobs:unique:Member:"),
        "{err}"
    );
    update("pending");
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
    let bad = r#"unwrap(enqueue("Member",map { "n": [Some(1)] }))"#;
    let error = rejected(run(tmp.path(), "jobs.db", bad));
    assert!(error.contains("payload"), "{error}");
    let bulk = r#"unwrap(enqueue_batch("Member", [map {"n":1}, map {"n":[Some(2)]}]))"#;
    let err = rejected(run(tmp.path(), "jobs.db", bulk));
    assert!(err.contains("item 1") && err.contains("payload"), "{err}");
    let db = rusqlite::Connection::open(tmp.path().join("jobs.db")).unwrap();
    assert_eq!(count(&db, "data"), 0);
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
