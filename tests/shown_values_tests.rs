//! What a visitor gets when a header, a page or a link holds an optional value,
//! a result or nothing, and what the log says about it.

use std::io::{Read, Write};
use std::net::TcpStream;

#[path = "support/system_fixture.rs"]
mod fixture;
use fixture::{Fixture, HANG_GUARD};

fn get(app: &mut Fixture, path: &str) -> String {
    let mut stream = TcpStream::connect(app.ready()).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

#[test]
fn a_header_is_sent_as_the_value_it_holds_or_left_out() {
    let mut app = Fixture::start(
        r#"
import { response } from "std/http/server"
get("/", fn(req) {
    return response(200, map {
        "x-app-text": "t", "retry-after": 5, "x-app-float": 1.5, "x-app-bool": true,
        "x-app-some": Some("s"), "x-app-ok": Ok(7), "x-app-list": ["a", Some("b"), None],
        "x-app-none": None, "x-app-err": Err("private detail"), "x-app-map": map { "a": 1 }
    }, "body")
})
listen(0, map { "readiness": "json" })
"#,
        &["run"],
        &[("NTNT_WORKERS", "1")],
    );
    let answer = get(&mut app, "/");
    let mut sent: Vec<_> = answer
        .lines()
        .filter(|line| line.starts_with("x-app") || line.starts_with("retry"))
        .collect();
    sent.sort_unstable();
    assert_eq!(
        sent,
        [
            "retry-after: 5",
            "x-app-bool: true",
            "x-app-float: 1.5",
            "x-app-list: a",
            "x-app-list: b",
            "x-app-ok: 7",
            "x-app-some: s",
            "x-app-text: t",
        ],
        "{answer}"
    );
    let log = app.stderr();
    assert!(
        log.contains(r#"The response header "x-app-err" was left out: its value is an Err"#),
        "{log}"
    );
    assert!(
        log.contains(r#"The response header "x-app-map" was left out: a Map can't be sent"#),
        "{log}"
    );
    assert!(
        !log.contains("x-app-none") && !log.contains("private detail"),
        "{log}"
    );
}

#[test]
fn a_page_shows_nothing_for_a_missing_value_and_logs_an_error() {
    let mut app = Fixture::start(
        r##"
import { html } from "std/http/server"
import { build_query } from "std/url"
get("/", fn(req) {
    let user = map { "name": Some("Ada"), "nick": None, "none": None, "plan": Err("private detail") }
    return html("""<p>{{user.name}} {{user.nick}} {{user["plan"]}} {{{user.nick}}} {{user.nick | default("-")}} {{missing}}|{{user.none | uppercase}}|{{{user.nick | trim}}}|{{Some(None)}}|{{user.nick | upper | default("-")}}|{{user.nick | json}}</p>""")
})
get("/link", fn(req) { return html(build_query(map { "page": None })) })
listen(0, map { "readiness": "json" })
"##,
        &["run"],
        &[("NTNT_WORKERS", "1")],
    );
    let answer = get(&mut app, "/");
    assert!(
        answer.contains("<p>Ada  error: private detail  - ||||-|null</p>"),
        "{answer}"
    );
    get(&mut app, "/");
    get(&mut app, "/link");
    let log = app.stderr();
    let warnings: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("[WARN]"))
        .collect();
    // Each once, however often the page is asked for.
    assert_eq!(warnings.len(), 2, "{log}");
    assert!(
        warnings[0].contains(r#"A template shows an error as text: {{user["plan"]}}"#),
        "{log}"
    );
    assert!(warnings[1].contains("build_query()"), "{log}");
    assert!(!log.contains("private detail"), "{log}");
}
