//! What reaches a job, a store, a database or a file when an app sends
//! `Some`, `None`, `Ok` or `Err`.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::{BoundedOutput, DEADLINE};

/// Stops the worker however the test ends.
struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run an app in its own folder. Gives its output and its errors.
fn run(source: &str, mode: &str) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.tnt"), source).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["run", "app.tnt"])
        .current_dir(dir.path())
        .env("NTNT_TYPE_MODE", mode)
        .env_remove("NTNT_ENV")
        .bounded_output();
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    (text(out.stdout), text(out.stderr))
}

fn prints(source: &str, expected: &[&str]) {
    for mode in ["warn", "strict"] {
        let (out, err) = run(source, mode);
        assert_eq!(out.lines().collect::<Vec<_>>(), expected, "{mode}: {err}");
    }
}

fn stops(source: &str, message: &str) {
    for mode in ["warn", "strict"] {
        let (out, err) = run(source, mode);
        assert!(err.contains(message), "{mode}: {out}{err}");
        assert!(!out.contains("went on"), "{mode}: {out}");
    }
}

const JOB: &str = r#"
import { configure_queue, enqueue, enqueue_batch, batch, assert_enqueued } from "std/jobs"
job Send on mail (retry: 1) { perform(to: Any) { print(to) } }
job Once on mail (unique: 60) { perform(to: Any) { print(to) } }
let _q = unwrap(configure_queue(map { "mode": "testing" }))
"#;

#[test]
fn a_job_gets_what_some_and_ok_hold() {
    let app = format!(
        r#"{JOB}
let address = "ada@example.com"
let _a = unwrap(enqueue("Send", map {{ "to": Some(address), "more": [Ok(map {{ "n": Some(1) }})] }}))
print(unwrap(assert_enqueued("Send", map {{ "to": address, "more": [map {{ "n": 1 }}] }})))
print(unwrap(assert_enqueued("Send", map {{ "to": Some(address) }})))
let _b = unwrap(enqueue("Once", map {{ "to": Ok(address) }}))
print(unwrap(assert_enqueued("Once", map {{ "to": address }})))
let _c = unwrap(enqueue_batch("Send", [map {{ "to": Some("bob") }}]))
print(unwrap(assert_enqueued("Send", map {{ "to": "bob" }})))
"#
    );
    prints(&app, &["true"; 4]);
}

#[test]
fn a_worker_receives_the_value() {
    let app = r#"
import { configure_queue, enqueue, work_jobs } from "std/jobs"
job Send on mail (retry: 1) {
    perform(to: Any, nested: Any) {
        print("to=#{to} nested=#{nested}")
    }
}
let _q = unwrap(configure_queue(map { "store": "sqlite:./q.db" }))
let queued = enqueue("Send", map { "to": Some("ada"), "nested": map { "ok": Ok(7) } })
// A worker loads this file again, where enqueue does nothing.
if typeof(queued) == "Result" { unwrap(queued) }
work_jobs()
"#;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.tnt"), app).unwrap();
    let mut worker = Worker(
        Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["run", "app.tnt"])
            .current_dir(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let lines = BufReader::new(worker.0.stdout.take().unwrap()).lines();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = lines.map_while(Result::ok);
        let _ = send.send(lines.find(|line| line.starts_with("to=")));
    });
    let received = receive.recv_timeout(DEADLINE).expect("the job never ran");
    assert_eq!(received.as_deref(), Some("to=ada nested={ ok: 7 }"));
}

#[test]
fn a_job_refuses_an_err_and_names_it() {
    for call in [
        r#"enqueue("Send", map { "to": [Err("lookup failed")] })"#,
        r#"enqueue_batch("Send", [map { "to": "bob" }, map { "to": [Err("lookup failed")] }])"#,
        r#"enqueue(batch("b"), "Send", map { "to": [Err("lookup failed")] })"#,
    ] {
        stops(
            &format!("{JOB}\nlet _x = {call}\nprint(\"went on\")"),
            r#"A job can't store "to[0]": it is an Err (lookup failed)"#,
        );
    }
}

#[test]
fn rejected_session_updates_leave_the_saved_preferences_intact() {
    prints(
        r#"
import { enable_auth, sign_in_session, set_session, session_data, get_session } from "std/auth"
import { open, close } from "std/kv"
enable_auth([], map { "session_secret": "local fixture only", "cookie_secure": false })
let request = map { "method": "POST", "path": "/login", "headers": map {} }
let session = sign_in_session(redirect("/"), request, map { "subject_id": "fixture" })
let req = map { "headers": map { "cookie": session.headers["Set-Cookie"] } }
let store = unwrap(open(":memory:"))
let nested = [7]
for i in 1..126 { nested = [nested] }
unwrap(set_session(req, map { "theme": Some(Ok("light")), "items": nested }))
for bad in [Err("lookup failed"), store, open, map { "_batch_id": Some("test") }, map { "$serde_json::private::RawValue": "42" }, nested] {
    let result = set_session(req, map { "theme": "dark", "prefs": [Some(Ok(bad))] })
    let saved = unwrap(session_data(req))
    let full = unwrap(get_session(req))
    print(is_err(result) && saved.theme == "light" && full.data.theme == "light")
}
unwrap(close(store))
let leaf = unwrap(session_data(req)).items
for i in 1..126 { leaf = leaf[0] }
print(leaf[0] == 7)
// Ordinary fields and a non-leading marker are still data.
unwrap(set_session(req, map { "!": "ok", "$serde_json::private::RawValue": 7, "_batch_id": 2 }))
let ordinary = unwrap(session_data(req))
print(ordinary["$serde_json::private::RawValue"] == 7 && ordinary["_batch_id"] == 2)
unwrap(set_session(req, map { "only": [Ok(3), None] }))
let data = unwrap(session_data(req))
print(len(data) == 1 && data.only[0] == 3 && is_none(data.only[1]))
unwrap(set_session(req, map {}))
print(is_none(session_data(req)))
"#,
        &["true"; 10],
    );
}

const KV: &str = r#"
import { open, set, set_nx, get, has } from "std/kv"
let s = unwrap(open("k.db"))
"#;

#[test]
fn kv_stores_what_some_and_ok_hold() {
    let app = format!(
        r#"{KV}
let _a = unwrap(set(s, "text", Some("worker")))
print(unwrap(unwrap(get(s, "text"))) == "worker")
let _b = unwrap(set(s, "number", Ok(5)))
print(unwrap(unwrap(get(s, "number"))) == 5)
let _c = unwrap(set(s, "map", map {{ "some": Some(3), "ok": Ok([1]) }}))
let stored = unwrap(unwrap(get(s, "map")))
print(stored["some"] == 3 && len(stored["ok"]) == 1)
let _d = unwrap(set_nx(s, "new", Some("x")))
print(unwrap(unwrap(get(s, "new"))) == "x")
"#
    );
    prints(&app, &["true"; 4]);
}

#[test]
fn setting_a_key_to_none_deletes_it() {
    let app = format!(
        r#"{KV}
let _a = unwrap(set(s, "k", "old"))
let _b = unwrap(set(s, "k", None))
print(unwrap(has(s, "k")))
print(unwrap(get(s, "k")) == None)
for nothing in [None, (), Ok(()), Some(None)] {{
    let _c = unwrap(set(s, "again", 1))
    let _d = unwrap(set(s, "again", nothing))
    print(unwrap(has(s, "again")))
}}
"#
    );
    prints(&app, &["false", "true", "false", "false", "false", "false"]);
}

#[test]
fn kv_rejects_lookalike_options_without_changing_the_key() {
    prints(
        r#"
import { open, set, get_int, set_nx, has } from "std/kv"
let s = unwrap(open("k.db"))
enum Option { None(Int), Some(Int, Int) }
for value in [None(4), Some(1, 2), Ok(None(4)), map { "v": None(4) }] {
    let _old = unwrap(set(s, "k", 42))
    let answer = try { set(s, "k", value) }
    print(is_err(answer))
    print(get_int(s, "k", -1))
}
let inserted = try { set_nx(s, "other", Some(3, 4)) }
print(is_err(inserted))
print(unwrap(has(s, "other")))
"#,
        &[
            "true", "42", "true", "42", "true", "42", "true", "42", "true", "false",
        ],
    );
}

#[test]
fn kv_rejects_a_two_field_ok_instead_of_writing_its_first_field() {
    prints(
        r#"
import { open, set, get_int } from "std/kv"
let s = unwrap(open("k.db"))
let _old = unwrap(set(s, "k", 42))
enum Result { Ok(Int, Int), Err(String) }
let answer = try { set(s, "k", Ok(5, 6)) }
print(is_err(answer))
print(get_int(s, "k", -1))
"#,
        &["true", "42"],
    );
}

#[test]
fn kv_refuses_what_it_cannot_store() {
    for (value, message) in [
        (
            r#"Err("down")"#,
            r#"KV key "k" can't store this value: it is an Err (down)"#,
        ),
        (
            r#"map { "a": map { "b": Err("down") } }"#,
            r#"KV key "k" can't store "a.b": it is an Err (down)"#,
        ),
        (
            r#"map { "f": fn() { 1 } }"#,
            r#"KV key "k" can't store "f": Function is not data"#,
        ),
        ("print", r#"KV key "k" can't store this value: "#),
    ] {
        for set in ["set", "set_nx"] {
            let app = format!("{KV}\nlet _x = {set}(s, \"k\", {value})\nprint(\"went on\")");
            stops(&app, message);
        }
    }
    stops(
        &format!("{KV}\nlet _x = set_nx(s, \"k\", None)\nprint(\"went on\")"),
        r#"KV key "k" can't store this value: there is nothing in it"#,
    );
}

#[test]
fn sqlite_gets_what_some_and_ok_hold() {
    prints(
        r##"
import { connect, query, execute } from "std/db/sqlite"
let db = unwrap(connect(":memory:"))
fn kind(v) { return unwrap(query(db, "SELECT typeof(?) AS t", [v]))[0]["t"] }
print("#{kind(Some(5))} #{kind(Ok(2.5))} #{kind(Some(true))} #{kind(Some("x"))} #{kind(Some(None))}")
match query(db, "SELECT ? AS a, ? AS b", [1, Err("lookup failed")]) { Ok(_) => print("sent"), Err(e) => print(e) }
match execute(db, "CREATE TABLE t (a)", [Err("no")]) { Ok(_) => print("ran"), Err(e) => print(e) }
match query(db, "SELECT ? AS a, ? AS b", [1, [2, Err("no")]]) { Ok(_) => print("sent"), Err(e) => print(e) }
"##,
        &[
            "integer real integer text null",
            "Parameter 2 is an Err; handle it before the query",
            "Parameter 1 is an Err; handle it before the query",
            "Parameter 2 cannot bind Array to SQLite",
        ],
    );
}

#[test]
fn csv_writes_what_some_and_ok_hold() {
    let imports = r#"import { stringify, stringify_with_headers } from "std/csv""#;
    prints(
        &format!(
            r#"{imports}
print(stringify([["a", Some("b"), None, Ok(3)]]))
print(stringify_with_headers([map {{ "x": Some(1), "y": None }}], ["x", "y"]))
"#
        ),
        &["a,b,,3", "x,y", "1,"],
    );
    stops(
        &format!(
            r#"{imports}
let _x = stringify([["a"], ["b", Err("down")]])
print("went on")"#
        ),
        "CSV row 2, column 2 can't store this value: it is an Err (down)",
    );
    stops(
        &format!(
            r#"{imports}
let _x = stringify_with_headers([map {{ "x": Err("down") }}], ["x"])
print("went on")"#
        ),
        "CSV row 1, column x can't store this value: it is an Err (down)",
    );
}

#[test]
fn csv_refuses_what_is_not_data() {
    for (value, message) in [
        ("print", "CSV row 1, column 1 can't store this value: "),
        (r#"[1, Err("down")]"#, "store \"[1]\": it is an Err (down)"),
    ] {
        stops(
            &format!(
                r#"import {{ stringify }} from "std/csv"
let _x = stringify([[{value}]])
print("went on")"#
            ),
            message,
        );
    }
}

#[test]
fn csv_keeps_whitespace_inside_quotes_at_each_field_boundary() {
    prints(
        r#"
import { parse_csv } from "std/csv"
let rows = parse_csv("  \" a \" , b ,\"\tc\t\"\r\n\r\n\"\r\n\"\n\" say \"\"hi\"\", yes \"\r\"  \"")
print(len(rows))
print(rows[0][0] == " a " && rows[0][1] == "b" && rows[0][2] == "\tc\t")
print(rows[1][0] == "\r\n")
print(rows[2][0] == " say \"hi\", yes ")
print(rows[3][0] == "  ")
"#,
        &["4", "true", "true", "true", "true"],
    );
}

#[test]
fn csv_quotes_padded_values_and_keeps_distinct_header_keys() {
    prints(
        r#"
import { parse_csv, parse_with_headers, stringify, stringify_with_headers } from "std/csv"
let text = stringify([[Some(" x"), Ok("y "), "a b"], ["  "], ["\nend\r\n"]])
print(text == "\" x\",\"y \",a b\n\"  \"\n\"\nend\r\n\"")
let rows = parse_csv(text)
print(rows[0][0] == " x" && rows[0][1] == "y " && rows[1][0] == "  " && rows[2][0] == "\nend\r\n")
let headed = stringify_with_headers([map { "x": "first", " x ": " last " }], ["x", " x "])
print(headed == "x,\" x \"\nfirst,\" last \"")
let record = parse_with_headers(headed)[0]
print(record["x"] == "first" && record[" x "] == " last ")
"#,
        &["true"; 4],
    );
}

#[test]
fn a_single_empty_csv_header_is_not_a_blank_line() {
    prints(
        r#"
import { parse_with_headers, stringify_with_headers } from "std/csv"
let text = stringify_with_headers([map { "": "value" }], [""])
print(text == "\"\"\nvalue")
let rows = parse_with_headers(text)
print(len(rows) == 1 && rows[0][""] == "value")
"#,
        &["true", "true"],
    );
}

#[test]
fn a_row_with_one_empty_field_survives_csv() {
    prints(
        r#"
import { parse_csv, parse_with_headers, stringify, stringify_with_headers } from "std/csv"
let rows = parse_csv(stringify([["a"], [None], [""], ["b"]]))
print(len(rows))
print(rows[1][0] == "" && rows[3][0] == "b")
let maps = parse_with_headers(stringify_with_headers([map { "x": 1 }, map { "x": None }], ["x"]))
print(len(maps))
print(maps[1]["x"] == "")
print(len(parse_csv("a\n\nb\n")))
"#,
        &["4", "true", "2", "true", "2"],
    );
}

#[test]
fn json_holds_what_ok_holds() {
    prints(
        r#"
import { stringify } from "std/json"
import { json } from "std/http/server"
print(stringify(map { "x": Ok(map { "a": Some(1) }) }))
print(json(map { "x": [Ok(1), Ok("b")] })["body"])
"#,
        &[r#"{"x":{"a":1}}"#, r#"{"x":[1,"b"]}"#],
    );
}

#[test]
fn json_warns_about_an_err_and_keeps_its_text() {
    let app = r#"
import { stringify } from "std/json"
print(stringify(map { "x": Err("down") }))
"#;
    for mode in ["warn", "strict"] {
        let (out, err) = run(app, mode);
        assert_eq!(out.trim(), r#"{"x":"error: down"}"#, "{mode}");
        assert!(err.contains("[WARN] JSON holds an Err as text"), "{err}");
        assert!(!err.contains("down"), "{mode}: {err}");
    }
}
