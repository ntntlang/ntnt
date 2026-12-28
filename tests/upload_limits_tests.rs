//! `before_body`, which can refuse a request before its body is read, and the
//! memory that bodies share (`NTNT_MAX_UPLOAD_MEMORY`). How uploads are
//! ordered and dropped is tested on a paused clock in `upload_space.rs`.

#[path = "support/system_fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "support/process_gate.rs"]
mod process_gate;

use fixture::{Fixture, HANG_GUARD};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Command;
use std::time::Duration;

const APP: &str = r##"
import { text, response } from "std/http/server"
import { exists } from "std/fs"
import { sleep_ms } from "std/concurrent"

fn check(req) {
    if req.path == "/crash" { let missing = map {}; return missing["no"]["such"] }
    if req.path == "/err" { return Err("no session") }
    if req.path == "/none" { return None }
    if req.path == "/false" { return false }
    if req.path == "/true" { return true }
    if req.path == "/continue" { return response(100, map {}, "") }
    if req.path == "/empty" { return "" }
    if req.path == "/request" { return req }
    if req.headers["x-key"] != "open" {
        return response(401, map { "x-seen": "#{req.params["id"]} #{len(req.body)}" }, "sign in")
    }
}
fn handle(req) {
    print("handled #{req.path} #{len(req.body)}")
    return text("got #{len(req.body)}")
}
fn saved(req) {
    print("saved #{req.body_file["size"]}")
    return text("saved #{req.body_file["size"]}")
}
let checked = map { "before_body": check }
for path in ["/crash", "/err", "/none", "/false", "/true", "/request", "/continue", "/empty"] {
    post(path, handle, checked)
}
post("/items/{id}", handle, checked)
get("/items/{id}", handle, checked)
put("/files/{id}", saved, map { "before_body": check, "body": "file", "max_body": "1GB" })
post("/plain", handle)
post("/hold", fn(req) {
    print("holding")
    while !exists("release") { sleep_ms(5) }
    return handle(req)
})
routes("routes")
listen(0, map { "fixture": true, "readiness": "json" })
"##;

const ROUTE: &str = r#"
import { text, response } from "std/http/server"
export let body_put = "file"
export fn before_body_put(req) {
    if req.headers["x-key"] != "open" { return response(401, map {}, "sign in") }
}
export fn put(req) { return text("put #{req.body_file["size"]}") }
export fn post(req) { return text("post #{len(req.body)}") }
"#;

fn start(env: &[(&str, &str)]) -> (Fixture, SocketAddr) {
    // No test here is about the request timeout, so set it beyond any run.
    let mut all = vec![("NTNT_TIMEOUT", "86400"), ("NTNT_WORKERS", "2")];
    all.extend_from_slice(env);
    let mut server = Fixture::start_with_command(APP, &all, |file| {
        let root = file.parent().unwrap();
        std::fs::create_dir(root.join("incoming")).unwrap();
        std::fs::create_dir(root.join("routes")).unwrap();
        std::fs::write(root.join("routes/parts.tnt"), ROUTE).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command
            .arg("run")
            .arg(file)
            .current_dir(root)
            .env("NTNT_UPLOAD_DIR", root.join("incoming"));
        command
    });
    let addr = server.ready();
    (server, addr)
}

/// Send a request's head and `body`, which can be shorter than it declares.
fn send(addr: SocketAddr, request: &str, headers: &str, declared: usize, body: &[u8]) -> TcpStream {
    let mut stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
    let head = format!(
        "{request} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: {declared}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    stream
}

/// Everything sent until the server closes the connection.
fn reply(mut stream: TcpStream) -> String {
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply.to_ascii_lowercase()
}

/// The reply to a complete request.
fn ask(addr: SocketAddr, request: &str, headers: &str, body: &[u8]) -> String {
    let headers = format!("Connection: close\r\n{headers}");
    reply(send(addr, request, &headers, body.len(), body))
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    process_gate::until(what, || condition().then_some(()));
}

#[test]
fn a_refusal_does_not_wait_for_the_body() {
    for env in ["production", "development"] {
        let (server, addr) = start(&[("NTNT_ENV", env)]);
        // None of these bodies is ever sent. A server that waited for one
        // would hang, and the connection has to close without being asked to.
        for (request, status) in [
            ("POST /items/7", "401"),
            ("PUT /files/7", "401"),
            ("PUT /parts", "401"),
            ("POST /false", "403"),
            ("POST /err", "403"),
            ("POST /none", "403"),
            ("POST /empty", "403"),
            ("POST /crash", "500"),
        ] {
            let reply = reply(send(addr, request, "", 1_000_000, b""));
            assert!(
                reply.starts_with(&format!("http/1.1 {status} ")),
                "{env} {request}: {reply}"
            );
            assert!(
                reply.contains("connection: close"),
                "{env} {request}: {reply}"
            );
            if request == "POST /items/7" {
                assert!(reply.contains("x-seen: 7 0"), "{reply}");
            }
        }
        // The client is told no instead of being asked for the body.
        let reply = reply(send(
            addr,
            "PUT /files/7",
            "Expect: 100-continue\r\n",
            1_000_000,
            b"",
        ));
        assert!(reply.starts_with("http/1.1 401 "), "{reply}");
        let incoming = server.dir.path().join("incoming");
        assert_eq!(std::fs::read_dir(incoming).unwrap().count(), 0);
        let out = server.stdout();
        assert!(!out.contains("handled") && !out.contains("saved"), "{out}");
    }
}

#[test]
fn a_request_let_through_arrives_whole() {
    for env in ["production", "development"] {
        let (_server, addr) = start(&[("NTNT_ENV", env)]);
        let body = vec![b'x'; 300_000];
        let key = "X-Key: open\r\n";
        for (request, headers, expected) in [
            ("POST /items/7", key, "got 300000"),
            ("PUT /files/7", key, "saved 300000"),
            ("PUT /parts", key, "put 300000"),
            ("POST /true", "", "got 300000"),
            ("POST /request", "", "got 300000"),
            // The other method in that file has no check.
            ("POST /parts", "", "post 300000"),
        ] {
            let reply = ask(addr, request, headers, &body);
            assert!(reply.contains(expected), "{env} {request}: {reply}");
        }
        // A request without a body is checked too.
        for (headers, status) in [(key, "200"), ("", "401")] {
            let reply = ask(addr, "GET /items/7", headers, b"");
            assert!(
                reply.starts_with(&format!("http/1.1 {status} ")),
                "{env}: {reply}"
            );
        }
    }
}

#[test]
fn before_body_must_be_a_function() {
    let source = r#"
import { text } from "std/http/server"
post("/x", fn(req) { return text("x") }, map { "before_body": "check" })
listen(0, map { "fixture": true, "readiness": "json" })
"#;
    let mut server = Fixture::start(source, &["run"], &[]);
    assert!(!server.wait().success());
    let err = server.stderr();
    assert!(err.contains("`before_body` must be a function"), "{err}");
}

/// Save a file with a later time, which a coarse clock might not give it.
fn save_later(file: &std::path::Path, text: &str) {
    std::fs::write(file, text).unwrap();
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
        .unwrap();
}

#[test]
fn a_check_added_while_developing_applies_to_the_next_request() {
    let (server, addr) = start(&[("NTNT_ENV", "development"), ("NTNT_WORKERS", "1")]);
    assert!(ask(addr, "POST /parts", "", b"abc").contains("post 3"));
    let file = server.dir.path().join("routes/parts.tnt");
    save_later(&file, &ROUTE.replace("before_body_put", "before_body"));
    let refused = reply(send(addr, "POST /parts", "", 1_000_000, b""));
    assert!(refused.starts_with("http/1.1 401 "), "{refused}");
}

#[test]
fn a_check_changed_during_an_upload_needs_a_new_request() {
    let (server, addr) = start(&[("NTNT_ENV", "development"), ("NTNT_WORKERS", "1")]);
    let headers = "Connection: close\r\nX-Key: open\r\n";
    let mut upload = send(addr, "PUT /parts", headers, 6, b"abc");
    // A file in the upload folder means the first check has said yes.
    let incoming = server.dir.path().join("incoming");
    wait_until("the upload to start", || {
        std::fs::read_dir(&incoming).unwrap().count() == 1
    });
    save_later(
        &server.dir.path().join("routes/parts.tnt"),
        &ROUTE.replace("!= \"open\"", "!= \"new\""),
    );
    assert!(ask(addr, "POST /parts", "", b"abc").contains("post 3"));
    upload.write_all(b"def").unwrap();
    let reply = reply(upload);
    assert!(reply.starts_with("http/1.1 503 "), "{reply}");
}

#[test]
fn a_response_with_an_odd_status_is_still_a_refusal() {
    let (server, addr) = start(&[("NTNT_ENV", "production")]);
    // Status 100 is not a final answer, so what the client sees is up to the
    // HTTP library. The body must not reach the handler.
    let _ = ask(addr, "POST /true", "", b"abc");
    let mut stream = send(addr, "POST /continue", "Connection: close\r\n", 3, b"abc");
    let _ = stream.read_to_end(&mut Vec::new());
    let out = server.stdout();
    assert!(out.contains("handled /true 3"), "{out}");
    assert!(!out.contains("handled /continue"), "{out}");
}

#[test]
fn text_that_is_not_utf8_still_arrives_and_counts() {
    let source = r##"
import { text } from "std/http/server"
import { parse_json } from "std/json"
import { split } from "std/string"
post("/len", fn(req) { return text("got #{len(req.body)} #{len(req.body_bytes)}") })
post("/json", fn(req) {
    // The JSON alone is longer than the bytes that arrived.
    let parsed = parse_json(split(req.body, "|")[1])
    return text(if is_ok(parsed) { "parsed" } else { "refused" })
})
listen(0, map { "fixture": true, "readiness": "json" })
"##;
    let mut server = Fixture::start(source, &["run"], &[("NTNT_MAX_BODY_VALUES", "10")]);
    let addr = server.ready();
    let reply = ask(addr, "POST /len", "", b"a\xff\xffb");
    assert!(reply.contains("got 8 0"), "{reply}");
    let mut body = b"x|[\"".to_vec();
    body.extend([0xff; 100]);
    body.extend(b"\",1,2,3,4,5,6,7,8,9,10,11,12]");
    let reply = ask(addr, "POST /json", "", &body);
    assert!(reply.contains("refused"), "{reply}");
}

#[test]
fn a_full_space_makes_uploads_wait_but_not_forms() {
    let (server, addr) = start(&[
        ("NTNT_ENV", "production"),
        ("NTNT_MAX_UPLOAD_MEMORY", "1MB"),
    ]);
    let big = vec![b'x'; 2 * 1024 * 1024];
    let close = "Connection: close\r\n";
    // A complete body keeps its space while its handler runs.
    let first = send(addr, "POST /hold", close, big.len(), &big);
    wait_until("the first upload to be handled", || {
        server.stdout().contains("holding")
    });
    let second = std::thread::spawn({
        let big = big.clone();
        move || reply(send(addr, "POST /plain", close, big.len(), &big))
    });
    wait_until("the second upload to wait", || {
        server.stderr().contains("new uploads wait")
    });
    assert!(ask(addr, "POST /plain", "", &[b'x'; 60_000]).contains("got 60000"));
    let out = server.stdout();
    assert!(!out.contains("handled /plain 2097152"), "{out}");

    std::fs::write(server.dir.path().join("release"), "").unwrap();
    assert!(reply(first).contains("got 2097152"));
    assert!(second.join().unwrap().contains("got 2097152"));
    assert!(
        server.stderr().contains("NTNT_MAX_UPLOAD_MEMORY"),
        "{}",
        server.stderr()
    );
}
