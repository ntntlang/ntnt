//! `on_not_found(handler)` answers addresses that match no route and no file.
#[path = "support/system_fixture.rs"]
mod fixture;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

/// Status, lowercase head and body of one response.
fn request(addr: SocketAddr, line: &str, rest: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect_timeout(&addr, fixture::HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(fixture::HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(fixture::HANG_GUARD)).unwrap();
    let rest = if rest.is_empty() { "\r\n" } else { rest };
    write!(
        stream,
        "{line} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n{rest}"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, head.to_lowercase(), body.to_string())
}

const MEMBER: &str = "Cookie: member\r\n\r\n";
const PRODUCTION: [(&str, &str); 2] = [("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")];

const SOURCE: &str = r#"
import { text, status, response } from "std/http/server"
import { starts_with } from "std/string"
use_middleware(fn(req) {
    if starts_with(req.path, "/private") && (req.headers["cookie"] ?? "") != "member" {
        return response(401, map {}, "sign in")
    }
    return req
})
on_not_found(fn(req) {
    if req.path == "/broken" { return text(unwrap(None)) }
    if req.path == "/odd" { return "text" }
    if req.path == "/map" { return req }
    if req.path == "/gone" { return response(410, map {}, "gone") }
    return response(404, map { "x-page": "mine" }, "no #{req.method} #{req.path}")
})
enable_cors()
get("/ok", fn(req) { text("ok") })
get("/own", fn(req) { status(404, "own") })
serve_static("/files", "./files")
serve_static("/private", "./files", map { "middleware": true })
listen(0, map { "fixture": true, "readiness": "json" })
"#;

fn start(source: &str, env: &[(&str, &str)]) -> (fixture::Fixture, SocketAddr) {
    let mut server = fixture::Fixture::start(source, &["run"], env);
    fs::create_dir_all(server.dir.path().join("files")).unwrap();
    fs::write(server.dir.path().join("files/a.txt"), "file").unwrap();
    let addr = server.ready();
    (server, addr)
}

#[test]
fn the_handler_answers_only_what_nothing_else_matches() {
    for env in [&[] as &[_], &PRODUCTION] {
        let (server, addr) = start(SOURCE, env);
        for (line, rest, status, body) in [
            ("GET /nope", "", 404, "no GET /nope"),
            ("GET /deep//er", "", 404, "no GET /deep/er"),
            ("GET /files/none", "", 404, "no GET /files/none"),
            (
                "POST /ok",
                "Content-Length: 2\r\n\r\nhi",
                404,
                "no POST /ok",
            ),
            ("HEAD /nope", "", 404, ""),
            // The status is the handler's.
            ("GET /gone", "", 410, "gone"),
            // Routes and files answer for themselves, and so does middleware.
            ("GET /ok", "", 200, "ok"),
            ("GET /own", "", 404, "own"),
            ("GET /files/a.txt", "", 200, "file"),
            ("GET /private/none", "", 401, "sign in"),
            ("GET /private/none", MEMBER, 404, "no GET /private/none"),
        ] {
            let (got, head, text) = request(addr, line, rest);
            assert_eq!(
                (got, text.as_str()),
                (status, body),
                "{env:?} {line}: {head}"
            );
            let ours = body.starts_with("no ") || line.starts_with("HEAD");
            assert_eq!(head.contains("x-page: mine"), ours, "{line}: {head}");
            if ours {
                assert!(head.contains("access-control-allow-origin"), "{head}");
            }
        }
        // Middleware doesn't run for an address outside its folder.
        assert_eq!(request(addr, "GET /privateer", "").0, 404);
        let (_, head, _) = request(addr, "GET /private/none", MEMBER);
        assert!(head.contains("cache-control: private, no-cache"), "{head}");

        for (path, reason) in [
            ("/broken", "GET /broken | on_not_found | "),
            ("/odd", "GET /odd | on_not_found returned String"),
            (
                "/map",
                "GET /map | on_not_found returned a map without a status",
            ),
        ] {
            let (status, head, body) = request(addr, &format!("GET {path}"), "");
            assert!(status == 404 && head.contains("text/html"), "{head}");
            assert!(body.contains("Not Found"), "{body}");
            assert!(server.stderr().contains(reason), "{}", server.stderr());
        }
    }
}

#[test]
fn the_limits_for_application_code_apply() {
    let mut env = PRODUCTION.to_vec();
    env.push(("NTNT_MAX_BODY_SIZE", "10"));
    let (_server, addr) = start(SOURCE, &env);
    let body = "Content-Length: 20\r\n\r\naaaaaaaaaaaaaaaaaaaa";
    assert_eq!(request(addr, "POST /nope", body).0, 413);

    env.extend([
        ("NTNT_RATE_LIMIT", "on"),
        ("NTNT_RATE_LIMIT_READ", "1/hour"),
    ]);
    let (_server, addr) = start(SOURCE, &env);
    assert_eq!(request(addr, "GET /nope", "").0, 404);
    assert_eq!(request(addr, "GET /nope", "").0, 429);
    // Without a handler the built-in page runs no application code.
    let plain = SOURCE.replace("on_not_found(fn", "let unused = (fn");
    let (_server, addr) = start(&plain, &env);
    for _ in 0..2 {
        let (status, _, body) = request(addr, "GET /nope", "");
        assert!(status == 404 && body.contains("Not Found"), "{body}");
    }
}

#[test]
fn a_development_edit_replaces_or_removes_the_handler() {
    let (server, addr) = start(SOURCE, &[("NTNT_WORKERS", "1")]);
    let app = server.dir.path().join("fixture.tnt");
    let source = fs::read_to_string(&app).unwrap();
    let mut saved = fs::metadata(&app).unwrap().modified().unwrap();
    let mut edit = |text: String| {
        fs::write(&app, text).unwrap();
        saved += std::time::Duration::from_secs(2);
        fs::File::options()
            .write(true)
            .open(&app)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(saved))
            .unwrap();
    };
    assert_eq!(request(addr, "GET /nope", "").2, "no GET /nope");
    edit(source.replace("\"no #{", "\"new #{"));
    assert_eq!(request(addr, "GET /nope", "").2, "new GET /nope");
    edit(source.replace("on_not_found(fn", "let unused = (fn"));
    let (status, head, _) = request(addr, "GET /nope", "");
    assert!(status == 404 && !head.contains("x-page"), "{head}");
}
