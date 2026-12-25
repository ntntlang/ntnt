//! `req.path` as middleware and handlers see it, against a real server. Raw TCP,
//! because an HTTP client may tidy the request target before sending it.
#[path = "support/system_fixture.rs"]
mod fixture;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

const APP: &str = r##"
import { text, status } from "std/http/server"
import { starts_with } from "std/string"

use_middleware(fn(req) {
    if starts_with(req.path, "/api/") && (req.headers["x-key"] ?? "") != "k" {
        return status(401, "key required")
    }
})
get("/api/items", fn(req) { return text("#{req.path} #{req.url}") })
get("/pages/{name}", fn(req) { return text("#{req.path} #{req.url}") })
listen(0, map { "fixture": true, "readiness": "json" })
"##;

fn get(addr: SocketAddr, target: &str, key: bool) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, fixture::HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(fixture::HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(fixture::HANG_GUARD)).unwrap();
    let key = if key { "X-Key: k\r\n" } else { "" };
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: localhost\r\n{key}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = Vec::new();
    stream.take(1 << 16).read_to_end(&mut raw).unwrap();
    let reply = String::from_utf8_lossy(&raw).into_owned();
    let status = reply
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or(0);
    let body = reply
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn middleware_and_handlers_see_the_path_the_router_matches() {
    let mut server = fixture::Fixture::start(APP, &["run"], &[]);
    let addr = server.ready();

    for target in ["/api/items", "//api/items", "/api//items", "///api///items"] {
        assert_eq!(get(addr, target, false).0, 401, "{target}");
        let (status, body) = get(addr, target, true);
        assert_eq!(status, 200, "{target}");
        assert!(body.contains("/api/items "), "{target}: {body}");
        assert!(
            body.contains(target),
            "req.url is as sent, {target}: {body}"
        );
    }

    let (status, body) = get(addr, "//pages//about/", false);
    assert_eq!(status, 200);
    assert!(body.contains("/pages/about/ //pages//about/"), "{body}");
}
