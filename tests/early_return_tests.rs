//! `?`, `return`, `break` and `continue` leave from anywhere in an expression
//! (#758).
#[path = "support/system_fixture.rs"]
mod system_fixture;
use std::io::{Read, Write};
use std::net::TcpStream;
use system_fixture::{Fixture, HANG_GUARD};

const PRELUDE: &str = r##"
import { join } from "std/string"
struct Point { x: Int, y: Int }
enum Shape { Dot, Circle(Int) }
fn fail() { return Err("stop") }
fn nothing() { return None }
fn late(value) { print("LATE")
    return value }
fn take(a, b) { print("LATE")
    return a }
let items = [1, 2, 3]
let mut shared = "unchanged"
"##;

/// Run `source` and return what it printed. It must not warn.
fn run(source: &str, mode: &str) -> String {
    let (stdout, stderr) = run_with_warnings(source, mode);
    assert!(stderr.is_empty(), "{mode}: {source}\n{stdout}{stderr}");
    stdout
}

fn run_with_warnings(source: &str, mode: &str) -> (String, String) {
    let mut fixture = Fixture::start(
        &format!("{PRELUDE}{source}"),
        &["run"],
        &[("NTNT_TYPE_MODE", mode), ("NTNT_LINT_MODE", "warn")],
    );
    let ok = fixture.wait().success();
    let (stdout, stderr) = (fixture.stdout(), fixture.stderr());
    assert!(ok, "{mode}: {source}\n{stdout}{stderr}");
    (stdout, stderr)
}

/// Statements with `EARLY` in each place an expression can have a part.
/// `late()` and `take()` print, so nothing after it may run.
const PLACES: &[&str] = &[
    "let x = EARLY",
    "EARLY",
    "return EARLY",
    // Calls
    "take(EARLY, late(1))",
    "let x = take(1, EARLY)",
    "print(str(EARLY))",
    "print(len(EARLY))",
    "EARLY.take(late(1))",
    "1.take(EARLY)",
    "(EARLY)(late(1))",
    "print(join([\"a\", EARLY, late(\"b\")], \",\"))",
    // Operators
    "let x = EARLY + late(1)",
    "let x = 1 + EARLY",
    "let x = \"a\" + EARLY",
    "let x = EARLY == late(1)",
    "let x = 1 < EARLY",
    "let x = -EARLY",
    "let x = !EARLY",
    "let x = EARLY && late(true)",
    "let x = true && EARLY",
    "let x = EARLY || late(true)",
    "let x = false || EARLY",
    "let x = EARLY ?? late(1)",
    "let x = None ?? EARLY",
    "let x = (EARLY)?",
    // Collections and values
    "let x = [EARLY, late(1)]",
    "let x = map { \"a\": EARLY, \"b\": late(1) }",
    "let x = map { EARLY: late(1) }",
    "let x = Point { x: EARLY, y: late(1) }",
    "let x = Shape::Circle(EARLY)",
    "let x = Some(EARLY)",
    "let x = EARLY..late(3)",
    "let x = 0..EARLY",
    "let x = \"a #{EARLY} #{late(1)}\"",
    "let x = EARLY.name",
    "let x = EARLY[late(0)]",
    "let x = items[EARLY]",
    // Assignment
    "shared = EARLY",
    "let mut m = map { \"a\": 1 }\n    m[\"a\"] = EARLY",
    "let mut m = [1]\n    m[EARLY] = 2",
    "let mut a = [1]\n    a = a + [EARLY]",
    "let mut a = [1]\n    a = push(a, EARLY)",
    "let mut a = \"a\"\n    a = a + EARLY",
    "let mut p = Point { x: 1, y: 2 }\n    p.x = EARLY",
    // Conditions and blocks
    "if EARLY { print(\"LATE\") } else { print(\"LATE\") }",
    "if true && EARLY { print(\"LATE\") }",
    "let x = if EARLY { late(1) } else { late(2) }",
    "let x = if true { EARLY } else { 2 }",
    "while EARLY { print(\"LATE\")\n        break }",
    "for x in EARLY { print(\"LATE\") }",
    "for x in [1, 2] { take(EARLY, 1) }",
    "match EARLY { _ => print(\"LATE\") }",
    "match 1 { _ if EARLY => print(\"LATE\"), _ => print(\"LATE\") }",
    "let x = match 1 { _ => str(EARLY) }",
    "let x = { take(EARLY, 1) }",
    "let x = try { take(EARLY, 1) }",
    "let x = str(EARLY) otherwise { return late(1) }",
];

#[test]
fn an_early_return_leaves_from_every_place() {
    for (early, expected) in [
        ("fail()?", "error: stop"),
        ("nothing()?", "none"),
        ("(match 1 { _ => { return \"left\" } })", "left"),
    ] {
        let mut source = String::new();
        for (n, place) in PLACES.iter().enumerate() {
            let body = place.replace("EARLY", early);
            source += &format!(
                "fn case{n}() {{\n    {body}\n    return \"CONTINUED\"\n}}\nprint(\"{n} #{{case{n}()}}\")\n"
            );
        }
        source += "print(shared)\n";
        for mode in ["forgiving", "warn", "strict"] {
            let output = run(&source, mode);
            let mut lines = output.lines();
            for (n, place) in PLACES.iter().enumerate() {
                assert_eq!(
                    lines.next(),
                    Some(format!("{n} {expected}").as_str()),
                    "{mode}: {early} in {place}\n{output}"
                );
            }
            assert_eq!(lines.collect::<Vec<_>>(), ["unchanged"], "{mode}: {early}");
        }
    }
}

#[test]
fn values_still_come_through() {
    let source = r##"
fn one() { return Ok(1) }
fn yes() { return Some(true) }
fn all() {
    let list = [one()?, one()? + 1]
    let data = map { "a": one()? }
    if yes()? && !(!yes()?) { print("yes") }
    return "#{list} #{data["a"]} #{take(one()?, 2)} #{items[one()?]} #{-one()?}"
}
print(all())
"##;
    assert_eq!(run(source, "strict"), "yes\nLATE\n[1, 2] 1 1 2 -1\n");
}

#[test]
fn break_and_continue_leave_from_inside_an_expression() {
    let source = r##"
fn skip_and_stop(values) {
    let mut seen = []
    for value in values {
        let kept = "v" + str(match value {
            2 => { continue },
            4 => { break },
            _ => value,
        })
        let tried = try { if value == 3 { continue } else { value } }
        seen = push(seen, kept)
    }
    return join(seen, ",")
}
print(skip_and_stop([0, 1, 2, 3, 4, 5]))
for i in [1, 2] { let x = if i == 1 { continue } else { i }
    print("x #{x}") }
fn stray() { break }
for i in [1, 2] { let x = [stray()]
    print("loop #{i}") }
"##;
    assert_eq!(run(source, "warn"), "v0,v1\nx 2\nloop 1\nloop 2\n");
}

#[test]
fn cleanup_runs_and_lambdas_leave_only_themselves() {
    let source = r##"
fn cleaned() {
    defer print("cleaned")
    take(fail()?, 1)
    return "CONTINUED"
}
print(cleaned())
fn outer() {
    let inner = fn() { str(fail()?) }
    return "outer kept #{is_err(inner())}"
}
print(outer())
fn defaults(a = fail()?) { return "CONTINUED" }
print(defaults())
"##;
    assert_eq!(
        run(source, "strict"),
        "cleaned\nerror: stop\nouter kept true\nerror: stop\n"
    );
}

/// A clause or a template slot isn't part of a function's body. There `?` gives
/// the `Err` or `None` itself, which is a no.
#[test]
fn clauses_and_templates_read_the_error_as_no() {
    let source = r##"
fn guarded(x) requires fail()? { return "CONTINUED" }
print(is_err(try { guarded(1) }))
fn checked(x) ensures nothing()? { return x }
print(is_err(try { checked(1) }))
fn page() { return """[{{#if fail()?}}LATE{{#else}}no{{/if}}][{{ nothing()? }}]""" }
print(page())
"##;
    let (stdout, stderr) = run_with_warnings(source, "strict");
    assert_eq!(stdout, "true\ntrue\n[no][]\n");
    assert!(stderr.contains("counted as no"), "{stderr}");
}

/// Nobody is left to get the value, so the program must not look finished.
#[test]
fn a_program_that_stops_early_on_a_failure_says_so() {
    for (source, expected) in [
        ("let x = fail()?", "stopped early: error: stop"),
        ("print(str(fail()?))", "stopped early: error: stop"),
        ("export let x = str(fail()?)", "stopped early: error: stop"),
        ("listen(int(\"80x80\")?)", "stopped early: error:"),
        ("listen(nothing()?)", "stopped early: a value was None"),
    ] {
        let mut fixture = Fixture::start(
            &format!("{PRELUDE}{source}\nprint(\"CONTINUED\")\n"),
            &["run"],
            &[("NTNT_LINT_MODE", "warn")],
        );
        assert!(!fixture.wait().success(), "{source}");
        assert_eq!(fixture.stdout(), "", "{source}");
        assert!(
            fixture.stderr().contains(expected),
            "{source}: {}",
            fixture.stderr()
        );
    }
}

#[test]
fn middleware_that_fails_refuses_the_request() {
    let source = r##"
import { text, status } from "std/http/server"
fn role(req) { return None }
use_middleware(fn(req) {
    if req.path == "/let" { let found = role(req)?
        return req }
    if req.path == "/condition" { if len(role(req)?) < 10 { return status(401, "short") } }
    if req.path == "/err" { return Err("private detail") }
    if req.path == "/none" { return None }
    if req.path == "/wrapped" { return Some(status(401, "wrapped")) }
    if req.path == "/ok" { return Ok(req) }
})
for path in ["/let", "/condition", "/err", "/none", "/wrapped", "/ok", "/nothing"] {
    get(path, fn(req) { return text("SECRET") })
}
listen(0, map { "readiness": "json" })
"##;
    let mut server = Fixture::start(source, &["run"], &[("NTNT_ENV", "production")]);
    let addr = server.ready();
    for (path, code) in [
        ("/let", 403),
        ("/condition", 403),
        ("/err", 403),
        ("/none", 403),
        ("/wrapped", 401),
        ("/ok", 200),
        ("/nothing", 200),
    ] {
        let mut stream = TcpStream::connect(("127.0.0.1", addr.port())).unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        write!(stream, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.contains(&format!(" {code} ")), "{path}: {reply}");
        assert_eq!(reply.contains("SECRET"), code == 200, "{path}: {reply}");
    }
    let log = server.stderr();
    assert_eq!(log.matches("middleware returned None").count(), 3, "{log}");
    assert_eq!(
        log.matches("middleware returned an Err").count(),
        1,
        "{log}"
    );
    assert!(!log.contains("private detail"), "{log}");
}
