//! DD-041 Slice B: application WebSocket endpoints through `ntnt run`.
#[path = "support/system_fixture.rs"]
mod fixture;
#[path = "support/websocket_reader.rs"]
mod websocket_reader;
use websocket_reader::{next_reply, read_in_background};

use fixture::HANG_GUARD;
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const APP: &str = r#"
import { text, status, ws_endpoint, websocket, ws_send, ws_close } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"

fn opened(conn, state) {
    ws_send(conn, "welcome")
    return state
}

fn counter(conn, message, state) {
    if message["kind"] == "binary" {
        ws_send(conn, message["data"])
        return state
    }
    if message["data"] == "fail" {
        return Err("boom")
    }
    if message["data"] == "bye" {
        ws_send(conn, "closing")
        ws_close(conn, 4000, "done")
        return state
    }
    if message["data"] == "slow" {
        print("SLOW_BEGIN")
        while !exists("release-slow") { sleep_ms(10) }
        print("SLOW_END")
    }
    let next = map { "count": state["count"] + 1 }
    ws_send(conn, message["data"] + ":" + str(next["count"]))
    return next
}

let counter_ws = ws_endpoint("counter", counter, map { "on_open": opened, "callback_timeout_ms": 300000 })

use_middleware(fn(req) {
    if req.path == "/private" {
        return status(401, "no")
    }
    return req
})

get("/ws", fn(req) { websocket(counter_ws, map { "state": map { "count": 0 } }) })
get("/private", fn(req) { websocket(counter_ws) })
get("/health", fn(req) { text("ok") })
get("/late", fn(req) {
    ws_endpoint("late", counter)
    return text("registered")
})
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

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

/// Pings must not reset the watchdog for a missing data or close frame.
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
    .expect("missing WebSocket message")
}

async fn close_frame(socket: &mut Socket) -> Option<(CloseCode, String)> {
    tokio::time::timeout(HANG_GUARD, async {
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Close(Some(close)) = message {
                // Flush tungstenite's automatic reply before waiting for on_close.
                let _ = socket.flush().await;
                return Some((close.code, close.reason.to_string()));
            }
        }
        None
    })
    .await
    .expect("missing close frame")
}

async fn marker(server: &fixture::Fixture, line: &str) {
    tokio::time::timeout(HANG_GUARD, async {
        while !server.stdout().lines().any(|text| text == line) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {line}: {} {}", server.stdout(), server.stderr()));
}

fn release(server: &fixture::Fixture, name: &str) {
    std::fs::write(server.dir.path().join(name), "").unwrap();
}

fn edit(path: &std::path::Path, source: String) {
    let previous = std::fs::metadata(path).unwrap().modified().unwrap();
    std::fs::write(path, source).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(previous + Duration::from_secs(2))
        .unwrap();
    assert!(std::fs::metadata(path).unwrap().modified().unwrap() > previous);
}

// These requests deliberately hold a worker until the observer releases it.
// Keep their server-side deadline outside the entire fixture watchdog.
fn held_http(source: &str) -> fixture::Fixture {
    let outer = (HANG_GUARD * 10).as_secs().to_string();
    fixture::Fixture::start(
        source,
        &["run", "--timeout", &outer],
        &[("NTNT_WORKERS", "2")],
    )
}

fn start(env: &[(&str, &str)]) -> (fixture::Fixture, SocketAddr) {
    let mut server = fixture::Fixture::start(APP, &["run"], env);
    let addr = server.ready();
    (server, addr)
}

#[tokio::test]
async fn endpoint_keeps_state_in_order_across_two_workers() {
    let (_server, addr) = start(&[("NTNT_WORKERS", "2")]);
    let origin = origin(addr);
    let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
    assert_eq!(
        next_data(&mut socket).await,
        Message::Text("welcome".into())
    );
    for i in 1..=12 {
        socket.send(Message::Text(format!("m{i}"))).await.unwrap();
        // Keep at most a few unanswered so the inbox limit is not the subject.
        if i % 3 == 0 {
            for j in i - 2..=i {
                assert_eq!(
                    next_data(&mut socket).await,
                    Message::Text(format!("m{j}:{j}"))
                );
            }
        }
    }
    socket.send(Message::Binary(vec![0, 7, 255])).await.unwrap();
    assert_eq!(
        next_data(&mut socket).await,
        Message::Binary(vec![0, 7, 255])
    );
    // A second connection has its own state.
    let mut other = connect(addr, "/ws", Some(&origin)).await.unwrap();
    assert_eq!(next_data(&mut other).await, Message::Text("welcome".into()));
    other.send(Message::Text("x".into())).await.unwrap();
    assert_eq!(next_data(&mut other).await, Message::Text("x:1".into()));
}

/// The callback places are shared. One visitor holding all of them makes others
/// wait, and used to get them disconnected.
#[tokio::test]
async fn a_message_waits_when_all_callback_places_are_taken() {
    let (server, addr) = start(&[("NTNT_WORKERS", "2")]);
    let origin = origin(addr);
    let mut sockets = Vec::new();
    for n in 0..70 {
        let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
        // Later ones can't open until a place is free either.
        if n < 60 {
            assert_eq!(
                next_data(&mut socket).await,
                Message::Text("welcome".into())
            );
        }
        sockets.push(socket);
    }
    for socket in &mut sockets {
        socket.send(Message::Text("slow".into())).await.unwrap();
        // The pong comes after the message was taken in.
        socket.send(Message::Ping(vec![1])).await.unwrap();
        tokio::time::timeout(HANG_GUARD, async {
            loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Pong(_) => break,
                    Message::Close(close) => panic!("closed: {close:?}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
    }
    release(&server, "release-slow");
    for socket in &mut sockets {
        loop {
            match next_data(socket).await {
                Message::Text(text) if text == "welcome" => {}
                reply => {
                    assert_eq!(reply, Message::Text("slow:1".into()));
                    break;
                }
            }
        }
    }
}

#[tokio::test]
async fn application_close_and_callback_error_close_the_socket() {
    let (_server, addr) = start(&[]);
    let origin = origin(addr);
    let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
    assert_eq!(
        next_data(&mut socket).await,
        Message::Text("welcome".into())
    );
    socket.send(Message::Text("bye".into())).await.unwrap();
    // Queued messages are written before the application's close frame.
    assert_eq!(
        next_data(&mut socket).await,
        Message::Text("closing".into())
    );
    assert_eq!(
        close_frame(&mut socket).await,
        Some((CloseCode::from(4000), "done".to_string()))
    );

    let mut failing = connect(addr, "/ws", Some(&origin)).await.unwrap();
    assert_eq!(
        next_data(&mut failing).await,
        Message::Text("welcome".into())
    );
    failing.send(Message::Text("fail".into())).await.unwrap();
    assert_eq!(
        close_frame(&mut failing).await.map(|(code, _)| code),
        Some(CloseCode::Error)
    );
}

#[tokio::test]
async fn a_failed_callback_leaves_no_transaction_for_the_next_one() {
    let mut server = fixture::Fixture::start(
        r#"
import { websocket, ws_endpoint, ws_send } from "std/http/server"
import { begin, connect, rollback } from "std/db/sqlite"
let db = unwrap(connect(":memory:"))
let endpoint = ws_endpoint("db", fn(conn, message, state) {
    unwrap(begin(db))
    if message["data"] == "fail" { unwrap(Err("boom")) }
    rollback(db)
    ws_send(conn, "began")
    return state
})
get("/ws", fn(req) { websocket(endpoint) })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#,
        &["run"],
        &[("NTNT_WORKERS", "1")],
    );
    let addr = server.ready();
    let origin = origin(addr);
    let mut failing = connect(addr, "/ws", Some(&origin)).await.unwrap();
    failing.send(Message::Text("fail".into())).await.unwrap();
    assert_eq!(
        close_frame(&mut failing).await.map(|(code, _)| code),
        Some(CloseCode::Error)
    );
    let mut next = connect(addr, "/ws", Some(&origin)).await.unwrap();
    next.send(Message::Text("ok".into())).await.unwrap();
    assert_eq!(next_data(&mut next).await, Message::Text("began".into()));
    assert!(
        server
            .stderr()
            .contains("[WARN] websocket db | ended with an open database transaction"),
        "{}",
        server.stderr()
    );
}

#[tokio::test]
async fn denials_foreign_origins_and_late_registration_open_nothing() {
    let (server, addr) = start(&[]);
    let origin = origin(addr);
    match connect(addr, "/private", Some(&origin)).await {
        Err(WsError::Http(response)) => assert_eq!(response.status().as_u16(), 401),
        other => panic!("expected 401, got {other:?}"),
    }
    for bad in [Some("http://evil.test"), Some("null"), None] {
        match connect(addr, "/ws", bad).await {
            Err(WsError::Http(response)) => {
                assert_eq!(response.status().as_u16(), 403, "{bad:?}")
            }
            other => panic!("expected 403 for {bad:?}, got {other:?}"),
        }
    }
    let late = reqwest::Client::new()
        .get(format!("http://{addr}/late"))
        .timeout(HANG_GUARD)
        .send()
        .await
        .unwrap();
    assert_eq!(late.status().as_u16(), 500);
    assert!(
        server
            .stderr()
            .contains("ws_endpoint() can only be called during application setup"),
        "{}",
        server.stderr()
    );
}

#[tokio::test]
async fn busy_callback_does_not_block_http_and_floods_are_refused() {
    let (server, addr) = start(&[("NTNT_WORKERS", "2")]);
    let origin = origin(addr);
    let (mut socket, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut socket_replies = read_in_background(reader);
    assert_eq!(
        next_reply(&mut socket_replies).await,
        Message::Text("welcome".into())
    );
    socket.send(Message::Text("slow".into())).await.unwrap();
    marker(&server, "SLOW_BEGIN").await;
    assert_eq!(get_body(addr, "/health").await, "ok");
    // The running callback cannot drain the four waiting messages.
    for i in 0..5 {
        socket.send(Message::Text(format!("f{i}"))).await.unwrap();
    }
    let frame = next_reply(&mut socket_replies).await;
    assert!(
        matches!(frame, Message::Close(Some(ref f)) if f.code == CloseCode::Policy && f.reason == "too many unprocessed messages"),
        "{frame:?}"
    );
    assert!(!server.stdout().contains("SLOW_END"));
    release(&server, "release-slow");
    marker(&server, "SLOW_END").await;
}

#[tokio::test]
async fn production_requires_trusted_origins() {
    let mut missing = fixture::Fixture::start(APP, &["run"], &[("NTNT_ENV", "production")]);
    assert!(!missing.wait().success());
    assert!(
        missing
            .stderr()
            .contains("set SITE_URL or pass the `origins` option"),
        "{}",
        missing.stderr()
    );

    let (_server, addr) = start(&[
        ("NTNT_ENV", "production"),
        ("NTNT_WORKERS", "2"),
        ("SITE_URL", "https://app.example.com/"),
    ]);
    let mut socket = connect(addr, "/ws", Some("https://app.example.com"))
        .await
        .unwrap();
    assert_eq!(
        next_data(&mut socket).await,
        Message::Text("welcome".into())
    );
    match connect(addr, "/ws", Some(&origin(addr))).await {
        Err(WsError::Http(response)) => assert_eq!(response.status().as_u16(), 403),
        other => panic!("loopback must not be trusted in production: {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_closes_open_sockets_with_going_away() {
    let (mut server, addr) = start(&[("NTNT_WORKERS", "2")]);
    let origin = origin(addr);
    let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
    assert_eq!(
        next_data(&mut socket).await,
        Message::Text("welcome".into())
    );
    unsafe {
        libc::kill(server.child.id() as i32, libc::SIGTERM);
    }
    assert_eq!(
        close_frame(&mut socket).await.map(|(code, _)| code),
        Some(CloseCode::Away)
    );
    let status = tokio::task::spawn_blocking(move || {
        let status = server.wait();
        (status, server)
    })
    .await
    .unwrap()
    .0;
    assert!(status.success(), "server did not exit cleanly: {status:?}");
}

/// GET `path` with a deadline on the whole request and body.
async fn get_body(addr: SocketAddr, path: &str) -> String {
    tokio::time::timeout(HANG_GUARD, async move {
        reqwest::get(format!("http://{addr}{path}"))
            .await?
            .text()
            .await
    })
    .await
    .expect("no response within the hang guard")
    .expect("request failed")
}

const LIFETIME_APP: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
fn echo(conn, message, state) {
    ws_send(conn, message["data"])
    return state
}
fn closed(state, info) {
    print("CLOSED " + str(info["code"]) + " " + info["reason"])
}
let short = ws_endpoint("short", echo, map { "max_lifetime_ms": 1200, "on_close": closed })
let normal = ws_endpoint("normal", echo)
get("/ws", fn(req) {
    print("HANDSHAKE")
    if (req.query_params["again"] ?? "0") == "1" { return websocket(normal) }
    return websocket(short)
})
get("/health", fn(req) { text("ok") })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn connection_closes_at_its_lifetime_limit() {
    let mut server = fixture::Fixture::start(LIFETIME_APP, &["run"], &[("NTNT_WORKERS", "2")]);
    let addr = server.ready();
    let origin = origin(addr);
    let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
    // This connection has one job: reach expiry. No send must beat its timer.
    assert_eq!(
        close_frame(&mut socket).await,
        Some((CloseCode::Away, "connection lifetime reached".to_string()))
    );
    marker(&server, "CLOSED 1001 connection lifetime reached").await;
    let mut again = connect(addr, "/ws?again=1", Some(&origin)).await.unwrap();
    assert_eq!(
        server
            .stdout()
            .lines()
            .filter(|line| *line == "HANDSHAKE")
            .count(),
        2
    );
    again.send(Message::Text("back".into())).await.unwrap();
    assert_eq!(next_data(&mut again).await, Message::Text("back".into()));
}

#[test]
fn lifetime_must_be_finite_and_in_range() {
    let mut app = fixture::Fixture::start(
        r#"
import { text, ws_endpoint } from "std/http/server"
let forever = ws_endpoint("forever", fn(conn, message, state) { state }, map { "max_lifetime_ms": 0 })
get("/", fn(req) { text("ok") })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#,
        &["run"],
        &[],
    );
    // wait() has a deadline: if validation accepted 0, the server would keep
    // serving, and the test fails (and the fixture kills it) instead of hanging.
    let status = app.wait();
    let stderr = app.stderr();
    assert!(!status.success(), "{stderr}");
    assert!(
        stderr.contains("connections are never unlimited"),
        "{stderr}"
    );
}

const RELOAD_APP_V1: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
fn echo(conn, message, state) {
    ws_send(conn, "v1:" + message["data"])
    return state
}
let live = ws_endpoint("live", echo)
get("/ws", fn(req) { websocket(live) })
get("/health", fn(req) { text("ok") })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn development_reload_closes_open_sockets_and_new_ones_use_new_code() {
    // Development mode, one worker: hot reload applies on the next request.
    let mut server = fixture::Fixture::start(RELOAD_APP_V1, &["run"], &[]);
    let addr = server.ready();
    let origin = origin(addr);
    let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
    socket.send(Message::Text("a".into())).await.unwrap();
    assert_eq!(next_data(&mut socket).await, Message::Text("v1:a".into()));

    edit(
        &server.dir.path().join("fixture.tnt"),
        RELOAD_APP_V1.replace("v1:", "v2:"),
    );
    assert_eq!(get_body(addr, "/health").await, "ok");

    assert_eq!(
        close_frame(&mut socket).await,
        Some((CloseCode::Restart, "server code reloaded".to_string())),
        "{}",
        server.stderr()
    );
    let mut fresh = connect(addr, "/ws", Some(&origin)).await.unwrap();
    fresh.send(Message::Text("b".into())).await.unwrap();
    assert_eq!(next_data(&mut fresh).await, Message::Text("v2:b".into()));
}

const ROUTE_RELOAD_APP: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
fn echo(conn, message, state) {
    ws_send(conn, message["data"])
    return state
}
let live = ws_endpoint("live", echo)
get("/ws", fn(req) { websocket(live) })
routes("ROUTES_DIR")
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn editing_a_route_file_in_place_closes_open_sockets() {
    let routes = tempfile::tempdir().unwrap();
    let page = routes.path().join("page.tnt");
    // The explicit import keeps this test independent of how a reloaded route
    // gets the prelude (#357, fixed in #358).
    let route = |version: &str| {
        format!(
            "import {{ text }} from \"std/http/server\"\nexport fn get(req) {{\n    return text(\"{version}\")\n}}\n"
        )
    };
    std::fs::write(&page, route("route-v1")).unwrap();
    // Forward slashes keep a Windows path valid inside the string literal.
    let dir = routes.path().to_string_lossy().replace('\\', "/");
    let mut server =
        fixture::Fixture::start(&ROUTE_RELOAD_APP.replace("ROUTES_DIR", &dir), &["run"], &[]);
    let addr = server.ready();
    let origin = origin(addr);
    let http = reqwest::Client::builder()
        .timeout(HANG_GUARD)
        .build()
        .unwrap();
    let get_page = || async {
        http.get(format!("http://{addr}/page"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    assert_eq!(get_page().await, "route-v1", "{}", server.stderr());
    let mut socket = connect(addr, "/ws", Some(&origin)).await.unwrap();
    socket.send(Message::Text("a".into())).await.unwrap();
    assert_eq!(next_data(&mut socket).await, Message::Text("a".into()));

    // Edit the existing route file in place (its directory does not change).
    edit(&page, route("route-v2"));
    assert_eq!(get_page().await, "route-v2", "{}", server.stderr());
    assert_eq!(
        close_frame(&mut socket).await,
        Some((CloseCode::Restart, "server code reloaded".to_string())),
        "{}",
        server.stderr()
    );
}

const STALE_WORKER_APP: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
import { exists } from "std/fs"
import { sleep_ms } from "std/concurrent"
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
let live = ws_endpoint("live", on_message)
get("/ws", fn(req) { websocket(live, map { "state": map { "schema": "old" } }) })
get("/version", fn(req) { text("v1") })
get("/hold", fn(req) {
    let mut name = "v1-secondary"
    if primary { name = "v1-primary" }
    print("HOLD " + name)
    while !exists("release-" + name) { sleep_ms(10) }
    return text(name)
})
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn stale_development_worker_never_mixes_old_and_new_code() {
    // Two development workers: only worker 0 reloads, so worker 1 keeps the
    // old code until it restarts. Old state must never reach the new
    // callbacks, and new state must never reach the old ones.
    let mut server = held_http(STALE_WORKER_APP);
    let addr = server.ready();
    let origin = origin(addr);
    let app = server.dir.path().join("fixture.tnt");
    // Park both workers. Release only the primary for the reload and the
    // fresh handshake, then only the stale secondary for the old handshake.
    let holds = [
        tokio::spawn(get_body(addr, "/hold")),
        tokio::spawn(get_body(addr, "/hold")),
    ];
    marker(&server, "HOLD v1-primary").await;
    marker(&server, "HOLD v1-secondary").await;
    // A reload does not evaluate on_shutdown() again, so give the primary its role.
    edit(
        &app,
        STALE_WORKER_APP
            .replace("v1", "v2")
            .replace("\"old\"", "\"new\"")
            .replace("let mut primary = false", "let mut primary = true"),
    );
    release(&server, "release-v1-primary");
    assert_eq!(get_body(addr, "/version").await, "v2");
    let (mut fresh, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut fresh_replies = read_in_background(reader);
    fresh.send(Message::Text("x".into())).await.unwrap();
    assert_eq!(
        next_reply(&mut fresh_replies).await,
        Message::Text("v2:new".into())
    );
    let primary = tokio::spawn(get_body(addr, "/hold"));
    marker(&server, "HOLD v2-primary").await;
    release(&server, "release-v1-secondary");
    let mut old = connect(addr, "/ws", Some(&origin)).await.unwrap();
    assert_eq!(
        close_frame(&mut old).await,
        Some((CloseCode::Restart, "server code reloaded".into()))
    );
    release(&server, "release-v2-primary");
    assert_eq!(primary.await.unwrap(), "v2-primary");
    let [one, two] = holds;
    let mut roles = [one.await.unwrap(), two.await.unwrap()];
    roles.sort();
    assert_eq!(roles, ["v1-primary", "v1-secondary"]);
    fresh.send(Message::Text("again".into())).await.unwrap();
    assert_eq!(
        next_reply(&mut fresh_replies).await,
        Message::Text("v2:new".into())
    );
    let stdout = server.stdout();
    assert!(
        !stdout.contains("MESSAGE v2 old") && !stdout.contains("MESSAGE v1 new"),
        "{stdout}"
    );
}

#[test]
fn ntnt_test_reports_websocket_as_unsupported() {
    let source = r#"
import { ws_endpoint, websocket } from "std/http/server"
let echo = ws_endpoint("echo", fn(conn, message, state) { state })
get("/ws", fn(req) { websocket(echo) })
listen(8080)
"#;
    let mut app = fixture::Fixture::start(source, &["test", "--get", "/ws", "--port", "0"], &[]);
    assert!(!app.wait().success());
    let stdout = app.stdout();
    assert!(stdout.contains("501"), "{stdout}{}", app.stderr());
    assert!(
        stdout.contains("websocket() requires the async HTTP server"),
        "{stdout}"
    );
}

#[test]
fn ntnt_test_rejects_request_time_registration() {
    // Same setup-only rule as the async server, including through an alias.
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app.tnt");
    std::fs::write(
        &app,
        r#"
import { text, ws_endpoint } from "std/http/server"
import { ws_endpoint as register } from "std/http/server"
get("/late", fn(req) {
    ws_endpoint("late", fn(conn, message, state) { state })
    return text("registered")
})
get("/alias", fn(req) {
    register("alias", fn(conn, message, state) { state })
    return text("registered")
})
listen(8080)
"#,
    )
    .unwrap();
    for path in ["/late", "/alias"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["test"])
            .arg(&app)
            .args(["--get", path, "--port", "0"])
            .env_remove("NTNT_ENV")
            .output()
            .unwrap();
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains("[RESPONSE] 500"), "{path}: {all}");
        assert!(
            all.contains("can only be called during application setup"),
            "{path}: {all}"
        );
    }
}

#[test]
fn production_set_by_load_env_after_caching_dev_mode_still_requires_origins() {
    // An `otherwise` that catches an error caches the mode before load_env
    // sets production.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mode.env"), "NTNT_ENV=production\n").unwrap();
    std::fs::write(
        dir.path().join("app.tnt"),
        r#"
import { text, ws_endpoint } from "std/http/server"
import { load_env } from "std/env"
fn warm() {
    let z = (1 / 0) otherwise { return 0 }
    return z
}
let w = warm()
load_env("mode.env")
let chat = ws_endpoint("chat", fn(conn, message, state) { state })
get("/", fn(req) { text("ok") })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#,
    )
    .unwrap();
    let mut server = fixture::Fixture::start_with_command("", &[], |_| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command
            .current_dir(dir.path())
            .args(["run", "app.tnt"])
            .env_remove("SITE_URL");
        command
    });
    let status = server.wait();
    let stderr = server.stderr();
    assert!(!status.success(), "{stderr}");
    assert!(
        stderr.contains("set SITE_URL or pass the `origins` option"),
        "{stderr}"
    );
}

const SCHEDULING_APP: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"
fn echo(conn, message, state) {
    ws_send(conn, message["data"])
    return state
}
let fast = ws_endpoint("fast", echo)
get("/ws", fn(req) { websocket(fast) })
get("/slow", fn(req) {
    print("HTTP_BEGIN")
    while !exists("release-http") { sleep_ms(10) }
    return text("slow done")
})
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn released_callback_slot_wakes_an_idle_worker() {
    // Two workers, one callback slot. When the slot holder takes a long HTTP
    // request it must hand the slot to the idle worker, so a callback runs
    // while that request is still in progress, without any other request.
    // The scheduler test separately forces the slot-return and lost-wakeup orders.
    let mut server = held_http(SCHEDULING_APP);
    let addr = server.ready();
    let origin = origin(addr);
    let (mut socket, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut socket_replies = read_in_background(reader);
    socket.send(Message::Text("warm".into())).await.unwrap();
    assert_eq!(
        next_reply(&mut socket_replies).await,
        Message::Text("warm".into())
    );
    let slow = tokio::spawn(get_body(addr, "/slow"));
    marker(&server, "HTTP_BEGIN").await;
    socket.send(Message::Text("during".into())).await.unwrap();
    assert_eq!(
        next_reply(&mut socket_replies).await,
        Message::Text("during".into())
    );
    release(&server, "release-http");
    assert_eq!(slow.await.unwrap(), "slow done");
}

const PARALLEL_APP: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
import { sleep_ms } from "std/concurrent"
import { exists } from "std/fs"
fn slow(conn, message, state) {
    print("BEGIN " + message["data"])
    while !exists("release-both") { sleep_ms(10) }
    ws_send(conn, "done:" + message["data"])
    return state
}
let ep = ws_endpoint("slow", slow, map { "callback_timeout_ms": 300000 })
get("/ws", fn(req) { websocket(ep) })
get("/health", fn(req) { text("ok") })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

#[tokio::test]
async fn callback_slots_scale_with_live_workers() {
    // Three live workers: two may run callbacks at once, one stays for HTTP.
    // Two slow callbacks on different sockets must overlap, and HTTP must
    // still answer while they run.
    let mut server = fixture::Fixture::start(PARALLEL_APP, &["run"], &[("NTNT_WORKERS", "3")]);
    let addr = server.ready();
    let origin = origin(addr);
    let (mut a, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut a_replies = read_in_background(reader);
    let (mut b, reader) = connect(addr, "/ws", Some(&origin)).await.unwrap().split();
    let mut b_replies = read_in_background(reader);
    a.send(Message::Text("a".into())).await.unwrap();
    b.send(Message::Text("b".into())).await.unwrap();
    marker(&server, "BEGIN a").await;
    marker(&server, "BEGIN b").await;
    assert_eq!(get_body(addr, "/health").await, "ok");
    release(&server, "release-both");
    assert_eq!(
        next_reply(&mut a_replies).await,
        Message::Text("done:a".into())
    );
    assert_eq!(
        next_reply(&mut b_replies).await,
        Message::Text("done:b".into())
    );
}

const BROADCAST_APP: &str = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
import { broadcast, publish } from "std/concurrent"
let feed = broadcast("feed", map { "capacity": 4 })
fn on_message(conn, message, state) {
    ws_send(conn, "echo:" + message["data"])
    return state
}
let live = ws_endpoint("live", on_message)
get("/ws", fn(req) { websocket(live, map { "source": feed }) })
get("/pub", fn(req) {
    let n = int(req.query_params["n"] ?? "0") ?? 0
    let pad = req.query_params["pad"] ?? ""
    let res = publish(feed, map { "n": n, "pad": pad }, map { "event": "tick", "id": n })
    return text(str(is_ok(res)))
})
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

async fn publish_n(addr: SocketAddr, n: usize, pad: usize) {
    let body = get_body(addr, &format!("/pub?n={n}&pad={}", "x".repeat(pad))).await;
    assert_eq!(body, "true");
}

#[tokio::test]
async fn broadcast_source_reaches_every_socket_across_workers() {
    let mut server = fixture::Fixture::start(BROADCAST_APP, &["run"], &[("NTNT_WORKERS", "2")]);
    let addr = server.ready();
    let origin = origin(addr);
    let mut sockets = Vec::new();
    for _ in 0..4 {
        sockets.push(connect(addr, "/ws", Some(&origin)).await.unwrap());
    }
    // A round trip proves each owner is running (and subscribed) first.
    for socket in &mut sockets {
        socket.send(Message::Text("hi".into())).await.unwrap();
        assert_eq!(next_data(socket).await, Message::Text("echo:hi".into()));
    }
    for n in 1..=3 {
        publish_n(addr, n, 0).await;
    }
    for socket in &mut sockets {
        for n in 1..=3 {
            // The published JSON value only; SSE event/id metadata is not added.
            assert_eq!(
                next_data(socket).await,
                Message::Text(format!(r#"{{"n":{n},"pad":""}}"#))
            );
        }
    }
    // Callbacks and the source share one ordered connection.
    sockets[0]
        .send(Message::Text("after".into()))
        .await
        .unwrap();
    assert_eq!(
        next_data(&mut sockets[0]).await,
        Message::Text("echo:after".into())
    );
}

#[tokio::test]
async fn closed_socket_releases_its_source_before_on_close_returns() {
    // Each publish needs the entire budget. Even one event retained by the
    // closed socket makes the next publish fail, not just a sufficiently large burst.
    let payload = "x".repeat(512 - b"data: \"\"\n\n".len());
    let source = r#"
import { text, ws_endpoint, websocket, ws_send } from "std/http/server"
import { broadcast, publish, sleep_ms } from "std/concurrent"
import { exists } from "std/fs"
let feed = broadcast("feed", map { "capacity": 4 })
fn on_message(conn, message, state) {
    ws_send(conn, message["data"])
    return state
}
fn closed(state, info) {
    print("SOURCE_CLOSE_BEGIN")
    while !exists("release-close") { sleep_ms(10) }
    print("SOURCE_CLOSE_END")
}
let live = ws_endpoint("live", on_message, map { "on_close": closed, "callback_timeout_ms": 300000 })
get("/ws", fn(req) { websocket(live, map { "source": feed }) })
get("/probe", fn(req) {
    for n in 0..3 {
        let queued = publish(feed, "FULL_BUDGET_PAYLOAD") otherwise { return text(err) }
    }
    return text("released")
})
listen(0, map {
    "fixture": true, "readiness": "json",
    "realtime": map { "max_event_bytes": 512, "max_payload_bytes": 512 }
})
"#
    .replace("FULL_BUDGET_PAYLOAD", &payload);
    for workers in ["2", "3"] {
        let mut server = fixture::Fixture::start(&source, &["run"], &[("NTNT_WORKERS", workers)]);
        let addr = server.ready();
        assert_eq!(get_body(addr, "/probe").await, "released");
        let mut socket = connect(addr, "/ws", Some(&origin(addr))).await.unwrap();
        // The round trip proves the connection has subscribed before it closes.
        socket.send(Message::Text("hi".into())).await.unwrap();
        assert_eq!(next_data(&mut socket).await, Message::Text("hi".into()));
        socket.close(None).await.unwrap();
        let _ = close_frame(&mut socket).await;
        marker(&server, "SOURCE_CLOSE_BEGIN").await;
        assert_eq!(
            get_body(addr, "/probe").await,
            "released",
            "{}",
            server.stderr()
        );
        assert!(!server.stdout().contains("SOURCE_CLOSE_END"));
        release(&server, "release-close");
        marker(&server, "SOURCE_CLOSE_END").await;
    }
}

#[tokio::test]
async fn oversized_broadcast_closes_websocket_with_1009_but_still_reaches_sse() {
    let source = r#"
import { text, ws_endpoint, websocket, ws_send, sse } from "std/http/server"
import { broadcast, publish } from "std/concurrent"
import { repeat } from "std/string"
let feed = broadcast("feed", map { "capacity": 4 })
fn on_message(conn, message, state) {
    ws_send(conn, message["data"])
    return state
}
let live = ws_endpoint("live", on_message)
get("/ws", fn(req) { websocket(live, map { "source": feed }) })
get("/sse", fn(req) { sse(feed) })
get("/pub", fn(req) {
    let size = int(req.query_params["size"] ?? "0") ?? 0
    return text(str(is_ok(publish(feed, repeat("x", size)))))
})
listen(0, map {
    "fixture": true, "readiness": "json",
    "realtime": map { "max_event_bytes": 1048576 }
})
"#;
    let limit = ntnt::stdlib::websocket::OUTBOX_BYTES;
    for workers in ["1", "2"] {
        let mut server = fixture::Fixture::start(source, &["run"], &[("NTNT_WORKERS", workers)]);
        let addr = server.ready();
        let http = reqwest::Client::builder()
            .timeout(HANG_GUARD)
            .build()
            .unwrap();
        let mut sse = http.get(format!("http://{addr}/sse")).send().await.unwrap();
        assert_eq!(sse.status().as_u16(), 200);
        // JSON adds two quote bytes. Test the exact message limit, one byte
        // above it (still below the codec write buffer), and above that buffer.
        for size in [limit - 2, limit - 1, 400_000] {
            let mut socket = connect(addr, "/ws", Some(&origin(addr))).await.unwrap();
            socket.send(Message::Text("ready".into())).await.unwrap();
            assert_eq!(next_data(&mut socket).await, Message::Text("ready".into()));
            let published = http
                .get(format!("http://{addr}/pub?size={size}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(published, "true", "{}", server.stderr());
            let json = format!("\"{}\"", "x".repeat(size));
            if json.len() <= limit {
                assert_eq!(next_data(&mut socket).await, Message::Text(json.clone()));
                socket.close(None).await.unwrap();
            } else {
                match next_data(&mut socket).await {
                    Message::Close(Some(frame)) => {
                        assert_eq!(frame.code, CloseCode::Size);
                        assert_eq!(frame.reason, "message too large");
                    }
                    Message::Text(text) => {
                        panic!("forwarded an oversized {} byte message", text.len())
                    }
                    other => panic!("expected a 1009 close, got {other:?}"),
                }
                // Flush the peer's automatic close reply.
                socket.flush().await.unwrap();
            }
            let expected = format!("data: {json}\n\n");
            let mut received = Vec::new();
            tokio::time::timeout(HANG_GUARD, async {
                while !received
                    .windows(expected.len())
                    .any(|w| w == expected.as_bytes())
                {
                    let chunk = sse.chunk().await.unwrap().expect("SSE stream ended");
                    received.extend_from_slice(&chunk);
                    assert!(received.len() < 2 * 1024 * 1024, "unexpected SSE data");
                }
            })
            .await
            .expect("broadcast did not reach SSE");
        }
        assert!(
            server.stderr().contains("broadcast message too large"),
            "{}",
            server.stderr()
        );
    }
}

#[tokio::test]
async fn healthy_sockets_receive_large_broadcasts_in_order() {
    let mut server = fixture::Fixture::start(BROADCAST_APP, &["run"], &[("NTNT_WORKERS", "2")]);
    let addr = server.ready();
    let mut socket = connect(addr, "/ws", Some(&origin(addr))).await.unwrap();
    socket.send(Message::Text("hi".into())).await.unwrap();
    assert_eq!(
        next_data(&mut socket).await,
        Message::Text("echo:hi".into())
    );
    // Acknowledge each event rather than assuming the OS socket buffer size.
    // The owner test separately holds one subscriber behind a full ring.
    let pad = "x".repeat(48 * 1024);
    for n in 1..=120 {
        publish_n(addr, n, pad.len()).await;
        assert_eq!(
            next_data(&mut socket).await,
            Message::Text(format!(r#"{{"n":{n},"pad":"{pad}"}}"#))
        );
    }
}

/// Keep the example and its assets together, changing only listener options.
/// The child owns the port from bind through shutdown; probing and releasing a
/// candidate port lets a competing process bind before the example starts.
struct Example {
    server: fixture::Fixture,
    addr: SocketAddr,
}

impl Example {
    fn start() -> Self {
        let source = include_str!("../examples/websocket_demo/server.tnt")
            .trim_end()
            .strip_suffix(r#"listen(int(get_env("PORT") ?? "8080") ?? 8080)"#)
            .expect("websocket demo listener changed");
        let source =
            format!(r#"{source}listen(0, map {{ "fixture": true, "readiness": "json" }})"#);
        let mut server = fixture::Fixture::start_with_command(&source, &[], |script| {
            let public = script.parent().unwrap().join("public");
            std::fs::create_dir(&public).unwrap();
            std::fs::write(
                public.join("app.js"),
                include_bytes!("../examples/websocket_demo/public/app.js"),
            )
            .unwrap();
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
            command.arg("run").arg(script).env_remove("SITE_URL");
            command
        });
        let addr = server.ready();
        Self { server, addr }
    }

    fn log(&self) -> String {
        format!("{} {}", self.server.stdout(), self.server.stderr())
    }
}

#[tokio::test]
async fn websocket_example_echo_auth_and_feed_work_end_to_end() {
    let example = Example::start();
    // Each request and handshake has its own limit, and the whole flow has a
    // deadline, so a server that accepts connections and then stops answering
    // fails the test instead of hanging it.
    if tokio::time::timeout(Duration::from_secs(90), example_flow(&example))
        .await
        .is_err()
    {
        panic!("example flow exceeded 90s: {}", example.log());
    }
}

async fn example_flow(example: &Example) {
    let addr = example.addr;
    let origin = origin(addr);
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HANG_GUARD)
        .build()
        .unwrap();

    // The page and its script are served.
    let page = http.get(format!("http://{addr}/")).send().await.unwrap();
    assert_eq!(page.status().as_u16(), 200, "{}", example.log());
    let script = http
        .get(format!("http://{addr}/static/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(script.status().as_u16(), 200);
    assert!(script.text().await.unwrap().contains("new WebSocket"));

    // Public echo keeps per-connection state.
    let mut echo = connect(addr, "/ws/echo", Some(&origin)).await.unwrap();
    echo.send(Message::Text("hi".into())).await.unwrap();
    assert_eq!(next_data(&mut echo).await, Message::Text("#1 hi".into()));
    echo.send(Message::Text("again".into())).await.unwrap();
    assert_eq!(next_data(&mut echo).await, Message::Text("#2 again".into()));
    // A maximum-size message is accepted, but "#3 " pushes the echo over the
    // send limit: the example refuses it out loud and keeps the count.
    echo.send(Message::Text("x".repeat(64 * 1024)))
        .await
        .unwrap();
    assert_eq!(
        next_data(&mut echo).await,
        Message::Text("not echoed: message too large".into())
    );
    echo.send(Message::Text("after".into())).await.unwrap();
    assert_eq!(next_data(&mut echo).await, Message::Text("#3 after".into()));

    // The feed refuses anonymous clients with ordinary HTTP.
    match connect(addr, "/ws/feed", Some(&origin)).await {
        Err(WsError::Http(response)) => assert_eq!(response.status().as_u16(), 401),
        other => panic!("expected 401, got {other:?}"),
    }

    // Sign in and keep the session cookie.
    let login = http
        .post(format!("http://{addr}/login"))
        .form(&[("email", "demo@example.com"), ("password", "demo-password")])
        .send()
        .await
        .unwrap();
    // Success and failure both redirect; only success goes to "/".
    assert!(login.status().is_redirection(), "{}", example.log());
    assert_eq!(
        login
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some("/"),
        "login failed: {}",
        example.log()
    );
    let cookie: String = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap().to_string())
        .collect::<Vec<_>>()
        .join("; ");
    assert!(!cookie.is_empty(), "no session cookie");

    let mut request = format!("ws://{addr}/ws/feed")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("origin", origin.parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    let (mut feed, _) = tokio::time::timeout(HANG_GUARD, tokio_tungstenite::connect_async(request))
        .await
        .expect("feed handshake timed out")
        .unwrap();
    assert_eq!(
        next_data(&mut feed).await,
        Message::Text("welcome demo@example.com".into())
    );
    feed.send(Message::Text("ping".into())).await.unwrap();
    assert_eq!(
        next_data(&mut feed).await,
        Message::Text("pong for demo@example.com".into())
    );

    // Publish through the CSRF-protected form; the feed receives the JSON.
    let signed_in_page = http
        .get(format!("http://{addr}/"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let csrf = signed_in_page
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("csrf field on the signed-in page")
        .to_string();
    let bad = http
        .post(format!("http://{addr}/announce"))
        .header("cookie", &cookie)
        .form(&[("_csrf", "wrong"), ("text", "nope")])
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status().as_u16(), 403);
    let ok = http
        .post(format!("http://{addr}/announce"))
        .header("cookie", &cookie)
        .form(&[("_csrf", csrf.as_str()), ("text", "hello all")])
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status().as_u16(), 200, "{}", example.log());
    let Message::Text(json) = next_data(&mut feed).await else {
        panic!("expected a text announcement")
    };
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"from": "demo@example.com", "text": "hello all"})
    );
}
