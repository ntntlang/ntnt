//! Lint reports a comparison that can never match because one side is still
//! wrapped in `Some` or `Ok`, and nothing else.

use std::process::Command;

#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;

/// The messages about wrapped values that lint gives for `code`.
fn reported(code: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.tnt"), code).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["lint", "--quiet", "app.tnt"])
        .current_dir(dir.path())
        .bounded_output();
    let text = String::from_utf8(out.stdout).unwrap();
    let json = &text[text.find('{').unwrap_or(0)..=text.rfind('}').unwrap_or(0)];
    let report: serde_json::Value = serde_json::from_str(json).unwrap_or_else(|e| {
        panic!("{e}: {text}{}", String::from_utf8_lossy(&out.stderr));
    });
    let mut found = Vec::new();
    for file in report["files"].as_array().unwrap() {
        for issue in file["issues"].as_array().unwrap() {
            let message = issue["message"].as_str().unwrap();
            if message.contains("never equals a plain") {
                found.push(format!("{}: {message}", issue["line"]));
            }
        }
    }
    found
}

const IMPORTS: &str = r#"import { get_env as env, get_env } from "std/env"
import { read_file } from "std/fs"
import { includes, first, get_key } from "std/collections"
import { get_cookie } from "std/http/server"
"#;

#[test]
fn a_comparison_that_can_never_match_is_reported() {
    for (code, expected) in [
        (
            r#"print(get_env("MODE") == "worker")"#,
            "'==' is always false here: `get_env()` returns an Option, which never equals a plain String",
        ),
        (
            r#"print("worker" != env("MODE"))"#,
            "'!=' is always true here: `env()` returns an Option, which never equals a plain String",
        ),
        (
            "let mode = get_env(\"MODE\")\nif mode != None { print(mode == \"worker\") }",
            "'==' is always false here: `mode` is an Option",
        ),
        (r#"print(read_file("a") == "x")"#, "`read_file()` returns a Result"),
        (r#"print(int("5") == 5)"#, "`int()` returns a Result"),
        (r#"print(first([1, 2]) == 1)"#, "`first()` returns an Option"),
        (r#"print([1, 2].first() == 1)"#, "`first()` returns an Option"),
        (r#"print(find([1], fn(x) { true }) == 1)"#, "`find()` returns an Option"),
        (
            "fn show(req) { return get_cookie(req, \"theme\") == \"dark\" }",
            "`get_cookie()` returns an Option",
        ),
        (
            r#"print(match get_env("MODE") { "worker" => 1, _ => 2 })"#,
            "This arm never matches: `get_env()` returns an Option",
        ),
        (
            r#"print(includes(["a", "b"], get_env("MODE")))"#,
            "includes() is always false here: `get_env()` returns an Option",
        ),
    ] {
        let found = reported(&format!("{IMPORTS}{code}\n"));
        assert_eq!(found.len(), 1, "{code}: {found:?}");
        assert!(found[0].contains(expected), "{code}: {found:?}");
    }
}

#[test]
fn a_comparison_that_can_match_is_not() {
    for code in [
        // Compared with something wrapped, or with nothing.
        r#"print(get_env("MODE") == None)"#,
        r#"print(get_env("MODE") == Some("worker"))"#,
        r#"print(get_env("MODE") == get_env("OTHER"))"#,
        // The value was taken out.
        r#"print((get_env("MODE") ?? "") == "worker")"#,
        r#"print(unwrap(get_env("MODE")) == "worker")"#,
        "fn f() {\n    let mode = get_env(\"MODE\") otherwise { return false }\n    return mode == \"worker\"\n}",
        r#"print(match get_env("MODE") { Some("worker") => 1, _ => 2 })"#,
        // A default makes these return the plain value.
        r#"print(first([1], 0) == 1)"#,
        r#"print(get_key(map { "a": 1 }, "a", 0) == 1)"#,
        // A map lookup and an app's own function give plain values.
        "let row = map { \"status\": \"new\" }\nprint(row[\"status\"] == \"new\")",
        "fn mode() -> String? { return \"worker\" }\nprint(mode() == \"worker\")",
        // Another thing with the same name.
        "fn check(get_env) { return get_env(\"MODE\") == \"worker\" }",
        "let mode = get_env(\"MODE\")\nfn check(mode) { return mode == \"worker\" }",
        // It may have changed since.
        "let mut mode = get_env(\"MODE\")\nmode = \"worker\"\nprint(mode == \"worker\")",
    ] {
        let found = reported(&format!("{IMPORTS}{code}\n"));
        assert!(found.is_empty(), "{code}: {found:?}");
    }
}

/// What lint says about these is also what happens.
#[test]
fn the_reported_comparisons_never_match() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("app.tnt"),
        format!(
            r#"{IMPORTS}
let mode = get_env("MODE")
print(mode == "worker")
if mode != None {{ print(mode == "worker") }}
print(match mode {{ "worker" => true, _ => false }})
print(includes(["worker"], mode))
print(first([1, 2]) == 1)
print(int("5") == 5)
"#
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["run", "app.tnt"])
        .current_dir(dir.path())
        .env("MODE", "worker")
        .bounded_output();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "false\n".repeat(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
