#[path = "support/system_fixture.rs"]
mod fixture;
use fixture::HANG_GUARD;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

fn connect(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
    stream
}

fn request(addr: SocketAddr, path: &str, method: &str) -> Vec<u8> {
    let mut stream = connect(addr);
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.take(1024 * 1024).read_to_end(&mut response).unwrap();
    response
}
fn headers(response: &[u8]) -> String {
    String::from_utf8_lossy(response.split(|b| *b == 0).next().unwrap())
        .split("\r\n\r\n")
        .next()
        .unwrap()
        .to_ascii_lowercase()
}
const ROUTES: &str = r#"
import { text, json, redirect, status } from "std/http/server"
enable_csp()
get("/", fn(req) { text("hello") })
get("/json", fn(req) { json(map { "version": 1, "data": map { "key": "value" } }) })
get("/redirect", fn(req) { redirect("/json") })
get("/empty", fn(req) { status(204, "") })
get("/headers", fn(req) { map { "status": 200, "headers": map { "sErVeR": "fixture", "CACHE-control": "max-age=20", "X-Keep": "yes" }, "body": "body" } })
"#;
#[test]
fn async_readiness_headers_port_zero_and_production_workers() {
    for env in [
        vec![],
        vec![("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    ] {
        let source=format!("{ROUTES}\nlisten(0, map {{ \"fixture\": true, \"readiness\": \"json\", \"suppress_server_header\": true, \"suppress_cache_control\": true }})");
        let mut server = fixture::Fixture::start(&source, &["run"], &env);
        let addr = server.ready();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        for path in ["/", "/json", "/redirect", "/missing", "/headers", "/empty"] {
            let response = request(addr, path, "GET");
            let h = headers(&response);
            assert!(!h.contains("\r\nserver:"), "{path}: {h}");
            assert!(!h.contains("\r\ncache-control:"), "{path}: {h}");
            assert!(h.contains("x-content-type-options:"), "{path}: {h}");
            assert!(h.contains("content-security-policy:"), "{path}: {h}");
            if path == "/headers" {
                assert!(h.contains("x-keep: yes"));
            }
            if path == "/redirect" {
                assert!(h.contains("location: /json"));
            }
        }
        let response = request(addr, "/", "HEAD");
        assert!(response.ends_with(b"\r\n\r\n"));
        assert_eq!(server.stdout().matches("NTNT_READY ").count(), 1);
    }
}
#[test]
fn response_headers_cover_run_and_test_and_respect_response_values() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("asset.txt"), "asset").unwrap();
    let source = r#"
response_headers(map { "X-Robots-Tag": "old", "Permissions-Policy": "camera=()" })
response_headers(map { "x-robots-tag": "noindex", "Content-Type": "application/json" })
serve_static("/assets", ASSET_DIR)
use_middleware(fn(req) { if req.path == "/deny" { return status(403, "denied") } return req })
get("/", fn(req) { text("ok") })
get("/deny", fn(req) { text("unexpected") })
get("/redirect", fn(req) { redirect("/") })
get("/method", fn(req) { status(405, "method") })
get("/error", fn(req) { unwrap(None) })
get("/invalid", fn(req) { 7 })
get("/raw", fn(req) { map { "body": "{}", "status": 200 } })
get("/late", fn(req) { response_headers(map { "X-Late": "oops" }); text("unexpected") })
get("/own", fn(req) { map { "status": 200, "body": "own", "headers": map { "X-ROBOTS-tag": "index" } } })
listen(0, map { "fixture": true, "readiness": "json" })
"#.replace("ASSET_DIR", &serde_json::to_string(dir.path()).unwrap());
    let check = |addr| {
        for (path, status) in [
            ("/", 200),
            ("/deny", 403),
            ("/redirect", 302),
            ("/assets/asset.txt", 200),
            ("/missing", 404),
            ("/method", 405),
            ("/error", 500),
            ("/invalid", 500),
            ("/raw", 200),
            ("/late", 500),
            ("/own", 200),
        ] {
            let h = headers(&request(addr, path, "GET"));
            assert!(h.starts_with(&format!("http/1.1 {status}")), "{path}: {h}");
            let expected = if path == "/own" { "index" } else { "noindex" };
            assert_eq!(h.matches("\r\nx-robots-tag:").count(), 1, "{path}: {h}");
            assert!(
                h.contains(&format!("x-robots-tag: {expected}\r\n"))
                    || h.ends_with(&format!("x-robots-tag: {expected}")),
                "{path}: {h}"
            );
            assert!(h.contains("permissions-policy: camera=()"), "{path}: {h}");
            assert!(!h.contains("x-late:"));
            if path == "/raw" {
                assert!(h.contains("content-type: application/json"), "{h}");
            } else if path == "/" || path == "/assets/asset.txt" {
                assert!(h.contains("content-type: text/plain"), "{h}");
            }
        }
    };
    let mut app = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    );
    check(app.ready());
    // Drive the same test listener used by ntnt test, inspecting wire headers
    // that the CLI does not print. The listener owns port zero throughout.
    let (tx, rx) = mpsc::channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = shutdown.clone();
    let worker = std::thread::spawn(move || {
        let ast = ntnt::parser::Parser::new(ntnt::lexer::Lexer::new(&source).collect())
            .parse()
            .unwrap();
        let mut interp = ntnt::interpreter::Interpreter::new();
        interp.set_test_mode(0, 0, stop);
        interp.report_test_server_address(tx);
        interp.eval(&ast).unwrap();
    });
    let addr = rx.recv_timeout(fixture::HANG_GUARD).unwrap().unwrap();
    let outcome = std::panic::catch_unwind(|| check(addr));
    shutdown.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    outcome.unwrap();
}

#[test]
fn response_headers_reject_invalid_registration_before_listening() {
    for invalid in [
        r#"map { "Bad Name": "bad" }"#,
        r#"map { "X-Test": "a\r\nb" }"#,
        r#"map { "sEt-COOKIE": "x" }"#,
        r#"map { "content-length": "55" }"#,
        r#"map { "x-test": 1 }"#,
        r#"map { "X-Foo": "a", "x-foo": "b" }"#,
    ] {
        let mut child = fixture::Fixture::start(&format!("response_headers({invalid})\n{ROUTES}\nlisten(0, map {{ \"readiness\": \"json\" }})"), &["run"], &[]);
        assert!(!child.wait().success(), "{invalid}");
        assert!(
            child.stderr().contains("response_headers")
                && !child.stderr().contains("Undefined variable"),
            "{}",
            child.stderr()
        );
        assert!(!child.stdout().contains("NTNT_READY"));
    }
}

#[test]
fn response_headers_reach_preflight_and_body_refusals_without_security_defaults() {
    let source = r#"
response_headers(map { "X-Robots-Tag": "noindex" })
enable_cors()
post("/upload", fn(req) { text("ok") })
listen(0, map { "fixture": true, "readiness": "json" })
"#;
    let mut app = fixture::Fixture::start(
        source,
        &["run"],
        &[
            ("NTNT_SECURITY_HEADERS", "false"),
            ("NTNT_MAX_BODY_SIZE", "1"),
        ],
    );
    let addr = app.ready();
    for (line, extra, status) in [
        (
            "OPTIONS",
            "Origin: https://example.test\r\nAccess-Control-Request-Method: POST\r\n\r\n",
            200,
        ),
        ("POST", "Content-Length: 2\r\n\r\nxx", 413),
    ] {
        let mut socket = connect(addr);
        write!(
            socket,
            "{line} /upload HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}"
        )
        .unwrap();
        let mut bytes = Vec::new();
        socket.take(65536).read_to_end(&mut bytes).unwrap();
        let h = headers(&bytes);
        assert!(h.starts_with(&format!("http/1.1 {status}")), "{h}");
        assert!(h.contains("x-robots-tag: noindex"), "{h}");
        assert!(!h.contains("permissions-policy:"), "{h}");
    }
}

#[test]
fn async_default_headers_and_failed_startup_never_ready() {
    let source =
        format!("{ROUTES}\nlisten(0, map {{ \"fixture\": true, \"readiness\": \"json\" }})");
    let mut server = fixture::Fixture::start(&source, &["run"], &[]);
    let addr = server.ready();
    let h = headers(&request(addr, "/headers", "GET"));
    assert!(h.contains("\r\nserver:"));
    assert!(h.contains("\r\ncache-control:"));
    let source = format!(
        "{ROUTES}\nlisten({}, map {{ \"fixture\": true, \"readiness\": \"json\" }})",
        addr.port()
    );
    let mut failed = fixture::Fixture::start(&source, &["run"], &[]);
    assert!(
        !failed.wait().success(),
        "{} {}",
        failed.stdout(),
        failed.stderr()
    );
    assert!(!failed.stdout().contains("NTNT_READY"));
    assert!(failed.stderr().contains("Failed to bind"));
    for call in [
        "listen(-1)",
        "listen(65536)",
        "listen(0, map { \"readiness\": \"bad\" })",
        "listen(0, map { \"fixture\": true, \"host\": \"0.0.0.0\" })",
        "listen(0, map { \"suppress_server_header\": true })",
        "listen(0, map { \"unknown\": true })",
    ] {
        let mut failed = fixture::Fixture::start(&format!("{ROUTES}\n{call}"), &["run"], &[]);
        assert!(!failed.wait().success(), "{call}");
        assert!(!failed.stdout().contains("NTNT_READY"));
    }
}
#[test]
fn test_cli_uses_the_async_body_limit_and_drains_the_last_response() {
    let source = r#"
import { text } from "std/http/server"
post("/echo", fn(req) { text(req.body) })
on_shutdown(fn() { print("STOPPED_ONCE") })
listen(0)
"#;
    for (limit, status, success) in [("2", "200", true), ("1", "413", false)] {
        let mut app = fixture::Fixture::start(
            source,
            &["test", "--port", "0", "--post", "/echo", "--body", "ok"],
            &[("NTNT_MAX_BODY_SIZE", limit), ("NTNT_WORKERS", "3")],
        );
        let result = app.wait();
        let out = app.stdout();
        assert_eq!(result.success(), success, "{out} {}", app.stderr());
        assert!(out.contains(&format!("[RESPONSE] {status}")), "{out}");
        if success {
            assert!(out.lines().any(|line| line == "ok"), "{out}");
        }
        assert_eq!(out.matches("STOPPED_ONCE").count(), 1, "{out}");
    }
}

#[test]
fn test_client_accepts_many_short_response_headers() {
    let headers = (0..128)
        .map(|n| format!(r#""x-test-{n}": "v""#))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!("response_headers(map {{ {headers} }})\n{ROUTES}\nlisten(0)");
    let mut app = fixture::Fixture::start(&source, &["test", "--port", "0", "--get", "/"], &[]);
    assert!(app.wait().success(), "{} {}", app.stdout(), app.stderr());
    assert!(app.stdout().contains("hello"));
    let mut live = fixture::Fixture::start(
        &source.replace(
            "listen(0)",
            r#"listen(0, map { "fixture": true, "readiness": "json" })"#,
        ),
        &["run"],
        &[],
    );
    let response = ntnt::intent::fixture_request(live.ready().port(), "GET", "/", "").unwrap();
    for n in 0..128 {
        assert_eq!(response.headers()[format!("x-test-{n}")], "v");
    }
}

#[test]
fn test_client_and_live_server_agree_on_handler_contract_errors() {
    let source = r#"import { text } from "std/http/server"
fn checked(req) requires req.body != "" { text(req.body) }
post("/", checked)
listen(0, map { "fixture": true, "readiness": "json" })"#;
    let mut live = fixture::Fixture::start(source, &["run"], &[]);
    assert!(headers(&request(live.ready(), "/", "POST")).contains("500"));
    let mut app = fixture::Fixture::start(source, &["test", "--port", "0", "--post", "/"], &[]);
    assert!(!app.wait().success());
    assert!(
        app.stdout().contains("[RESPONSE] 500"),
        "{} {}",
        app.stdout(),
        app.stderr()
    );
}

#[test]
fn test_cli_matches_live_static_mount_roots() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), "explicit index").unwrap();
    let source = format!(
        r#"serve_static("/assets", {})
listen(0, map {{ "fixture": true, "readiness": "json" }})"#,
        serde_json::to_string(dir.path()).unwrap()
    );
    let mut live = fixture::Fixture::start(&source, &["run"], &[]);
    let addr = live.ready();
    for (path, status) in [
        ("/assets", 404),
        ("/assets/", 404),
        ("/assets/index.html", 200),
    ] {
        assert!(headers(&request(addr, path, "GET")).starts_with(&format!("http/1.1 {status}")));
        let mut app =
            fixture::Fixture::start(&source, &["test", "--port", "0", "--get", path], &[]);
        assert_eq!(app.wait().success(), status == 200);
        assert!(
            app.stdout().contains(&format!("[RESPONSE] {status}")),
            "{}",
            app.stdout()
        );
    }
}

#[test]
fn test_cli_keeps_completed_responses_on_teardown_failure() {
    let mut app = fixture::Fixture::start(
        &format!("{ROUTES}\nlisten(0)\nunwrap(Err(\"after-listen\"))"),
        &["test", "--port", "0", "--get", "/"],
        &[],
    );
    assert!(!app.wait().success());
    assert!(app.stdout().contains("[RESPONSE] 200"), "{}", app.stdout());
    assert!(app.stderr().contains("after-listen"), "{}", app.stderr());
}

#[test]
fn test_cli_never_connects_to_another_listener_on_bind_failure() {
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    occupied.set_nonblocking(true).unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let mut app = fixture::Fixture::start(
        &format!("{ROUTES}\nlisten(0)"),
        &["test", "--port", &port, "--get", "/json"],
        &[],
    );
    assert!(!app.wait().success());
    assert!(
        app.stdout().contains("0 passed, 1 failed"),
        "{}",
        app.stdout()
    );
    assert_eq!(
        occupied.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn test_cli_finishes_on_static_only_and_on_a_response_limit_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("asset.txt"), "asset").unwrap();
    let source = format!(
        "serve_static(\"/assets\", {})\nlisten(0)",
        serde_json::to_string(dir.path()).unwrap()
    );
    for (limit, pass) in [("5", true), ("4", false)] {
        let mut app = fixture::Fixture::start(
            &source,
            &["test", "--port", "0", "--get", "/assets/asset.txt"],
            &[("NTNT_MAX_RESPONSE_SIZE", limit)],
        );
        assert_eq!(
            app.wait().success(),
            pass,
            "{} {}",
            app.stdout(),
            app.stderr()
        );
        assert_eq!(
            app.stdout().lines().any(|s| s == "asset"),
            pass,
            "{}",
            app.stdout()
        );
    }
}

#[test]
fn test_cli_old_listen_and_options() {
    for listen in ["listen(0)","listen(0, map { \"fixture\": true, \"readiness\": \"json\", \"suppress_server_header\": true, \"suppress_cache_control\": true })"] {
        let mut child=fixture::Fixture::start(&format!("{ROUTES}\n{listen}"),&["test","--port","0","--get","/json"],&[]);
        assert!(child.wait().success(),"{} {}",child.stdout(),child.stderr());assert!(child.stdout().contains("version"),"{}",child.stdout());
        assert_eq!(child.stdout().matches("NTNT_READY ").count(),usize::from(listen.contains("readiness")));
    }
}
#[test]
fn fixture_headers_preserve_binary_get_and_head_framing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("asset.bin"), [0, 255, 13, 10, 1]).unwrap();
    let source = r#"serve_static("/assets", ASSET_DIR)
listen(0, map { "fixture": true, "readiness": "json", "suppress_server_header": true, "suppress_cache_control": true })"#.replace("ASSET_DIR", &serde_json::to_string(dir.path()).unwrap());
    let mut app = fixture::Fixture::start(&source, &["run"], &[]);
    let addr = app.ready();
    for method in ["GET", "HEAD"] {
        let response = request(addr, "/assets/asset.bin", method);
        let h = headers(&response);
        assert!(!h.contains("\r\nserver:"));
        assert!(!h.contains("\r\ncache-control:"));
        assert!(h.contains("etag:"));
        if method == "GET" {
            assert!(response.ends_with(&[0, 255, 13, 10, 1]));
        } else {
            assert!(response.ends_with(b"\r\n\r\n"));
        }
    }
}

#[test]
fn native_http_json_cas_and_no_send_email_capture() {
    let source = include_str!("../examples/system-primitives/http-fixture.tnt");
    let mut lint = fixture::Fixture::start(source, &["lint", "--strict"], &[]);
    assert!(lint.wait().success(), "{} {}", lint.stdout(), lint.stderr());
    let mut server = fixture::Fixture::start(source, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    fn post(addr: SocketAddr, path: &str, body: &str) -> Vec<u8> {
        let mut s = connect(addr);
        write!(s,"POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        let mut response = Vec::new();
        s.take(65536).read_to_end(&mut response).unwrap();
        response
    }
    for body in [
        "[]",
        "null",
        "true",
        "1",
        "\"not an object\"",
        "{}",
        r#"{"cas":"0","data":{}}"#,
        r#"{"cas":0}"#,
        r#"{"cas":0,"data":[]}"#,
        r#"{"cas":0,"data":null}"#,
    ] {
        let invalid = post(addr, "/state", body);
        assert!(
            headers(&invalid).contains("400"),
            "invalid body {body}: {}",
            String::from_utf8_lossy(&invalid)
        );
    }
    let untouched = request(addr, "/state", "GET");
    assert!(String::from_utf8_lossy(&untouched).contains("\"version\":0"));
    let good = post(addr, "/state", r#"{"cas":0,"data":{"value":"local"}}"#);
    assert!(
        headers(&good).contains("200 ok"),
        "{}",
        String::from_utf8_lossy(&good)
    );
    let stale = post(addr, "/state", r#"{"cas":0,"data":{}}"#);
    assert!(headers(&stale).contains("409"));
    let state = request(addr, "/state", "GET");
    let state = String::from_utf8(state).unwrap();
    assert!(state.contains("\"version\":1"));
    assert!(state.contains("\"value\":\"local\""));
    let email = post(
        addr,
        "/emails",
        r#"{"to":"test@example.invalid","text":"captured only"}"#,
    );
    assert!(String::from_utf8_lossy(&email).contains("local-capture"));
    assert!(server.stdout().contains("CAPTURE "));
}

fn edit_source(path: &std::path::Path, contents: &str) {
    // Make the change visible even on filesystems with coarse timestamps.
    let previous = std::fs::metadata(path).unwrap().modified().unwrap();
    std::fs::write(path, contents).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(previous + Duration::from_secs(2)))
        .unwrap();
    assert!(std::fs::metadata(path).unwrap().modified().unwrap() > previous);
}

#[test]
fn readiness_once_across_hot_reload_and_port_override() {
    let source =
        format!("{ROUTES}\nlisten(1, map {{ \"fixture\": true, \"readiness\": \"json\" }})");
    let mut server = fixture::Fixture::start(
        &source,
        &["run"],
        &[("NTNT_LISTEN_PORT", "0"), ("NTNT_WORKERS", "1")],
    );
    let addr = server.ready();
    assert_ne!(addr.port(), 1);
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HANG_GUARD)
        .build()
        .unwrap();
    let get = || {
        let response = client.get(format!("http://{addr}/")).send().unwrap();
        assert_eq!(response.status(), 200, "{}", server.stderr());
        response.text().unwrap()
    };
    assert_eq!(get(), "hello");
    edit_source(
        &server.dir.path().join("fixture.tnt"),
        &source.replace("hello", "reloaded"),
    );
    // The first request after the edit must see the new handler at the same address.
    assert_eq!(get(), "reloaded", "{}", server.stderr());
    assert_eq!(server.stdout().matches("NTNT_READY ").count(), 1);
    let mut failed = fixture::Fixture::start(
        "listen(0, map { \"fixture\": true, \"readiness\": \"json\" })",
        &["run"],
        &[],
    );
    assert!(!failed.wait().success());
    assert!(!failed.stdout().contains("NTNT_READY"));
}
#[test]
fn route_file_edited_in_place_keeps_the_prelude() {
    // #357: reloading a route file in place dropped prelude names such as text().
    let routes = tempfile::tempdir().unwrap();
    let page = routes.path().join("page.tnt");
    let route = |body: &str| format!("export fn get(req) {{\n    return text(\"{body}\")\n}}\n");
    std::fs::write(&page, route("route-v1")).unwrap();
    // Forward slashes keep a Windows path valid inside the string literal.
    let dir = routes.path().to_string_lossy().replace('\\', "/");
    let source = format!(
        "routes(\"{dir}\")\nlisten(0, map {{ \"fixture\": true, \"readiness\": \"json\" }})"
    );
    let mut server = fixture::Fixture::start(&source, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let first = String::from_utf8_lossy(&request(addr, "/page", "GET")).into_owned();
    assert!(first.contains("route-v1"), "{first}\n{}", server.stderr());
    edit_source(&page, &route("route-v2"));
    let reloaded = String::from_utf8_lossy(&request(addr, "/page", "GET")).into_owned();
    assert!(
        reloaded.starts_with("HTTP/1.1 200") && reloaded.contains("route-v2"),
        "{reloaded}\n{}",
        server.stderr()
    );
}
#[test]
fn test_port_precedes_environment_override() {
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied = reservation.local_addr().unwrap().port();
    let source =
        format!("{ROUTES}\nlisten(0, map {{ \"readiness\": \"json\", \"host\": \"127.0.0.1\" }})");
    let mut child = fixture::Fixture::start(
        &source,
        &["test", "--port", "0", "--get", "/json"],
        &[("NTNT_LISTEN_PORT", &occupied.to_string())],
    );
    assert!(
        child.wait().success(),
        "{} {}",
        child.stdout(),
        child.stderr()
    );
    let out = child.stdout();
    let ready = out
        .lines()
        .find_map(|s| s.strip_prefix("NTNT_READY "))
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(ready).unwrap();
    assert_ne!(value["port"], occupied);
    assert_ne!(value["port"], 0);
    assert_eq!(value["host"], "127.0.0.1");
}

#[cfg(unix)]
#[test]
fn async_sigterm_drain_is_bounded_by_request_timeout_when_client_stops_reading() {
    // Hyper waits for a PING acknowledgement on graceful HTTP/2 shutdown.
    // Withhold it until process exit. No request handler has to beat the same
    // one-second budget, and the stall does not depend on TCP buffer sizes.
    let source = r#"
get("/", fn(req) { text("ok") })
on_shutdown(fn() { print("SHUTDOWN_HANDLER_RAN") })
listen(0, map { "fixture": true, "readiness": "json" })
"#;
    let mut server = fixture::Fixture::start(
        source,
        &["run", "--timeout", "1"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "1")],
    );
    let mut stalled = connect(server.ready());
    stalled
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .unwrap();
    const SETTINGS: u8 = 4;
    const ACK: u8 = 1;
    stalled
        .write_all(&[0, 0, 0, SETTINGS, 0, 0, 0, 0, 0])
        .unwrap();
    // The peer's initial SETTINGS alone would not prove it read our preface.
    let guard = std::time::Instant::now() + HANG_GUARD;
    loop {
        assert!(
            std::time::Instant::now() < guard,
            "no SETTINGS acknowledgement"
        );
        let mut header = [0; 9];
        stalled.read_exact(&mut header).unwrap();
        let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        assert!(length <= 16_384);
        stalled.read_exact(&mut vec![0; length]).unwrap();
        if header[3] == SETTINGS {
            assert_eq!(&header[5..], &[0; 4]);
            if header[4] & ACK != 0 {
                assert_eq!(length, 0);
                break;
            }
            stalled
                .write_all(&[0, 0, 0, SETTINGS, ACK, 0, 0, 0, 0])
                .unwrap();
        }
    }
    // SAFETY: the process is our unreaped child; its PID cannot be reused.
    let pid = server.child.id().try_into().unwrap();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let status = server.wait();
    assert!(status.success(), "{status:?} {}", server.stderr());
    assert!(
        server.stderr().contains("shutdown drain exceeded 1s;"),
        "{}",
        server.stderr()
    );
    assert_eq!(
        server.stdout().matches("SHUTDOWN_HANDLER_RAN").count(),
        1,
        "{}",
        server.stdout()
    );
    drop(stalled);
}
