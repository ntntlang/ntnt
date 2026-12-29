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
    reported_in(dir.path())
}

fn reported_in(dir: &std::path::Path) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["lint", "--quiet", "app.tnt"])
        .current_dir(dir)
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

/// Without the imports above, so each case has its own.
#[test]
fn what_a_name_means_decides_whether_it_is_reported() {
    for (code, count) in [
        // `get_env` needs no import, and a module can have another name.
        (r#"print(get_env("MODE") == "worker")"#, 1),
        ("import \"std/env\" as env\nprint(env.get_env(\"MODE\") == \"worker\")", 1),
        ("import * from \"std/fs\"\nprint(read_file(\"a\") == \"x\")", 1),
        // Files of the app that lint doesn't read don't hide what it imported.
        ("import { get_env } from \"std/env\"\nimport { a } from \"lib/a\"\nimport \"middleware/log\"\nprint(get_env(\"MODE\") == \"worker\")", 1),
        ("import { a } from \"lib/a\"\nprint(get_env(\"MODE\") == \"worker\")", 1),
        ("import * from \"lib/own_get_env\"\nprint(get_env(\"MODE\") == \"worker\")", 0),
        ("import * from \"std/fs\"\nprint(file_size(\"a\") == 0)", 1),
        ("import { get_env } from \"std/env\"\nimport * from \"lib/own_get_env\"\nprint(get_env(\"MODE\") == \"worker\")", 0),
        // Another line of the file runs first, or a module has the function.
        ("let mode = get_env(\"MODE\")\nlet check = fn() { return mode == \"worker\" }\nmode = \"worker\"\nprint(check())", 0),
        ("fn check(m) { return m.get_env(\"MODE\") == \"worker\" }\nimport \"lib/own\" as own\nprint(check(own))", 0),
        ("let mode = get_env(\"MODE\")\nfn show() { return mode == \"worker\" }\nmode\n    = \"worker\"\nprint(show())", 0),
        ("let mode = get_env(\"MODE\")\nlet show = fn() { return mode == \"worker\" }\nlet mode: String = \"worker\"\nprint(show())", 0),
        ("import { get_env as env } from \"std/env\"\nlet show = fn() { return env(\"MODE\") == \"worker\" }\nlet env = fn(name) { return \"worker\" }\nprint(show())", 0),
        ("fn f() {\n    fn int(s) { return 5 }\n    return int(\"5\") == 5\n}\nprint(f())", 0),
        ("import \"std/env\" as env\nenv.get_env = fn(name) { return \"worker\" }\nprint(env.get_env(\"MODE\") == \"worker\")", 0),
        ("let mode = get_env(\"MODE\")\njob Check on default {\n    perform() { print(mode == \"worker\") }\n}\nlet mode = \"worker\"", 0),
        // A file lint can't read may have a variable with that name.
        ("let mode = get_env(\"MODE\")\nimport * from \"lib/values\"\nprint(mode == \"worker\")", 0),
        ("import * from \"lib/values\"\nlet mode = Some(1)\nimport { get_env } from \"std/env\"\nlet name = get_env(\"MODE\")\nprint(name == \"worker\")", 1),
        ("import \"std/env\" as env\nlet show = fn() { return env.get_env(\"MODE\") == \"worker\" }\nimport \"lib/own\" as env\nprint(show())", 0),
        ("let mode = get_env(\"MODE\")\nlet show = fn() { return mode == \"worker\" }\nimport * from \"lib/values\"\nprint(show())", 0),
        ("import * from \"lib/values\"\nimport { get_env } from \"std/env\"\nlet mode = get_env(\"MODE\")\nlet show = fn() { return mode == \"worker\" }\nprint(show())", 1),
        // Text that looks like an assignment changes nothing.
        ("let mode = get_env(\"MODE\")\nprint(\"mode=worker\")\nprint(mode == \"worker\")", 1),
        // Everything a standard module has replaces what had its name, and
        // nothing else.
        ("import { get_env as upper } from \"std/env\"\nimport * from \"std/string\"\nprint(upper(\"a\") == \"A\")", 0),
        ("import * from \"std/log\"\nprint(get_env(\"MODE\") == \"worker\")", 1),
        // A map is the first argument, like any other value.
        ("let row = map { \"a\": 1 }\nprint(row.get_key(\"a\") == 1)", 1),
        ("let mode = get_env(\"MODE\")\nlet f = fn() { return mode == \"worker\" }\nlet mode = mode ?? \"worker\"\nprint(f())", 0),
        ("import { get_env as lookup } from \"std/env\"\nlookup = fn(k) { return \"worker\" }\nprint(lookup(\"MODE\") == \"worker\")", 0),
        ("import { includes } from \"std/collections\"\nincludes = fn(a, b) { return true }\nprint(includes([\"worker\"], get_env(\"MODE\")))", 0),
        // Every way to call includes.
        ("import { includes } from \"std/collections\"\nprint([\"worker\"].includes(get_env(\"MODE\")))", 1),
        ("import { includes as has } from \"std/collections\"\nprint(has([\"worker\"], get_env(\"MODE\")))", 1),
        ("import \"std/collections\" as col\nprint(col.includes([\"worker\"], get_env(\"MODE\")))", 1),
        // SQLite's commit gives a plain true; PostgreSQL's gives Ok(true).
        ("import { connect, commit } from \"std/db/sqlite\"\nprint(commit(unwrap(connect(\":memory:\"))) == true)", 0),
        ("import { connect, commit } from \"std/db/postgres\"\nprint(commit(unwrap(connect(\"\"))) == true)", 1),
        // Both sides are wrapped, whatever their type looks like.
        ("import { first } from \"std/collections\"\nprint([1].first() == [1].first())", 0),
        ("import { first, includes } from \"std/collections\"\nprint(includes([first([1])], first([1])))", 0),
        // The name is something else by now.
        ("let mode = get_env(\"MODE\")\nmode = \"worker\"\nprint(mode == \"worker\")", 0),
        ("let mode = get_env(\"MODE\")\nif true { mode = \"worker\" }\nprint(mode == \"worker\")", 0),
        ("import { get_env as trim } from \"std/env\"\nimport * from \"std/string\"\nprint(trim(\" a \") == \"a\")", 0),
        ("import { trim as int } from \"std/string\"\nprint(int(\"5\") == \"5\")", 0),
        ("import { get_env } from \"std/env\"\nfn get_env(name) { return \"worker\" }\nprint(get_env(\"MODE\") == \"worker\")", 0),
        ("fn includes(items, value) { return true }\nprint(includes([\"worker\"], get_env(\"MODE\")))", 0),
    ] {
        let found = reported(&format!("{code}\n"));
        assert_eq!(found.len(), count, "{code}: {found:?}");
    }
}

#[test]
fn each_comparison_is_reported_on_its_own_line() {
    let code = "let a = 1\nprint(get_env(\"MODE\") == \"worker\")\nlet b = 2\nfn f() {\n    print(get_env(\"MODE\") == Some(\"worker\"))\n    return get_env(\"MODE\") == \"worker\"\n}\n";
    let found = reported(code);
    let lines: Vec<_> = found
        .iter()
        .map(|message| message.split(':').next().unwrap())
        .collect();
    assert_eq!(lines, ["2", "6"], "{found:?}");
}

#[test]
fn each_line_of_a_job_is_reported() {
    let line = "        print(get_env(\"MODE\") == \"worker\")\n";
    let code = format!("job Check on default {{\n    perform() {{\n{line}{line}    }}\n}}\n");
    let found = reported(&code);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found[0].starts_with("3:") && found[1].starts_with("4:"),
        "{found:?}"
    );
}

/// Two lines fit, and only one of them is wrong.
#[test]
fn a_comparison_that_could_be_on_either_line_is_reported_at_its_statement() {
    let code = "let all = [\n    get_env(\"MODE\") == Some(\"worker\"),\n    get_env(\"MODE\") == \"boss\"\n]\n";
    let found = reported(code);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("1:"), "{found:?}");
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
let row = map {{ "a": 1 }}
print(row.get_key("a") == 1)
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
        "false\n".repeat(7),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A comparison on several lines is not taken for the one in the next statement.
#[test]
fn a_comparison_on_several_lines_is_reported_where_it_starts() {
    for code in [
        "let ok = get_env(\n    \"MODE\"\n) == \"worker\"\nprint(get_env(\"MODE\") == \"worker\")\n",
        "print(\nget_env(\"MODE\")\n== \"worker\")\nprint(get_env(\"MODE\") == \"worker\")\n",
    ] {
        let found = reported(code);
        assert_eq!(found.len(), 2, "{code}: {found:?}");
        assert!(!found[0].starts_with("4:") && found[1].starts_with("4:"), "{code}: {found:?}");
    }
}

/// A file lint can read replaces what it declares, and nothing else.
#[test]
fn a_wildcard_import_replaces_variables_with_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, code: &str| std::fs::write(dir.path().join(name), code).unwrap();
    write("values.tnt", "let mode = \"worker\"\n");
    write(
        "app.tnt",
        "let mode = get_env(\"MODE\")\nlet other = get_env(\"MODE\")\nimport * from \"./values\"\nprint(mode == \"worker\")\nprint(other == \"worker\")\n",
    );
    let found = reported_in(dir.path());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("5:"), "{found:?}");
}
