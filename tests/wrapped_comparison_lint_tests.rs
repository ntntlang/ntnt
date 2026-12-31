//! A wrapped value isn't the value inside. Lint the mistake; don't change equality.
#[path = "support/system_fixture.rs"]
mod fixture;
use fixture::Fixture;

fn lint(source: &str, strict: bool) -> Vec<(usize, String)> {
    let args: &[&str] = if strict {
        &["lint", "--strict"]
    } else {
        &["lint"]
    };
    let mut app = Fixture::start(source, args, &[("NTNT_LINT_MODE", "default")]);
    assert!(app.wait().success(), "{}: {}", source, app.stdout());
    let report: serde_json::Value = serde_json::from_str(&app.stdout()).unwrap();
    assert_eq!(report["summary"]["total_files"], 1);
    let mut warnings = Vec::new();
    for file in report["files"].as_array().unwrap() {
        for issue in file["issues"].as_array().unwrap() {
            if issue["severity"] == "warning" && issue["rule"] == "type_check" {
                assert!(
                    issue["hint"].as_str().is_some_and(|hint| !hint.is_empty()),
                    "{issue}"
                );
                warnings.push((
                    issue["line"].as_u64().unwrap_or_default() as usize,
                    issue["message"].as_str().unwrap().to_owned(),
                ));
            }
        }
    }
    warnings
}

#[test]
fn the_reported_comparisons_really_do_not_match() {
    let code = r#"import { get_env as env } from "std/env"
import { first, includes } from "std/collections"
import { read_file } from "std/fs"
let mode = env("MODE")
print(mode == "worker")
print("worker" != env("MODE"))
print(match mode { "worker" => true, "web" => true, _ => false })
print(includes(["worker"], mode))
print(first([1]) == 1)
print(read_file("missing-file") == "text")
print(int("5") == 5)
if mode != None { print(mode == "worker") }
print((mode ?? "") == "worker")
print(mode == Some("worker"))
print(first([1], 0) == 1)"#;
    for strict in [false, true] {
        let issues = lint(code, strict);
        assert_eq!(
            issues.iter().map(|i| i.0).collect::<Vec<_>>(),
            [5, 6, 7, 7, 8, 9, 10, 11, 12],
            "{issues:?}"
        );
        assert!(issues[0].1.contains("`mode`"));
        assert!(issues[1].1.contains("`env()`"));
        assert!(issues[4].1.contains("`mode`"));
        for ((_, message), text) in issues.iter().zip([
            "always false",
            "always true",
            "arm never matches",
            "arm never matches",
            "includes",
            "Option",
            "Result",
            "Result",
            "Option",
        ]) {
            assert!(message.contains(text), "{message}");
        }
    }
    let mut app = Fixture::start(code, &["run"], &[("MODE", "worker")]);
    assert!(app.wait().success(), "{}", app.stderr());
    assert_eq!(
        app.stdout().lines().collect::<Vec<_>>(),
        [
            "false", "true", "false", "false", "false", "false", "false", "false", "true", "true",
            "true"
        ]
    );
}

#[test]
fn kv_get_needs_two_steps_and_presence_does_not_unwrap() {
    let issues = lint(
        r#"import { get as lookup } from "std/kv"
fn check(store) {
    let raw = lookup(store, "mode")
    print(raw == "worker")
    let mode = unwrap(raw)
    if is_some(mode) { print(mode == "worker") }
    print(mode == None)
    print(mode == Some("worker"))
    print((mode ?? "") == "worker")
}"#,
        false,
    );
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert!(issues[0].0 == 4 && issues[0].1.contains("Result"));
    assert!(issues[1].0 == 6 && issues[1].1.contains("Option"));
}

#[test]
fn standard_signatures_follow_the_export_not_the_local_spelling() {
    let code = r#"import { find_pattern as lookup } from "std/string"
import "std/crypto" as crypto
import { includes } from "std/collections"
let token = lookup("abc", "b")
print(token == "b")
print(includes(["b"], token))
print(match crypto.verify_password("a", "x") { false => 1, _ => 2 })
print(lookup("abc", "b") == Some("b"))
print(lookup("abc", "b") == None)"#;
    assert_eq!(sites(code), [5, 6, 7]);
}

#[test]
fn known_imports_receivers_defaults_and_shadowing() {
    let code = r#"import * from "std/fs"
import "std/env" as env
import { first, includes as has } from "std/collections"
print(read_file("p") != "x")
print(env.get_env("MODE") == "worker")
print([1].first() == 1)
print([1].has(Some(1)))
print(has([Some(1)], 1))
print(has([Some(1), 1], 1))
print(first([], 1) == 1)
fn call(get_env) { return get_env("KEY") == "x" }
fn plain(x: String?) -> Bool { return x == "x" }
print(plain(None))
fn get_env(key) { return "worker" }
print(get_env("MODE") == "worker")"#;
    assert_eq!(sites(code), [4, 5, 6, 7, 8]);
    assert!(
        sites("import * from \"lib/unknown\"\nprint(get_env(\"MODE\") == \"worker\")").is_empty()
    );
    assert!(sites("import { get_env as trim } from \"std/env\"\nimport * from \"std/string\"\nprint(trim(\" x \") == \"x\")").is_empty());
}

fn sites(source: &str) -> Vec<usize> {
    lint(source, false)
        .into_iter()
        .filter(|i| i.1.contains("never equals a plain"))
        .map(|i| i.0)
        .collect()
}

#[test]
fn only_report_bindings_known_at_the_time_of_the_comparison() {
    let code = r#"let mut mode = get_env("MODE")
let copy = mode
let later = fn() { return mode == "worker" }
print(mode == "worker")
mode = "worker"
print(mode == "worker")
print(copy == "worker")
let mut next = get_env("NEXT")
while next != "worker" { next = "worker" }
export fn nested() {
    let user = get_env("USER")
    return user == "worker"
}"#;
    assert_eq!(sites(code), [4, 7, 12]);
    for source in [
        "let mut x = int(\"1\")\nfn f() { return x == 1 }\nx = 1\nprint(f())",
        "let lookup = get_env\nfn f() { return lookup(\"X\") == \"x\" }\nlet lookup = fn(k) { return \"x\" }",
        "fn reset() { x = 1 }\nlet mut x = Some(1)\nreset()\nprint(x == 1)",
        "let mut x = 1\nimport { includes } from \"std/collections\"\nprint(includes([Some({ x = Some(1)\n1 })], x))",
        "let mut x = get_env(\"X\")\nif true { x = \"x\" }\nprint(x == \"x\")",
        "fn run(get_env, x = get_env(\"X\") == \"x\") { return x }",
        "fn run(stop) { let n = 1\ndefer print(n == 1)\nif stop { return }\nlet n = Some(1) }",
    ] {
        assert!(lint(source, false).is_empty(), "{source}");
    }
}
