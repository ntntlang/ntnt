//! How many values a handler may parse out of a request body (`NTNT_MAX_BODY_VALUES`).

#[path = "support/system_fixture.rs"]
mod fixture;

use fixture::{Fixture, HANG_GUARD};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Command;

const APP: &str = r##"
import { parallel } from "std/concurrent"
import { text, parse_form, parse_json as parse_request } from "std/http/server"
import { parse_json } from "std/json"
import { get_json, open, set } from "std/kv"
import { trim } from "std/string"
import { parse_query } from "std/url"

fn reply(result) {
    match result {
        Ok(_) => { return text("parsed") }
        Err(message) => { return text(message) }
    }
}

post("/request", fn(req) { return reply(parse_request(req)) })
post("/text", fn(req) { return reply(parse_json(trim(req.body))) })
post("/task", fn(req) {
    let body = req.body
    let results = parallel([fn() {
        match parse_json(body) {
            Ok(_) => "parsed",
            Err(_) => "refused",
        }
    }]) otherwise { return text(str(err)) }
    return text(unwrap(results[0]))
})
post("/form", fn(req) { return text("fields #{len(parse_form(req))}") })
post("/query", fn(req) { return text("fields #{len(parse_query(req.body))}") })
post("/stored", fn(req) {
    let store = unwrap(open(":memory:"))
    unwrap(set(store, "list", "[1, 2, 3, 4, 5, 6, 7, 8, 9]"))
    return text("stored #{len(get_json(store, "list", []))}")
})
post("/other", fn(req) { return reply(parse_json("[1, 2, 3, 4, 5, 6, 7, 8, 9]")) })
listen(0, map { "fixture": true, "readiness": "json" })
"##;

fn start(setting: Option<&str>) -> (Fixture, SocketAddr) {
    let mut env = vec![("NTNT_TIMEOUT", "86400")];
    if let Some(setting) = setting {
        env.push(("NTNT_MAX_BODY_VALUES", setting));
    }
    let mut server = Fixture::start_with_command(APP, &env, |file| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command
            .arg("run")
            .arg(file)
            .env_remove("NTNT_MAX_BODY_SIZE")
            .env_remove("NTNT_MAX_BODY_VALUES");
        command
    });
    let addr = server.ready();
    (server, addr)
}

/// HTTP/1.0, so the reply is not chunked and ends when the server closes.
fn post(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_string())
}

#[test]
fn json_in_a_body_is_limited_wherever_it_is_parsed() {
    let (server, addr) = start(Some("4"));
    // The array counts too, and so does every nested value.
    for allowed in [
        "[1,2,3]",
        r#"{"a":{"b":[1]}}"#,
        r#" "a, long, string, is, one, value" "#,
    ] {
        for path in ["/request", "/text", "/task"] {
            assert_eq!(
                post(addr, path, allowed),
                (200, "parsed".into()),
                "{path} {allowed}"
            );
        }
    }
    for refused in ["[1,2,3,4]", r#"{"a":{"b":[1,2]}}"#, "[[],[],[],[]]"] {
        for path in ["/request", "/text"] {
            let (status, message) = post(addr, path, refused);
            assert_eq!(status, 200);
            assert!(
                message.starts_with("Request body has more than 4 JSON values."),
                "{path} {refused}: {message}"
            );
        }
        assert_eq!(
            post(addr, "/task", refused),
            (200, "refused".into()),
            "{refused}"
        );
    }
    // The application may not report it, so the log names the setting.
    let log = server.stderr();
    assert!(
        log.contains("[WARN] Request body has more than 4 JSON values. Set NTNT_MAX_BODY_VALUES to allow more."),
        "{log}"
    );
}

#[test]
fn form_fields_in_a_body_are_limited() {
    let (_server, addr) = start(Some("4"));
    for path in ["/form", "/query"] {
        assert_eq!(
            post(addr, path, "a=1&b&c=&d=4"),
            (200, "fields 4".into()),
            "{path}"
        );
        // Repeats are counted before they replace each other.
        for refused in ["a=1&b&c=&d=4&e", "a&a&a&a&a"] {
            assert_eq!(post(addr, path, refused).0, 500, "{path} {refused}");
        }
    }
}

#[test]
fn text_that_did_not_come_from_the_body_is_not_limited() {
    let (_server, addr) = start(Some("4"));
    assert_eq!(post(addr, "/other", "x"), (200, "parsed".into()));
    // Even when the body is longer than the stored value.
    let long = "x".repeat(1000);
    assert_eq!(post(addr, "/stored", &long), (200, "stored 9".into()));
}

#[test]
fn default_allows_500_000_values_and_any_single_string_within_the_size_limit() {
    let (_server, addr) = start(None);
    let array = |values: usize| format!("[{}0]", "0,".repeat(values - 2));
    assert_eq!(
        post(addr, "/request", &array(500_000)),
        (200, "parsed".into())
    );
    let (_, message) = post(addr, "/request", &array(500_001));
    assert!(
        message.starts_with("Request body has more than 500000"),
        "{message}"
    );

    let upload = format!(r#"{{"data":"{}"}}"#, "x".repeat(9 * 1024 * 1024));
    assert_eq!(post(addr, "/request", &upload), (200, "parsed".into()));
}
