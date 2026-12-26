//! A transaction ends with the request, task or job that opened it.

#[path = "support/system_fixture.rs"]
mod fixture;

use fixture::{Fixture, HANG_GUARD};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

/// Every handler shares the handle opened at startup, on one worker.
const APP: &str = r##"
import { await_task, spawn } from "std/concurrent"
import { get_env } from "std/env"
import { text } from "std/http/server"
import { join } from "std/string"
import { begin, close, commit, connect, execute, query, rollback } from "std/db/BACKEND"

let url = unwrap(get_env("TEST_DATABASE"))
let db = unwrap(connect(url))

fn add(handle, name) {
    return unwrap(execute(handle, "INSERT INTO NOTES (name) VALUES ('" + name + "')", []))
}

post("/save", fn(req) {
    unwrap(begin(db))
    add(db, "saved")
    commit(db)
    return text("saved")
})
post("/fail", fn(req) {
    unwrap(begin(db))
    add(db, "lost")
    unwrap(Err("downstream call failed"))
    return text("unreachable")
})
post("/forget", fn(req) {
    unwrap(begin(db))
    add(db, "lost")
    return text("no commit")
})
post("/task", fn(req) {
    let task = spawn(fn() {
        unwrap(begin(db))
        add(db, "lost")
        unwrap(Err("task failed"))
    })
    let result = await_task(task) otherwise { return text("task failed") }
    return text("unreachable")
})
post("/close", fn(req) {
    let other = unwrap(connect(url))
    unwrap(begin(other))
    add(other, "lost")
    close(other)
    return text("closed")
})
post("/undo", fn(req) {
    unwrap(begin(db))
    add(db, "lost")
    rollback(db)
    return text("undone")
})
get("/list", fn(req) {
    let mut names = []
    for row in unwrap(query(db, "SELECT name FROM NOTES", [])) {
        names = push(names, row["name"])
    }
    return text(join(names, ","))
})
listen(0, map { "fixture": true, "readiness": "json" })
"##;

fn start(backend: &str, table: &str, database: &str) -> (Fixture, SocketAddr) {
    let app = APP.replace("BACKEND", backend).replace("NOTES", table);
    let mut server = Fixture::start(
        &app,
        &["run"],
        &[
            ("TEST_DATABASE", database),
            ("NTNT_WORKERS", "1"),
            // One connection, so a leaked transaction has nowhere to hide.
            ("NTNT_DB_POOL_SIZE", "1"),
        ],
    );
    let addr = server.ready();
    (server, addr)
}

/// HTTP/1.0, so the reply is not chunked and ends when the server closes.
fn request(addr: SocketAddr, method: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_string())
}

/// `committed` reads the row count over a connection of its own.
fn unfinished_transactions_end_with_the_request(
    server: &Fixture,
    addr: SocketAddr,
    mut committed: impl FnMut() -> i64,
) {
    let mut saved = Vec::new();
    for (path, status) in [
        ("/fail", 500),
        ("/forget", 200),
        ("/task", 200),
        ("/close", 200),
        ("/undo", 200),
    ] {
        assert_eq!(request(addr, "POST", path).0, status, "{path}");
        // The next request sees nothing of it, and its own work is kept.
        assert_eq!(
            request(addr, "GET", "/list"),
            (200, saved.join(",")),
            "after {path}"
        );
        assert_eq!(
            request(addr, "POST", "/save"),
            (200, "saved".into()),
            "after {path}: {}",
            server.stderr()
        );
        saved.push("saved");
        assert_eq!(committed(), saved.len() as i64, "after {path}");
    }
    let log = server.stderr();
    for opened_by in ["POST /fail", "POST /forget", "task"] {
        let warning = format!("[WARN] {opened_by} | ended with an open database transaction");
        assert_eq!(log.matches(&warning).count(), 1, "{warning}: {log}");
    }
    // Finished transactions are not reported.
    assert_eq!(log.matches("ended with an open").count(), 3, "{log}");
}

#[test]
fn sqlite_transactions_end_with_the_work_that_opened_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.db");
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader
        .execute("CREATE TABLE notes (name TEXT)", [])
        .unwrap();
    let (server, addr) = start("sqlite", "notes", path.to_str().unwrap());
    unfinished_transactions_end_with_the_request(&server, addr, || {
        reader
            .query_row("SELECT count(*) FROM notes", [], |row| row.get(0))
            .unwrap()
    });
}

#[test]
#[ignore = "requires disposable NTNT_POSTGRES_TEST_URL"]
fn postgres_transactions_end_with_the_work_that_opened_them() {
    let url = std::env::var("NTNT_POSTGRES_TEST_URL").expect("disposable database URL");
    let mut reader = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let table = format!("open_transactions_{}", uuid::Uuid::new_v4().simple());
    reader
        .batch_execute(&format!("CREATE TABLE {table} (name TEXT)"))
        .unwrap();
    let (server, addr) = start("postgres", &table, &url);
    let count = format!("SELECT count(*) FROM {table}");
    unfinished_transactions_end_with_the_request(&server, addr, || {
        reader.query_one(&count, &[]).unwrap().get(0)
    });
    drop(server);
    reader
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// `execute(db, "BEGIN")` opens a SQLite transaction just as `begin()` does.
/// One opened at startup belongs to no request.
#[test]
fn sqlite_tracks_raw_sql_and_leaves_startup_transactions_open() {
    const APP: &str = r##"
import { text } from "std/http/server"
import { commit, connect, execute, query } from "std/db/sqlite"
let db = unwrap(connect(":memory:"))
unwrap(execute(db, "CREATE TABLE notes (name TEXT)", []))
let startup = unwrap(connect(":memory:"))
unwrap(execute(startup, "BEGIN", []))

post("/raw", fn(req) {
    unwrap(execute(db, "BEGIN IMMEDIATE", []))
    unwrap(execute(db, "INSERT INTO notes VALUES ('lost')", []))
    return text("open")
})
get("/count", fn(req) { return text(str(len(unwrap(query(db, "SELECT * FROM notes", []))))) })
post("/startup", fn(req) {
    unwrap(execute(startup, "CREATE TABLE IF NOT EXISTS kept (id INTEGER)", []))
    return text("used")
})
post("/startup/commit", fn(req) { return text(str(commit(startup))) })
listen(0, map { "fixture": true, "readiness": "json" })
"##;
    let mut server = Fixture::start(APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    assert_eq!(request(addr, "POST", "/raw").0, 200);
    assert_eq!(request(addr, "GET", "/count"), (200, "0".into()));
    assert_eq!(request(addr, "POST", "/startup").0, 200);
    assert_eq!(
        request(addr, "POST", "/startup/commit"),
        (200, "true".into())
    );
}

/// Each job opens its own connection here, so a transaction left open would keep
/// the write lock and the second job could not save.
#[test]
fn a_failed_job_leaves_no_transaction_for_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.db");
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader
        .execute("CREATE TABLE notes (name TEXT)", [])
        .unwrap();
    let mut run = Fixture::start(
        r##"
import { get_env } from "std/env"
import { clear_jobs, configure_queue, drain_jobs, enqueue } from "std/jobs"

job Fails on notes (retry: 0) {
    perform(path) {
        import { begin, connect, execute } from "std/db/sqlite"
        let db = unwrap(connect(path))
        unwrap(begin(db))
        unwrap(execute(db, "INSERT INTO notes VALUES ('lost')", []))
        unwrap(Err("boom"))
    }
}
job Saves on notes (retry: 0) {
    perform(path) {
        import { begin, commit, connect, execute } from "std/db/sqlite"
        let db = unwrap(connect(path, map { "busy_timeout_ms": 0 }))
        unwrap(begin(db))
        unwrap(execute(db, "INSERT INTO notes VALUES ('saved')", []))
        commit(db)
    }
}
fn run(name) {
    unwrap(clear_jobs())
    unwrap(enqueue(name, map { "path": unwrap(get_env("TEST_DATABASE")) }))
    let count = drain_jobs() otherwise { return "failed" }
    return "ok"
}
unwrap(configure_queue(map { "mode": "testing" }))
print("first " + run("Fails"))
print("second " + run("Saves"))
"##,
        &["run"],
        &[("TEST_DATABASE", path.to_str().unwrap())],
    );
    let status = run.wait();
    let (output, log) = (run.stdout(), run.stderr());
    assert!(status.success(), "{output} {log}");
    assert!(output.contains("first failed"), "{output} {log}");
    assert!(output.contains("second ok"), "{output} {log}");
    assert!(
        log.contains("[WARN] job Fails | ended with an open database transaction"),
        "{log}"
    );
    let names: String = reader
        .query_row("SELECT group_concat(name) FROM notes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(names, "saved");
}
