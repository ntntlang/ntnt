//! One visitor's input must not stop a server or its job workers for others.

#[path = "support/system_fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "support/process_gate.rs"]
mod process_gate;

use fixture::{Fixture, HANG_GUARD};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Command;

const APP: &str = r##"
import { text } from "std/http/server"
import { configure_queue, enqueue, work_async } from "std/jobs"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"

unwrap(configure_queue(map { "store": "jobs.db" }))

fn down(n) {
    if n <= 0 { return 0 }
    return 1 + down(n - 1)
}
job Deep on work (retry: 0) { perform(n) { down(n) } }
job Report on work (rate: "1/hour") { perform(n) { print("report #{n}") } }
job Single on work (concurrency: 1) {
    perform(n) {
        print("single #{n}")
        while !exists("release") { sleep_ms(5) }
    }
}
job Mail on work { perform(n) { print("mail #{n}") } }

get("/deep", fn(req) { return text("#{down(int_or(req.query_params["n"], 0))}") })
get("/enqueue/{name}", fn(req) {
    unwrap(enqueue(req.params["name"], map { "n": int_or(req.query_params["n"], 0) }))
    return text("queued")
})
get("/work/{n}", fn(req) {
    let _pool = work_async(map { "concurrency": int_or(req.params["n"], 1), "poll_interval": 20 })
    return text("working")
})
listen(0, map { "fixture": true, "readiness": "json" })
"##;

/// How deep a call may go, and a depth that works. An unoptimized build uses
/// far more stack for each call, so it gets a lower limit.
const DEPTH: (&str, &str) = if cfg!(debug_assertions) {
    ("24", "10")
} else {
    ("256", "200")
};

fn start(workers: &str) -> (Fixture, SocketAddr) {
    let env = [
        ("NTNT_MAX_RECURSION", DEPTH.0),
        ("NTNT_ENV", "production"),
        ("NTNT_TIMEOUT", "86400"),
        ("NTNT_WORKERS", workers),
    ];
    let mut server = Fixture::start_with_command(APP, &env, |file| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command
            .arg("run")
            .arg(file)
            .current_dir(file.parent().unwrap())
            // The test runner raises this for its own threads.
            .env_remove("RUST_MIN_STACK");
        command
    });
    let addr = server.ready();
    (server, addr)
}

fn get(addr: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

fn wait_for(server: &Fixture, line: &str) {
    process_gate::until(line, || {
        server
            .stdout()
            .lines()
            .any(|l| l.trim() == line)
            .then_some(())
    });
}

fn count(server: &Fixture, word: &str) -> usize {
    server
        .stdout()
        .lines()
        .filter(|l| l.starts_with(word))
        .count()
}

#[test]
fn deep_recursion_fails_one_request_and_not_the_server() {
    let (_server, addr) = start("4");
    // At once, so that workers other than the first take some.
    let replies: Vec<_> = (0..12)
        .map(|_| std::thread::spawn(move || get(addr, "/deep?n=5000")))
        .collect();
    for reply in replies {
        let reply = reply.join().unwrap();
        assert!(reply.starts_with("HTTP/1.1 500 "), "{reply}");
    }
    let (_, works) = DEPTH;
    assert!(get(addr, &format!("/deep?n={works}")).contains(works));
}

#[test]
fn deep_recursion_fails_one_job_and_not_the_process() {
    let (server, addr) = start("1");
    get(addr, "/enqueue/Deep?n=5000");
    get(addr, "/enqueue/Mail?n=1");
    get(addr, "/work/1");
    wait_for(&server, "mail 1");
}

#[test]
fn a_rate_limited_job_does_not_hold_up_others() {
    let (server, addr) = start("1");
    // Two may run if the hour changes in between, so queue several.
    for n in 1..=5 {
        get(addr, &format!("/enqueue/Report?n={n}"));
    }
    get(addr, "/enqueue/Mail?n=1");
    // One worker. If it slept until the next hour, the mail would not go out.
    get(addr, "/work/1");
    wait_for(&server, "mail 1");
    assert!(count(&server, "report ") >= 1);
}

#[test]
fn a_job_waiting_for_its_turn_does_not_hold_up_others() {
    let (server, addr) = start("1");
    for n in 1..=5 {
        get(addr, &format!("/enqueue/Single?n={n}"));
    }
    get(addr, "/enqueue/Mail?n=1");
    // One worker runs one of them. The other keeps finding the rest refused.
    get(addr, "/work/2");
    process_gate::until("a Single job", || {
        (count(&server, "single ") > 0).then_some(())
    });
    wait_for(&server, "mail 1");
    assert_eq!(count(&server, "single "), 1);
    // The refused ones still run, once each.
    std::fs::write(server.dir.path().join("release"), "").unwrap();
    for n in 1..=5 {
        wait_for(&server, &format!("single {n}"));
    }
    assert_eq!(count(&server, "single "), 5);
}

/// Every stored job that is waiting, as (key in the queue, start time), or
/// `None` if a worker is writing to the database.
fn waiting(server: &Fixture) -> Option<Vec<(String, String)>> {
    let db = rusqlite::Connection::open(server.dir.path().join("jobs.db")).unwrap();
    let read = || -> rusqlite::Result<Vec<String>> {
        db.prepare("SELECT value FROM _kv WHERE key LIKE 'jobs:data:%'")?
            .query_map([], |row| row.get(0))?
            .collect()
    };
    let jobs = match read() {
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            return None
        }
        jobs => jobs.unwrap(),
    };
    let jobs = jobs.iter().filter_map(|job| {
        let job: serde_json::Value = serde_json::from_str(job).unwrap();
        let text = |name: &str| job[name].as_str().map(str::to_owned);
        (text("status")? == "pending").then_some(())?;
        Some((text("pending_key")?, text("scheduled_at")?))
    });
    Some(jobs.collect())
}

#[test]
fn a_job_put_back_twice_moves_in_the_queue_both_times() {
    let (server, addr) = start("1");
    for n in 1..=3 {
        get(addr, &format!("/enqueue/Single?n={n}"));
    }
    get(addr, "/work/2");
    // One runs and holds the only place. Wait until the other two have been
    // refused several times over.
    let refused = || {
        let mut times = std::collections::HashMap::new();
        for line in (server.stdout() + &server.stderr()).lines() {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if event["event"] == "job.concurrency_limited" {
                *times.entry(event["job_id"].to_string()).or_insert(0) += 1;
            }
        }
        times.values().filter(|times| **times >= 3).count()
    };
    process_gate::until("repeated refusals", || (refused() == 2).then_some(()));
    // Skip a moment when both are being looked at.
    let jobs = process_gate::until("a waiting job", || {
        waiting(&server).filter(|jobs| !jobs.is_empty())
    });
    for (key, start) in jobs {
        assert!(key.contains(&format!(":s{start}:")), "{key} {start}");
    }
    std::fs::write(server.dir.path().join("release"), "").unwrap();
    for n in 1..=3 {
        wait_for(&server, &format!("single {n}"));
    }
}
