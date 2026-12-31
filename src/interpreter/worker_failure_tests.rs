//! Real HTTP/WebSocket worker-failure tests with an explicit native panic.
//! This entire module and its builtins are absent from normal library/CLI builds.
#[path = "../../tests/support/websocket_reader.rs"]
mod websocket_reader;
use super::{Interpreter, Value};
use crate::system_fixture::{self as fixture, HANG_GUARD};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use websocket_reader::{next_reply, read_in_background};

/// How long a fixture waits for the test to remove one of its gate files. A
/// gate can stay closed across many test steps, so this is far longer than a
/// whole test: only a server left behind by a test that died reaches it.
const GATE_GUARD: Duration = Duration::from_secs(600);

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) fn install(interpreter: &mut Interpreter) {
    let mut environment = interpreter.environment.borrow_mut();
    environment.define(
        "test_worker_panic".into(),
        Value::NativeFunction {
            name: "test_worker_panic".into(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_| panic!("injected HTTP worker failure"),
        },
    );
    environment.define(
        "test_admitted_callbacks".into(),
        Value::NativeFunction {
            name: "test_admitted_callbacks".into(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_| {
                let jobs = crate::stdlib::websocket::admitted_callback_jobs();
                Ok(Value::Int(jobs as i64))
            },
        },
    );
}

fn start(source: &str, env: &[(&str, &str)]) -> fixture::Fixture {
    fixture::Fixture::start_with_command(source, env, fault_command)
}

fn fault_command(file: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "interpreter::worker_failure_tests::serve_fixture",
            "--nocapture",
            "--test-threads=1",
            "--format=terse",
        ])
        .env("NTNT_WORKER_FAULT_SOURCE", file);
    command
}

#[test]
fn serve_fixture() {
    let Some(file) = std::env::var_os("NTNT_WORKER_FAULT_SOURCE") else {
        return;
    };
    let source = crate::source::SourceFile::read(&file).unwrap();
    let parsed = source.parse().unwrap();
    let mut interpreter = Interpreter::new();
    interpreter.set_main_source_file(file.to_str().unwrap());
    // A request held by a gate must not time out before the gate opens.
    interpreter.set_request_timeout(GATE_GUARD.as_secs());
    interpreter.eval_source(&parsed).unwrap();
}

pub(super) struct StartupReports<T>(pub(super) std::sync::mpsc::Receiver<T>);

impl<T> StartupReports<T> {
    pub(super) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
        if std::env::var_os("NTNT_TEST_TRACE_STARTUP").is_none() {
            return self.0.recv_timeout(timeout);
        }
        // The isolated child's parent drives this wait, with a hang guard and
        // kill-on-drop. The CLI test exercises the real deadline separately.
        println!("WAIT_FOR_REPORT");
        let report = self
            .0
            .recv()
            .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)?;
        println!("REPORT_RECEIVED");
        Ok(report)
    }
}

#[cfg(unix)]
#[test]
fn sigterm_at_readiness_runs_shutdown_handler_once() {
    let mut server = start(
        r#"
get("/", fn(req) { text("ok") })
on_shutdown(fn() { print("SHUTDOWN_HANDLER_RAN") })
listen(0, map { "fixture": true, "readiness": "json" })
"#,
        &[("NTNT_TEST_TERM_ON_READY", "1"), ("NTNT_WORKERS", "1")],
    );
    let status = server.wait();
    let out = server.stdout();
    assert_eq!(out.matches("NTNT_READY ").count(), 1, "{out}");
    assert!(status.success(), "{status} {out} {}", server.stderr());
    assert_eq!(out.matches("SHUTDOWN_HANDLER_RAN").count(), 1, "{out}");
    assert!(!server.stderr().contains("shutdown drain exceeded"));
}

#[tokio::test]
async fn realtime_listener_is_not_bound_while_a_worker_is_still_initializing() {
    // Primary setup runs before the one-topic policy is installed. Secondary
    // setup sees the retained bus and cannot allocate the transient topic.
    let source = r#"
import { exists } from "std/fs"
import { text } from "std/http/server"
import { broadcast, sleep_ms } from "std/concurrent"
fn warmup() {
    let temporary = broadcast("transient") otherwise {
        print("WORKER_WAITING")
        while !exists("continue") { sleep_ms(10) }
        print("WORKER_RELEASED")
        return 0
    }
    return 0
}
warmup()
let bus = broadcast("ready")
get("/health", fn(req) { text("ready") })
listen(0, map { "host": "127.0.0.1", "readiness": "json", "realtime": map { "max_topics": 1 } })
"#;
    let mut server = start(
        source,
        &[
            ("NTNT_ENV", "production"),
            ("NTNT_WORKERS", "2"),
            ("NTNT_TEST_TRACE_STARTUP", "1"),
        ],
    );
    wait_for(&server, "coordinator and worker at setup gate", |server| {
        let out = server.stdout();
        assert!(!out.contains("BIND_ATTEMPT"), "early bind: {out}");
        out.contains("WORKER_WAITING") && out.contains("WAIT_FOR_REPORT")
    })
    .await;
    std::fs::write(server.dir.path().join("continue"), "").unwrap();
    let addr = server.ready();
    assert_eq!(get_body(addr, "/health").await, "ready");
    let trace = server.stdout();
    let expected = [
        "WORKER_RELEASED",
        "REPORT_RECEIVED",
        "BIND_ATTEMPT",
        "NTNT_READY ",
    ];
    let events: Vec<_> = trace
        .lines()
        .filter_map(|line| expected.into_iter().find(|name| line.starts_with(name)))
        .collect();
    assert_eq!(events, expected, "{trace}");
}

fn origin(addr: SocketAddr) -> String {
    format!("http://127.0.0.1:{}", addr.port())
}

#[allow(clippy::result_large_err)] // Test helper; the error is inspected, not propagated.
async fn connect(addr: SocketAddr, path: &str, origin: Option<&str>) -> Result<Socket, WsError> {
    let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
    }
    tokio::time::timeout(HANG_GUARD, tokio_tungstenite::connect_async(request))
        .await
        .expect("handshake timed out")
        .map(|(socket, _)| socket)
}

/// Next data message, skipping pings.
async fn next_data(socket: &mut Socket) -> Message {
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let message = socket
                .next()
                .await
                .expect("socket ended")
                .expect("socket error");
            if !matches!(message, Message::Ping(_) | Message::Pong(_)) {
                return message;
            }
        }
    })
    .await
    .expect("no message within the hang guard")
}

/// GET with one hang guard on the entire request and body.
async fn get_body(addr: SocketAddr, path: &str) -> String {
    tokio::time::timeout(HANG_GUARD, async {
        reqwest::get(format!("http://{addr}{path}"))
            .await?
            .text()
            .await
    })
    .await
    .expect("no response within the hang guard")
    .expect("request failed")
}

const STATE_RELOAD_APP: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"
fn on_message(conn, message, state) {
    if message["data"] == "slow" {
        print("SLOW_BEGIN")
        while !exists("release-slow") { sleep_ms(10) }
    }
    print("MESSAGE v1 " + state["schema"] + " " + message["data"])
    ws_send(conn, "v1:" + message["data"])
    return state
}
fn on_close(state, info) {
    print("CLOSE v1 " + state["schema"] + " " + str(info["code"]))
}
let live = ws_endpoint("live", on_message, map { "on_close": on_close, "callback_timeout_ms": 300000 })
get("/ws", fn(req) { websocket(live, map { "state": map { "schema": "old" } }) })
get("/health", fn(req) { text("ok") })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn development_reload_never_runs_new_callbacks_on_old_state() {
    // Development mode, one worker: the reload applies on the next request.
    let mut server = start(
        STATE_RELOAD_APP,
        &[("NTNT_TEST_TRACE_QUEUE", "1"), ("NTNT_WORKERS", "1")],
    );
    let addr = server.ready();
    let origin = origin(addr);
    let (mut old, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut replies = read_in_background(reader);
    old.send(Message::Text("a".into())).await.unwrap();
    assert_eq!(next_reply(&mut replies).await, Message::Text("v1:a".into()));

    // Hold the only worker. A pong following the queued message proves that
    // the owner has read it; completion of the client's send does not.
    old.send(Message::Text("slow".into())).await.unwrap();
    wait_for(&server, "callback not held", |s| {
        s.stdout().contains("SLOW_BEGIN")
    })
    .await;
    old.send(Message::Text("queued".into())).await.unwrap();
    old.send(Message::Ping(vec![42])).await.unwrap();
    assert_eq!(next_reply(&mut replies).await, Message::Pong(vec![42]));
    let app = server.dir.path().join("fixture.tnt");
    let previous = std::fs::metadata(&app).unwrap().modified().unwrap();
    std::fs::write(
        &app,
        STATE_RELOAD_APP
            .replace("v1", "v2")
            .replace("\"old\"", "\"new\""),
    )
    .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&app)
        .unwrap()
        .set_modified(previous + Duration::from_secs(2))
        .unwrap();
    let health = tokio::spawn(get_body(addr, "/health"));
    // The existing bridge trace runs after queue admission. With both kinds
    // of work available the worker takes HTTP first and reloads the code.
    wait_for(&server, "reload request not queued", |s| {
        s.stdout().lines().any(|line| line == "HTTP_QUEUED /health")
    })
    .await;
    std::fs::write(server.dir.path().join("release-slow"), "").unwrap();
    let mut frame = next_reply(&mut replies).await;
    if frame == Message::Text("v1:slow".into()) {
        frame = next_reply(&mut replies).await;
    }
    assert!(
        matches!(frame, Message::Close(Some(ref f)) if f.code == CloseCode::Restart && f.reason == "server code reloaded"),
        "{frame:?}: {}",
        server.stderr()
    );
    assert_eq!(health.await.unwrap(), "ok");

    // A new connection gets the new code and state, on_close included.
    let mut fresh = connect(addr, "/ws", Some(&origin)).await.unwrap();
    fresh.send(Message::Text("b".into())).await.unwrap();
    assert_eq!(next_data(&mut fresh).await, Message::Text("v2:b".into()));
    fresh.close(None).await.unwrap();
    wait_for(&server, "missing close callbacks", |s| {
        s.stdout().contains("CLOSE v2 new 1000")
            && s.stderr()
                .contains("on_close skipped: server code reloaded")
    })
    .await;
    // The old connection's queued message and on_close were never run on the
    // new code; the old on_close cannot run either, its code is gone.
    let stdout = server.stdout();
    assert!(!stdout.contains("v2 old"), "{stdout}");
    assert!(!stdout.contains("CLOSE v1"), "{stdout}");
    assert!(stdout.contains("MESSAGE v1 old slow"), "{stdout}");
    assert!(!stdout.contains("MESSAGE v1 old queued"), "{stdout}");
}

const RESTART_APP: &str = r#"
import { text, status, ws_endpoint, websocket, ws_send } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"
print("LOADED v1")
// Only worker 0, when it starts, evaluates what on_shutdown() is given.
let mut primary = false
fn mark_primary() {
    primary = true
    return fn() { }
}
on_shutdown(mark_primary())
fn on_message(conn, message, state) {
    print("MESSAGE v1 " + state["schema"])
    ws_send(conn, "v1:" + state["schema"])
    return state
}
let live = ws_endpoint("live", on_message, map { "callback_timeout_ms": 300000 })
get("/ws", fn(req) { websocket(live, map { "state": map { "schema": "old" } }) })
get("/version", fn(req) { text("v1") })
get("/admitted", fn(req) { text(str(test_admitted_callbacks())) })
get("/hold", fn(req) {
    let mut name = "v1-secondary"
    if primary { name = "v1-primary" }
    print("HOLD " + name)
    while !exists("release-" + name) { sleep_ms(10) }
    return text(name)
})
get("/crash", fn(req) {
    // Worker 0 serves on the main thread: a crash there ends the process.
    if primary {
        return status(409, "worker 0")
    }
    // This builtin exists only in the Rust unit-test binary.
    test_worker_panic()
})
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn worker_restarted_after_reload_takes_no_websocket_work() {
    // Reload v1 to v2 on worker 0 and keep a v2 socket open. Then, with
    // worker 0 busy, revert the file to v1 and crash worker 1: its restart
    // loads v1, which still matches the startup source. It must not run the
    // v1 callback on the v2 socket's state.
    let mut server = start(
        RESTART_APP,
        &[("NTNT_WORKERS", "2"), ("NTNT_TEST_TRACE_QUEUE", "1")],
    );
    let addr = server.ready();
    let origin = origin(addr);
    let app = server.dir.path().join("fixture.tnt");
    let started = std::fs::metadata(&app).unwrap().modified().unwrap();
    let write = |source: &str, ahead: u64| {
        std::fs::write(&app, source).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&app)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(started + Duration::from_secs(ahead)))
            .unwrap();
    };
    let holds = [
        tokio::spawn(get_body(addr, "/hold")),
        tokio::spawn(get_body(addr, "/hold")),
    ];
    wait_for(&server, "initial workers not held", |s| {
        let output = s.stdout();
        output.contains("HOLD v1-primary") && output.contains("HOLD v1-secondary")
    })
    .await;
    let release =
        |name: &str| std::fs::write(server.dir.path().join(format!("release-{name}")), "").unwrap();
    // A hot reload doesn't evaluate on_shutdown() again, so the reloaded
    // worker 0 has to be told that it is the primary.
    write(
        &RESTART_APP
            .replace("v1", "v2")
            .replace("\"old\"", "\"new\"")
            .replace("let mut primary = false", "let mut primary = true"),
        2,
    );
    release("v1-primary");
    assert_eq!(get_body(addr, "/version").await, "v2");
    let (mut fresh, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut replies = read_in_background(reader);
    fresh.send(Message::Text("x".into())).await.unwrap();
    assert_eq!(
        next_reply(&mut replies).await,
        Message::Text("v2:new".into())
    );
    let hold = tokio::spawn(get_body(addr, "/hold"));
    wait_for(&server, "primary not held", |s| {
        s.stdout().contains("HOLD v2-primary")
    })
    .await;
    write(RESTART_APP, 4);
    release("v1-secondary");
    let [one, two] = holds;
    let mut roles = [one.await.unwrap(), two.await.unwrap()];
    roles.sort();
    assert_eq!(roles, ["v1-primary", "v1-secondary"]);
    let _ = tokio::time::timeout(HANG_GUARD, reqwest::get(format!("http://{addr}/crash")))
        .await
        .expect("crash request stalled");
    wait_for(&server, "secondary never restarted", |s| {
        s.stdout().matches("LOADED v1").count() == 3
    })
    .await;
    // An HTTP response proves the restarted secondary is serving, not just
    // loading. The primary cannot answer until we release it.
    assert_eq!(get_body(addr, "/version").await, "v1");
    // A stale worker could dequeue and requeue the callback with its permit
    // intact. Inspect its actual dispatch choice after the restart as well.
    let output = server.stdout();
    let (_, restarted) = output.rsplit_once("LOADED v1").unwrap();
    assert!(
        restarted.contains("STALE_WORKER 1 callbacks=false"),
        "{output}"
    );
    fresh.send(Message::Text("y".into())).await.unwrap();
    tokio::time::timeout(HANG_GUARD, async {
        while get_body(addr, "/admitted").await != "1" {
            assert!(
                !server.stdout().contains("MESSAGE v1 new"),
                "{}",
                server.stdout()
            );
        }
    })
    .await
    .expect("callback was not admitted");
    release("v2-primary");
    assert_eq!(
        next_reply(&mut replies).await,
        Message::Text("v2:new".into())
    );
    assert_eq!(hold.await.unwrap(), "v2-primary");
    assert!(
        !server.stdout().contains("MESSAGE v1 new"),
        "{}",
        server.stdout()
    );
}

const WORKER_LOSS_APP: &str = r#"
import { text, status, ws_endpoint, websocket, ws_send } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"
import { monotonic_now } from "std/time"
fn wait_until_removed(path) {
    let deadline = monotonic_now() + GATE_GUARD_MS
    while exists(path) {
        assert(monotonic_now() < deadline)
        sleep_ms(10)
    }
}
// Absent during initial startup; a restart waits before becoming a live worker.
if exists(RESTART_BLOCK) {
    print("RESTART_WAIT")
    wait_until_removed(RESTART_BLOCK)
}
// Only worker 0, when it starts, evaluates what on_shutdown() is given.
let mut primary = false
fn mark_primary() {
    primary = true
    return fn() { }
}
on_shutdown(mark_primary())
fn slow(conn, message, state) {
    print("CALLBACK_BEGIN")
    wait_until_removed(CALLBACK_BLOCK)
    ws_send(conn, "done:" + message["data"])
    return state
}
// The longest callback deadline: the test releases callbacks on its events.
let ep = ws_endpoint("slow", slow, map { "callback_timeout_ms": 300000 })
get("/ws", fn(req) { websocket(ep) })
get("/health", fn(req) { text("ok") })
get("/crash", fn(req) {
    // Worker 0 serves on the main thread: a crash there ends the process.
    if primary {
        return status(409, "primary worker")
    }
    // This builtin exists only in the Rust unit-test binary.
    test_worker_panic()
})
if !primary { print("SECONDARY_SETUP") }
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn worker_loss_keeps_a_worker_free_for_http() {
    // Three workers share two callback slots. Hold the restarted worker in
    // setup, even past its backoff, so only one of the two live workers may
    // run a callback. The other must answer HTTP while that callback is held.
    let gates = tempfile::tempdir().unwrap();
    let restart_block = gates.path().join("restart-block");
    let callback_block = gates.path().join("callback-block");
    std::fs::write(&callback_block, b"blocked").unwrap();
    let source = WORKER_LOSS_APP
        .replace("GATE_GUARD_MS", &GATE_GUARD.as_millis().to_string())
        .replace(
            "RESTART_BLOCK",
            &serde_json::to_string(restart_block.to_str().unwrap()).unwrap(),
        )
        .replace(
            "CALLBACK_BLOCK",
            &serde_json::to_string(callback_block.to_str().unwrap()).unwrap(),
        );
    let mut server = start(&source, &[("NTNT_WORKERS", "3")]);
    let addr = server.ready();
    // All initial workers have passed setup; only a restarted one sees this.
    std::fs::write(&restart_block, b"blocked").unwrap();
    let origin = origin(addr);
    // Read in the background, so the sockets answer server pings however long
    // the test takes.
    let (mut a, a_reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut a_replies = read_in_background(a_reader);
    let (mut b, b_reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut b_replies = read_in_background(b_reader);
    // Worker 0 refuses /crash with 409: retry until another worker takes it.
    let deadline = std::time::Instant::now() + HANG_GUARD;
    loop {
        let response =
            tokio::time::timeout(HANG_GUARD, reqwest::get(format!("http://{addr}/crash"))).await;
        if !matches!(response, Ok(Ok(ref r)) if r.status() == 409) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no other worker took /crash: {}",
            server.stderr()
        );
    }
    wait_for(&server, "no worker crashed", |s| {
        s.stderr().contains("crashed (panic)")
    })
    .await;
    // Observe the restart inside its setup gate, not just the panic log. This
    // guarantees the reduced live pool even if the test was descheduled for
    // longer than the supervisor's one-second restart backoff.
    wait_for(
        &server,
        "restarted worker did not reach restart gate",
        |s| s.stdout().contains("RESTART_WAIT"),
    )
    .await;
    a.send(Message::Text("a".into())).await.unwrap();
    b.send(Message::Text("b".into())).await.unwrap();
    wait_for(&server, "no callback reached its gate", |s| {
        s.stdout().contains("CALLBACK_BEGIN")
    })
    .await;
    // Neither callbacks nor the restarted worker can unblock HTTP by finishing:
    // the parent releases both gates only after this request succeeds.
    assert_eq!(get_body(addr, "/health").await, "ok");
    assert_eq!(
        server.stdout().matches("CALLBACK_BEGIN").count(),
        1,
        "more than one callback ran with two live workers: {}",
        server.stdout()
    );
    std::fs::remove_file(&callback_block).unwrap();
    std::fs::remove_file(&restart_block).unwrap();
    assert_eq!(
        next_reply(&mut a_replies).await,
        Message::Text("done:a".into())
    );
    assert_eq!(
        next_reply(&mut b_replies).await,
        Message::Text("done:b".into())
    );
    // Initial readiness required both secondary setups. A third proves the
    // supervisor's restarted interpreter completed setup after the release.
    wait_for(&server, "restarted worker did not finish setup", |s| {
        s.stdout().matches("SECONDARY_SETUP").count() >= 3
    })
    .await;
}

const SATURATION_APP: &str = r#"
import { text, status, ws_endpoint, websocket, ws_send } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"
import { monotonic_now } from "std/time"
fn wait_until_removed(path) {
    let deadline = monotonic_now() + GATE_GUARD_MS
    while exists(path) {
        assert(monotonic_now() < deadline)
        sleep_ms(10)
    }
}
// Absent during initial startup; a restart waits before becoming a live worker.
if exists(RESTART_BLOCK) {
    print("RESTART_WAIT")
    wait_until_removed(RESTART_BLOCK)
}
// Only worker 0, when it starts, evaluates what on_shutdown() is given.
let mut primary = false
fn mark_primary() {
    primary = true
    return fn() { }
}
on_shutdown(mark_primary())
fn gated(conn, message, state) {
    let id = message["data"]
    print("CALLBACK_BEGIN " + id)
    wait_until_removed(GATES + "/" + id)
    ws_send(conn, "done:" + id)
    return state
}
// The longest callback deadline and lifetime: the test releases callbacks on
// its events, and the sockets live for the whole test.
let ep = ws_endpoint("gated", gated, map { "callback_timeout_ms": 300000, "max_lifetime_ms": 86400000 })
get("/ws", fn(req) { websocket(ep) })
get("/health", fn(req) { text("ok") })
// Admitted callback jobs. This builtin exists only in the Rust unit-test binary.
get("/admitted", fn(req) { text(str(test_admitted_callbacks())) })
// The same, for the one request that must wait for a worker.
get("/pending", fn(req) { text(str(test_admitted_callbacks())) })
get("/hold", fn(req) {
    if primary {
        return status(409, "primary worker")
    }
    print("HOLD_BEGIN")
    wait_until_removed(HOLD_BLOCK)
    return text("held")
})
get("/crash", fn(req) {
    // Worker 0 serves on the main thread: a crash there ends the process.
    if primary {
        return status(409, "primary worker")
    }
    // This builtin exists only in the Rust unit-test binary.
    test_worker_panic()
})
if !primary { print("SECONDARY_SETUP") }
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

/// Ids of the callbacks that have begun, in order.
fn begun(server: &fixture::Fixture) -> Vec<String> {
    server
        .stdout()
        .lines()
        .filter_map(|line| line.strip_prefix("CALLBACK_BEGIN "))
        .map(str::to_string)
        .collect()
}

/// Wait until `done` holds for the server. Only a hang reaches the guard.
async fn wait_for(server: &fixture::Fixture, what: &str, done: impl Fn(&fixture::Fixture) -> bool) {
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while !done(server) {
        assert!(
            std::time::Instant::now() < deadline,
            "{what}: {}\n{}",
            server.stdout(),
            server.stderr()
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn saturated_callbacks_recover_from_worker_loss_without_starving() {
    // Three workers share two callback slots, and every admission permit is
    // taken: two callbacks run while the rest wait in the queue. A worker
    // then dies. Callbacks are never preempted, so HTTP waits for one of the
    // running callbacks; the reduced pool then keeps a worker for HTTP, and
    // after the restart every queued callback runs once.
    let admitted = crate::stdlib::websocket::MAX_CALLBACK_JOBS;
    let gates = tempfile::tempdir().unwrap();
    let restart_block = gates.path().join("restart-block");
    let hold_block = gates.path().join("hold-block");
    let callback_gates = gates.path().join("callbacks");
    std::fs::create_dir(&callback_gates).unwrap();
    for i in 0..admitted {
        std::fs::write(callback_gates.join(format!("m{i}")), b"blocked").unwrap();
    }
    std::fs::write(&hold_block, b"blocked").unwrap();
    let literal = |path: &std::path::Path| serde_json::to_string(path.to_str().unwrap()).unwrap();
    let source = SATURATION_APP
        .replace("GATE_GUARD_MS", &GATE_GUARD.as_millis().to_string())
        .replace("RESTART_BLOCK", &literal(&restart_block))
        .replace("HOLD_BLOCK", &literal(&hold_block))
        .replace("GATES", &literal(&callback_gates));
    // The server reports each request it queues for the workers.
    let mut server = start(
        &source,
        &[("NTNT_WORKERS", "3"), ("NTNT_TEST_TRACE_QUEUE", "1")],
    );
    let addr = server.ready();
    // All initial workers have passed setup; only a restarted one sees this.
    std::fs::write(&restart_block, b"blocked").unwrap();
    let origin = origin(addr);
    // Handshakes need HTTP workers, so open every socket while all are free:
    // one per admission permit, and one more.
    let mut writers = Vec::new();
    let mut replies = Vec::new();
    for _ in 0..=admitted {
        let (writer, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
        writers.push(writer);
        replies.push(read_in_background(reader));
    }
    // Keep one secondary worker in an HTTP request, so the first two
    // callbacks start on the other two workers. The primary refuses /hold,
    // so retry until a secondary takes it (bounded by the wait below).
    let hold = tokio::spawn(async move {
        loop {
            let body = get_body(addr, "/hold").await;
            if body != "primary worker" {
                return body;
            }
        }
    });
    wait_for(&server, "no secondary worker began /hold", |s| {
        s.stdout().contains("HOLD_BEGIN")
    })
    .await;
    for (i, writer) in writers.iter_mut().take(admitted).enumerate() {
        writer.send(Message::Text(format!("m{i}"))).await.unwrap();
    }
    wait_for(&server, "the callback slots were not used", |s| {
        begun(s).len() >= 2
    })
    .await;
    // Released, the held worker answers HTTP while both slots are busy.
    std::fs::remove_file(&hold_block).unwrap();
    let held = tokio::time::timeout(HANG_GUARD, hold)
        .await
        .expect("/hold did not finish within the hang guard")
        .unwrap();
    assert_eq!(held, "held");
    assert_eq!(get_body(addr, "/health").await, "ok");
    // A message is admitted when its connection owner reads it, which can be
    // after the send completes. While this worker is free for HTTP, wait until
    // every message holds an admission permit: none is returned before a
    // callback gate opens, so the overload check below cannot take one.
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while get_body(addr, "/admitted").await != admitted.to_string() {
        assert!(
            std::time::Instant::now() < deadline,
            "not every message was admitted: {}",
            server.stdout()
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(begun(&server).len(), 2, "{}", server.stdout());
    // It is the only free worker, so it takes /crash.
    let crash =
        tokio::time::timeout(HANG_GUARD, reqwest::get(format!("http://{addr}/crash"))).await;
    assert!(
        !matches!(crash, Ok(Ok(ref r)) if r.status() == 409),
        "the primary worker took /crash"
    );
    wait_for(&server, "no worker crashed", |s| {
        s.stderr().contains("crashed (panic)")
    })
    .await;
    wait_for(&server, "the worker did not restart into its gate", |s| {
        s.stdout().contains("RESTART_WAIT")
    })
    .await;
    // Both live workers run callbacks, which are not preempted: a request
    // waits in the queue until one finishes (or the worker restarts). Once
    // the request is queued, release one callback. The request reports the
    // admitted jobs when it is served: one fewer, so it was served only
    // after that callback had finished.
    let pending = tokio::spawn(get_body(addr, "/pending"));
    wait_for(&server, "the request was not queued", |s| {
        s.stdout().contains("HTTP_QUEUED /pending\n")
    })
    .await;
    let running = begun(&server);
    std::fs::remove_file(callback_gates.join(&running[0])).unwrap();
    assert_eq!(
        pending.await.unwrap(),
        (admitted - 1).to_string(),
        "HTTP was answered while every live worker ran a callback"
    );
    let finished: usize = running[0][1..].parse().unwrap();
    assert_eq!(
        next_reply(&mut replies[finished]).await,
        Message::Text(format!("done:{}", running[0]))
    );
    // One more message takes the place that opened, behind the others.
    writers[admitted]
        .send(Message::Text("over".into()))
        .await
        .unwrap();
    // Two live workers keep one callback slot: the worker that finished
    // stays free for HTTP, and no queued callback starts.
    assert_eq!(get_body(addr, "/health").await, "ok");
    assert_eq!(begun(&server).len(), 2, "{}", server.stdout());
    // The restarted worker brings the second slot back: a queued callback
    // starts beside the running one, and a worker is still free for HTTP.
    std::fs::remove_file(&restart_block).unwrap();
    wait_for(&server, "the restarted worker did not finish setup", |s| {
        s.stdout().matches("SECONDARY_SETUP").count() >= 3
    })
    .await;
    wait_for(&server, "the restored slot took no queued callback", |s| {
        begun(s).len() >= 3
    })
    .await;
    assert_eq!(get_body(addr, "/health").await, "ok");
    assert_eq!(begun(&server).len(), 3, "{}", server.stdout());
    // Released, every queued callback runs exactly once.
    for i in 0..admitted {
        let _ = std::fs::remove_file(callback_gates.join(format!("m{i}")));
    }
    for (i, reply) in replies.iter_mut().enumerate().take(admitted) {
        if i != finished {
            assert_eq!(next_reply(reply).await, Message::Text(format!("done:m{i}")));
        }
    }
    assert_eq!(
        next_reply(&mut replies[admitted]).await,
        Message::Text("done:over".into())
    );
    let mut ran = begun(&server);
    ran.sort();
    let mut expected: Vec<String> = (0..admitted).map(|i| format!("m{i}")).collect();
    expected.push("over".into());
    expected.sort();
    assert_eq!(ran, expected, "every admitted callback runs once");
    // New connections are admitted and served.
    for name in ["fresh", "again"] {
        let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
        socket.send(Message::Text(name.into())).await.unwrap();
        assert_eq!(
            next_data(&mut socket).await,
            Message::Text(format!("done:{name}"))
        );
    }
}

const EDITED_APP: &str = r#"
import { text } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists, write_file } from "std/fs"
import { rule } from "./rule.tnt"
let primary = !exists("primary-started")
if primary { write_file("primary-started", "") }
get("/rule", fn(req) { text(rule()) })
get("/crash", fn(req) {
    if primary {
        // Keep this worker busy so the other one takes the next request.
        while !exists("release") { sleep_ms(10) }
        return text("primary")
    }
    test_worker_panic()
})
if !primary { print("SECOND_WORKER_LOADED") }
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn a_production_worker_never_restarts_on_edited_code() {
    let write_rule = |dir: &std::path::Path, rule: &str| {
        let code = format!("export fn rule() {{ return \"{rule}\" }}\n");
        std::fs::write(dir.join("rule.tnt"), code).unwrap();
    };
    let mut server = fixture::Fixture::start_with_command(
        EDITED_APP,
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
        |file| {
            write_rule(file.parent().unwrap(), "running");
            fault_command(file)
        },
    );
    let addr = server.ready();
    let dir = server.dir.path().to_path_buf();
    wait_for(&server, "second worker", |server| {
        server.stdout().contains("SECOND_WORKER_LOADED")
    })
    .await;
    write_rule(&dir, "edited");

    // One of these holds the primary, the other crashes the second worker.
    let crashes: Vec<_> = (0..2)
        .map(|_| tokio::spawn(reqwest::get(format!("http://{addr}/crash"))))
        .collect();
    wait_for(&server, "refusal of the edited code", |server| {
        server.stderr().contains("rule.tnt changed); not serving")
    })
    .await;
    let log = server.stderr();
    let crash = log.find("[worker 1] crashed").expect("a crash first");
    assert!(crash < log.find("rule.tnt changed").unwrap(), "{log}");
    std::fs::write(dir.join("release"), "").unwrap();
    for crash in crashes {
        let _ = tokio::time::timeout(HANG_GUARD, crash).await.unwrap();
    }
    for _ in 0..4 {
        assert_eq!(get_body(addr, "/rule").await, "running");
    }
}

#[tokio::test]
async fn a_crash_in_the_only_worker_ends_the_request_not_the_server() {
    let source = r#"
import { text } from "std/http/server"
let mut served = 0
fn crash(depth) {
    let served = "inner"
    defer print("DEFERRED")
    if depth > 0 { return crash(depth - 1) }
    test_worker_panic()
}
get("/crash", fn(req) { crash(5) })
get("/ok", fn(req) {
    served = served + 1
    return text("ok #{served}")
})
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;
    for env in [
        &[("NTNT_WORKERS", "1")][..],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "1")],
    ] {
        let mut server = start(source, env);
        let addr = server.ready();
        for round in 1..=3 {
            let crash = reqwest::get(format!("http://{addr}/crash"));
            let crash = tokio::time::timeout(HANG_GUARD, crash)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(crash.status(), 500);
            // The app's own state is still there.
            assert_eq!(get_body(addr, "/ok").await, format!("ok {round}"));
        }
        let log = server.stderr();
        assert_eq!(
            log.matches("GET /crash | crashed (panic)").count(),
            3,
            "{log}"
        );
    }
}
