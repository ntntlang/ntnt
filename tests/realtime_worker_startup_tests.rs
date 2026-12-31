//! Realtime startup uses live workers, not the single-worker test harness.
#[path = "support/system_fixture.rs"]
mod fixture;

use fixture::HANG_GUARD;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Instant;

fn app(setup: &str, realtime: &str) -> String {
    format!(
        r#"
import {{ text }} from "std/http/server"
import {{ broadcast }} from "std/concurrent"
{setup}
print("SETUP_DONE")
get("/health", fn(req) {{ text("ready") }})
listen(0, map {{ "host": "127.0.0.1", "readiness": "json" {realtime} }})
"#
    )
}

fn setups_before_readiness(server: &fixture::Fixture) -> usize {
    let stdout = server.stdout();
    let before = stdout
        .split_once("NTNT_READY ")
        .expect("missing readiness")
        .0;
    before.matches("SETUP_DONE").count()
}

#[test]
fn realtime_readiness_waits_for_every_configured_worker() {
    for workers in ["1", "3"] {
        let source = app("let bus = broadcast(\"ready\")", "");
        let mut server = fixture::Fixture::start(
            &source,
            &["run"],
            &[("NTNT_ENV", "production"), ("NTNT_WORKERS", workers)],
        );
        let addr = server.ready();
        assert_eq!(
            setups_before_readiness(&server),
            workers.parse::<usize>().unwrap(),
            "{}",
            server.stdout()
        );
        assert_health(addr);
    }
}

fn assert_health(addr: std::net::SocketAddr) {
    let mut stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream
        .take(64 * 1024)
        .read_to_string(&mut response)
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let (_, body) = response
        .split_once("\r\n\r\n")
        .expect("incomplete HTTP response");
    assert!(body.contains("ready"), "{response}");
}

/// Every worker must take the same path past a listener that failed. This
/// server only reports ready once each worker has loaded what the main one did,
/// and here that includes a file imported after the failure.
#[test]
fn workers_follow_a_failed_listener_to_the_one_that_serves() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let source = format!(
        r#"
import {{ text }} from "std/http/server"
fn start(port) {{ listen(port, map {{ "host": "127.0.0.1", "readiness": "json", "realtime": map {{}} }}) }}
get("/early", fn(req) {{ text("early") }})
let first = try {{ start({port}) }}
if is_err(first) {{
    import {{ reply }} from "./fallback.tnt"
    get("/health", fn(req) {{ text(reply()) }})
    print("FALLBACK")
}}
start(0)
"#
    );
    let mut server = fixture::Fixture::start_with_command(
        &source,
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "3")],
        |file| {
            std::fs::write(
                file.with_file_name("fallback.tnt"),
                "export fn reply() { return \"ready\" }\n",
            )
            .unwrap();
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
            command.arg("run").arg(file);
            command
        },
    );
    let addr = server.ready();
    let stdout = server.stdout();
    let before = stdout.split_once("NTNT_READY ").unwrap().0;
    assert_eq!(before.matches("FALLBACK").count(), 3, "{stdout}");
    for _ in 0..3 {
        assert_health(addr);
    }
}

#[test]
fn explicit_realtime_options_wait_even_with_only_request_time_buses() {
    let source = app(
        "get(\"/events\", fn(req) { text(str(broadcast(\"lazy\"))) })",
        ", \"realtime\": map {}",
    );
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "3")],
    );
    server.ready();
    assert_eq!(setups_before_readiness(&server), 3, "{}", server.stdout());
}

#[test]
fn buffered_only_readiness_retains_the_existing_startup_path() {
    let source = app("", "");
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "3")],
    );
    let addr = server.ready();
    assert_eq!(setups_before_readiness(&server), 1, "{}", server.stdout());
    assert_health(addr);
    // Buffered listeners still have to launch the other workers after binding.
    let limit = Instant::now() + HANG_GUARD;
    while server.stdout().matches("SETUP_DONE").count() < 3 {
        assert!(
            server.child.try_wait().unwrap().is_none() && Instant::now() < limit,
            "{}",
            server.stderr()
        );
        std::thread::yield_now();
    }
    assert_eq!(server.stdout().matches("SETUP_DONE").count(), 3);
}

#[test]
fn realtime_worker_setup_error_is_fatal_without_readiness_or_retry_loop() {
    let source = app(
        r#"
fn warmup() {
    let temporary = broadcast("transient")
    return 0
}
warmup()
let bus = broadcast("ready")
"#,
        ", \"realtime\": map { \"max_topics\": 1 }",
    );
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "3")],
    );
    assert!(!server.wait().success());
    assert!(!server.stdout().contains("NTNT_READY"));
    let error = server.stderr();
    assert!(error.contains("realtime worker"), "{error}");
    assert!(error.contains("too many broadcast names"), "{error}");
    assert!(
        !error.contains("retrying"),
        "initial realtime setup errors are fatal: {error}"
    );
}

#[test]
fn stalled_realtime_worker_setup_has_a_bounded_startup_decision() {
    let source = app(
        r#"
import { channel, recv } from "std/concurrent"
fn warmup() {
    let temporary = broadcast("transient") otherwise {
        // Keep the sender alive without sending. No finite sleep can guarantee
        // that the worker remains blocked if the coordinator is suspended.
        let [tx, rx] = channel()
        recv(rx)
        return 0
    }
    return 0
}
warmup()
let bus = broadcast("ready")
"#,
        ", \"realtime\": map { \"max_topics\": 1 }",
    );
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    );
    // Fixture::wait has a real child-exit deadline; Drop killing a child does not count.
    assert!(!server.wait().success());
    assert!(!server.stdout().contains("NTNT_READY"));
    assert!(
        server.stderr().contains(
            "realtime worker initialization timed out after 10s (0/1 secondary workers ready)"
        ),
        "{}",
        server.stderr()
    );
}

#[test]
fn bind_failure_after_realtime_worker_initialization_exits_without_readiness() {
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    let source =
        app("let bus = broadcast(\"ready\")", "").replace("listen(0,", &format!("listen({port},"));
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "3")],
    );
    assert!(!server.wait().success());
    assert!(!server.stdout().contains("NTNT_READY"));
    assert_eq!(
        server.stdout().matches("SETUP_DONE").count(),
        3,
        "{}",
        server.stdout()
    );
    assert!(
        server.stderr().contains("Failed to bind"),
        "{}",
        server.stderr()
    );
}

fn app_in(dir: &std::path::Path, setup: &str, realtime: &str) -> String {
    let marker = serde_json::to_string(dir.join("main-loaded").to_str().unwrap()).unwrap();
    let helper = serde_json::to_string(dir.join("helper.tnt").to_str().unwrap()).unwrap();
    std::fs::write(dir.join("helper.tnt"), "fn tag() { \"v1\" }\n").unwrap();
    app(
        &setup
            .replace("MARKER", &marker)
            .replace("HELPER_PATH", &helper)
            .replace("HELPER_IMPORT", &format!("import {{ tag }} from {helper}")),
        realtime,
    )
}

#[test]
fn realtime_workers_that_loaded_different_code_fail_startup() {
    // The first interpreter (the primary) leaves a marker; every later one
    // (the secondary workers) rewrites the helper before importing it.
    let dir = tempfile::tempdir().unwrap();
    let source = app_in(
        dir.path(),
        r#"
import { exists, write_file } from "std/fs"
if exists(MARKER) { write_file(HELPER_PATH, "fn tag() { \"v2\" }\n") } else { write_file(MARKER, "1") }
HELPER_IMPORT
let bus = broadcast("ready")
"#,
        "",
    );
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    );
    assert!(!server.wait().success());
    assert!(!server.stdout().contains("NTNT_READY"));
    let error = server.stderr();
    assert!(error.contains("realtime worker 1"), "{error}");
    assert!(error.contains("loaded different source"), "{error}");
    assert!(!error.contains("retrying"), "{error}");
}

#[test]
fn realtime_source_is_compared_where_setup_reaches_listen() {
    // The primary blocks in listen; workers continue past it. Code that runs
    // only after listen must not make identical workers look different.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("late.tnt"), "fn late() { 1 }\n").unwrap();
    let late = serde_json::to_string(dir.path().join("late.tnt").to_str().unwrap()).unwrap();
    let source = format!(
        "{}\nimport {{ late }} from {late}\n",
        app("let bus = broadcast(\"ready\")", "")
    );
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    );
    server.ready();
    assert_eq!(setups_before_readiness(&server), 2, "{}", server.stderr());
}

#[test]
fn server_block_realtime_app_starts_with_matching_workers() {
    // `server { }` starts the server without calling listen; it is the same
    // setup point and must not fail the source check.
    let source = r#"
import { text } from "std/http/server"
import { broadcast } from "std/concurrent"
fn health(req) { text("ready") }
let bus = broadcast("ready")
print("SETUP_DONE")
server 0 {
    GET /health -> health
}
"#;
    // A server block has no JSON readiness option. The existing private
    // report forces loopback port zero and is written only after bind.
    let mut server = fixture::Fixture::start_with_command(
        source,
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
        |file| {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
            command
                .args(["run", "--intent-ready"])
                .arg(file.with_extension("port"))
                .arg(file);
            command
        },
    );
    let report = server.dir.path().join("fixture.port");
    let limit = Instant::now() + HANG_GUARD;
    let port = loop {
        match std::fs::read(&report) {
            Ok(bytes) => match bytes.as_slice() {
                [hi, lo] => break u16::from_be_bytes([*hi, *lo]),
                [] | [_] => {}
                _ => panic!("invalid port report"),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("reading port report: {error}"),
        }
        assert!(
            server.child.try_wait().unwrap().is_none() && Instant::now() < limit,
            "missing server block port: {} {}",
            server.stdout(),
            server.stderr()
        );
        std::thread::yield_now();
    };
    assert_ne!(port, 0);
    assert_eq!(server.stdout().matches("SETUP_DONE").count(), 2);
    assert_health(([127, 0, 0, 1], port).into());
}

#[test]
fn realtime_worker_that_skips_listen_fails_the_source_check() {
    // The primary reaches listen; workers take a branch that never does.
    let dir = tempfile::tempdir().unwrap();
    let marker = serde_json::to_string(dir.path().join("primary").to_str().unwrap()).unwrap();
    let source = format!(
        r#"
import {{ text }} from "std/http/server"
import {{ broadcast }} from "std/concurrent"
import {{ exists, write_file }} from "std/fs"
let bus = broadcast("ready")
print("SETUP_DONE")
get("/health", fn(req) {{ text("ready") }})
if !exists({marker}) {{
    write_file({marker}, "1")
    listen(0, map {{ "host": "127.0.0.1", "readiness": "json" }})
}}
"#
    );
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    );
    assert!(!server.wait().success());
    assert!(!server.stdout().contains("NTNT_READY"));
    let error = server.stderr();
    assert!(
        error.contains("did not reach listen or a server block"),
        "{error}"
    );
}
