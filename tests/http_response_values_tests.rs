//! What a client gets when a handler returns `Some`, `None`, a number or an
//! `Err` in its status, headers or body (#695).
#[path = "support/system_fixture.rs"]
mod system_fixture;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use system_fixture::{Fixture, HANG_GUARD};

struct Reply {
    status: u16,
    /// Lowercased names, in order.
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn all(&self, name: &str) -> Vec<&str> {
        let named = self.headers.iter().filter(|(key, _)| key == name);
        named.map(|(_, value)| value.as_str()).collect()
    }
}

fn get(addr: SocketAddr, path: &str) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", addr.port())).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    // HTTP/1.0 gets a body without chunks.
    write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: localhost\r\nOrigin: https://app.example\r\n\r\n"
    )
    .unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    Reply {
        status: status.parse().unwrap(),
        headers: lines
            .filter_map(|line| line.split_once(": "))
            .map(|(name, value)| (name.to_lowercase(), value.to_string()))
            .collect(),
        body: body.to_string(),
    }
}

const ROUTES: &str = r#"
get("/wrapped", fn(req) {
    map { "status": Some(404), "headers": Some(map { "x-some": Some("a"), "x-ok": Ok(7) }), "body": Ok("gone") }
})
get("/plain", fn(req) {
    map {
        "status": 429,
        "headers": map {
            "retry-after": 5, "x-half": 0.5, "x-on": true, "x-list": [1, Some("two"), None, "three"],
            "x-none": None, "x-missing": req.headers["x-not-sent"], "x-unit": (), "x-text": "fine"
        },
        "body": 12
    }
})
get("/unsafe", fn(req) {
    map {
        "status": 200,
        "headers": map { "x-break": "private detail\r\nx-added: 1", "x-cut": ["a", "private detail\n"], "x bad": "b", "x-accent": "é" },
        "body": "page"
    }
})
get("/empty", fn(req) { map { "status": 200, "headers": map {}, "body": None } })
get("/defaults", fn(req) { map { "body": "only a body" } })
get("/status-err", fn(req) { map { "status": Err("private detail"), "headers": map {}, "body": "x" } })
get("/status-none", fn(req) { map { "status": None, "headers": map {}, "body": "x" } })
get("/status-text", fn(req) { map { "status": "404", "headers": map {}, "body": "x" } })
get("/status-wide", fn(req) { map { "status": 65736, "headers": map {}, "body": "x" } })
get("/header-err", fn(req) { map { "status": 200, "headers": map { "x-bad": Err("private detail") }, "body": "x" } })
get("/header-map", fn(req) { map { "status": 200, "headers": map { "x-bad": map { "private detail": 1 } }, "body": "x" } })
get("/list-err", fn(req) { map { "status": 200, "headers": map { "x-bad": ["a", Err("private detail")] }, "body": "x" } })
get("/headers-text", fn(req) { map { "status": 200, "headers": "private detail", "body": "x" } })
get("/body-err", fn(req) { map { "status": 200, "headers": map {}, "body": Some(Err("private detail")) } })
get("/body-map", fn(req) { map { "status": 200, "headers": map {}, "body": map { "private detail": 1 } } })
"#;

const LISTEN: &str = "listen(0, map { \"readiness\": \"json\" })\n";

/// Every path that can't be sent as the handler wrote it, and what the log says.
const BROKEN: [(&str, &str); 10] = [
    ("/status-err", "the response's status is an Err"),
    ("/status-none", "the response's status is None"),
    ("/status-text", "the response's status is a String"),
    ("/status-wide", "the response's status is 65736"),
    ("/header-err", "the response's 'x-bad' header is an Err"),
    ("/header-map", "the response's 'x-bad' header is a Map"),
    ("/list-err", "the response's 'x-bad' header is an Err"),
    ("/headers-text", "the response's headers are a String"),
    ("/body-err", "the response's body is an Err"),
    ("/body-map", "the response's body is a Map"),
];

fn start(source: &str, env: &[(&str, &str)]) -> (Fixture, SocketAddr) {
    let mut server = Fixture::start(source, &["run"], env);
    let addr = server.ready();
    (server, addr)
}

#[test]
fn wrapped_values_and_numbers_reach_the_client() {
    for env in [
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "3")][..],
        &[("NTNT_ENV", "development")],
    ] {
        let (server, addr) = start(&format!("{ROUTES}{LISTEN}"), env);

        let reply = get(addr, "/wrapped");
        assert_eq!((reply.status, reply.body.as_str()), (404, "gone"));
        assert_eq!(reply.all("x-some"), ["a"]);
        assert_eq!(reply.all("x-ok"), ["7"]);

        let reply = get(addr, "/plain");
        assert_eq!((reply.status, reply.body.as_str()), (429, "12"));
        assert_eq!(reply.all("retry-after"), ["5"]);
        assert_eq!(reply.all("x-half"), ["0.5"]);
        assert_eq!(reply.all("x-on"), ["true"]);
        assert_eq!(reply.all("x-list"), ["1", "two", "three"]);
        assert_eq!(reply.all("x-text"), ["fine"]);
        for name in ["x-none", "x-missing", "x-unit"] {
            assert!(reply.all(name).is_empty(), "{name}");
        }

        let reply = get(addr, "/unsafe");
        assert_eq!((reply.status, reply.body.as_str()), (200, "page"));
        assert_eq!(reply.all("x-cut"), ["a"]);
        assert_eq!(reply.all("x-accent"), ["é"]);
        for name in ["x-break", "x-added", "x bad"] {
            assert!(reply.all(name).is_empty(), "{name}");
        }
        let log = server.stderr();
        for name in ["x-break", "x-cut", "x bad"] {
            let line = format!("response header {name:?} was left out");
            assert_eq!(log.matches(&line).count(), 1, "{log}");
        }
        assert!(!log.contains("private detail"), "{log}");

        let reply = get(addr, "/empty");
        assert_eq!((reply.status, reply.body.as_str()), (200, ""));
        let reply = get(addr, "/defaults");
        assert_eq!((reply.status, reply.body.as_str()), (200, "only a body"));
    }
}

#[test]
fn a_response_that_cannot_be_sent_is_a_logged_500() {
    for mode in ["production", "development"] {
        let (server, addr) = start(&format!("{ROUTES}{LISTEN}"), &[("NTNT_ENV", mode)]);
        for (path, problem) in BROKEN {
            let reply = get(addr, path);
            assert_eq!(reply.status, 500, "{mode} {path}");
            assert!(!reply.body.contains("private detail"), "{mode} {path}");
            // The reply is sent after the log line is written.
            let log = server.stderr();
            let line = log
                .lines()
                .find(|line| line.contains(&format!("GET {path} ")));
            let line = line.unwrap_or_else(|| panic!("{mode} {path}: {log}"));
            assert!(line.contains(problem), "{mode} {path}: {line}");
            assert!(!log.contains("private detail"), "{mode} {path}: {log}");
        }
    }
}

/// The app's own error page answers for its handlers. Anything else that
/// answers a request gets the built-in page, with the app's CORS headers.
#[test]
fn every_source_of_a_response_follows_the_rule() {
    let source = format!(
        r#"
enable_cors(map {{ "origins": ["https://app.example"] }})
on_error(fn(req, error) {{
    if req.path == "/error-page-breaks" {{ return map {{ "status": Err("again") }} }}
    return map {{ "status": Some(503), "headers": map {{ "x-from": Some("on_error") }}, "body": "sorry" }}
}})
on_not_found(fn(req) {{
    if req.path == "/lost" {{ return map {{ "status": Some(404), "body": Some("no page") }} }}
    return map {{ "status": "404", "body": "text status" }}
}})
use_middleware(fn(req) {{
    if req.path == "/stopped" {{ return map {{ "status": Some(401), "headers": map {{ "x-from": Ok("middleware") }}, "body": Some("stop") }} }}
    if req.path == "/stopped-badly" {{ return map {{ "status": Err("boom") }} }}
    return req
}})
get("/stopped", fn(req) {{ map {{ "status": 200, "body": "handler" }} }})
get("/stopped-badly", fn(req) {{ map {{ "status": 200, "body": "handler" }} }})
get("/error-page-breaks", fn(req) {{ map {{ "status": Err("boom") }} }})
{ROUTES}{LISTEN}"#
    );
    let (server, addr) = start(&source, &[("NTNT_ENV", "production")]);

    let reply = get(addr, "/status-err");
    assert_eq!((reply.status, reply.body.as_str()), (503, "sorry"));
    assert_eq!(reply.all("x-from"), ["on_error"]);

    let reply = get(addr, "/stopped");
    assert_eq!((reply.status, reply.body.as_str()), (401, "stop"));
    assert_eq!(reply.all("x-from"), ["middleware"]);
    let reply = get(addr, "/stopped-badly");
    assert_eq!(reply.status, 500);
    assert_eq!(
        reply.all("access-control-allow-origin"),
        ["https://app.example"]
    );
    assert_eq!(get(addr, "/error-page-breaks").status, 500);

    let reply = get(addr, "/lost");
    assert_eq!((reply.status, reply.body.as_str()), (404, "no page"));
    let reply = get(addr, "/lost-badly");
    assert_eq!(reply.status, 404);
    assert!(!reply.body.contains("text status"));
    assert!(
        server
            .stderr()
            .contains("on_not_found | Type error: the response's status is a String"),
        "{}",
        server.stderr()
    );
}
