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

#[test]
fn absent_values_and_containers_are_not_each_others_payloads() {
    assert_eq!(
        sites(
            r#"import { includes } from "std/collections"
let absent = None
print(absent == "worker")
print(includes([None, Some("worker")], "worker"))
print(parse_json("[]") == [])
let row = map { "id": 1 }
print(row != Ok(row))
print(includes([Some([])], []))
print(includes([row], Some(row)))
print(includes([[]], Ok([])))
print(includes([[], Some([])], Some([])))
print(row != None)
print(None == "worker")
print(get_env("MODE") == None)
let None = "worker"
print(None == "worker")
print(get_env("MODE") == None)
print(None != get_env("MODE"))"#
        ),
        [3, 4, 5, 7, 8, 9, 10, 17, 18]
    );
}

#[test]
fn absence_retains_its_option_kind_through_ok_and_reassignment() {
    let code = r#"let a = unwrap(Ok(None))
print(a == "worker")
let mut mode = None
mode = Some("worker")
print(mode == "worker")
mode = None
print(mode != "worker")
print(mode == None)
print(unwrap(Ok(Some("worker"))) == "worker")
let mut items = ["worker"]
items = [Some("worker")]
import { includes } from "std/collections"
print(includes(items, Some("worker")))"#;
    assert_eq!(sites(code), [2, 5, 7, 9]);
}

#[test]
fn optional_accessors_with_and_without_a_fallback() {
    assert_eq!(
        sites(
            r#"import { get_index } from "std/collections"
import { basename, extension, stem, dirname } from "std/path"
import { has } from "std/kv"
print(get_index([42], 0) == 42)
print(get_index([42], 0, 0) == 42)
print(extension("a.tnt") == "tnt")
print(basename("a.tnt") == "a.tnt")
print(stem("a.tnt") == "a")
print(dirname("src/a.tnt") == "src")
fn check(store) { return has(store, "mode") == true }"#
        ),
        [4, 6, 7, 8, 9, 10]
    );
}

#[test]
fn only_a_while_condition_loads_exports_into_the_surrounding_scope() {
    let condition = r#"let mode = []
while libs("support") == None { break }
print(Option::Some("worker") == mode)"#;
    let body = r#"let mode = []
while false { libs("support") }
print(Option::Some("worker") == mode)"#;
    assert!(sites(condition).is_empty());
    assert_eq!(sites(body), [3]);
}

#[test]
fn changing_a_counter_does_not_make_it_a_result() {
    let source = r#"let mut n = 0
while n < 2 {
    print(int("1") == n)
    n = n + 1
}"#;
    let issues = lint(source, false);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].0, 3);
    assert!(issues[0].1.contains("Result"));
}

#[test]
fn late_or_special_bindings_are_not_declaration_site_values() {
    for code in [
        r#"import { get_env as old } from "std/env"
print(old("MODE") == "MODE")
let mode = Some("worker")
fn check() { return mode == "worker" }
libs("support")
print(mode == "worker")"#,
        r#"let mode = Some("worker")
struct Counter { value: Int }
impl Counter { invariant mode == "worker" }
fn make(mode) { return Counter { value: 1 } }"#,
        r#"let attempt = Some(1)
let error = Some("fail")
job Probe on test { perform() { print(1) }
    on_failure(msg, count) { print(attempt == 1)
print(error == "fail") }
}"#,
        r#"import { get_secret, require_secret } from "std/secrets"
let token = get_secret("REVIEW_TEST_DUMMY")
print(token == "opaque")
print(Some(require_secret("REVIEW_TEST_DUMMY")) == "opaque")"#,
        r#"let mut check = fn() { return false }
fn install() {
    let result = Some(1)
    check = fn() { return result == 1 }
    return 1
}
install()
print(check())"#,
    ] {
        assert!(sites(code).is_empty(), "{code}");
    }
}

/// Lines where lint says that arithmetic or ordering stops the program.
fn stops(source: &str) -> Vec<usize> {
    lint(source, false)
        .into_iter()
        .filter(|i| i.1.contains("stops with an error here"))
        .map(|i| i.0)
        .collect()
}

/// A `None` check doesn't take the value out (#763).
#[test]
fn reported_arithmetic_really_stops() {
    let mut code = String::from("import { get_env } from \"std/env\"\nlet env = get_env(\"SIZE\")\nlet some = Some(1)\nlet ok = Ok(1)\nlet parsed = int(\"1\")\n");
    let first = code.lines().count() + 1;
    for (name, checks) in [
        ("env", ["env != None", "is_some(env)"]),
        ("some", ["None != some", "!is_none(some)"]),
        ("ok", ["is_ok(ok)", "!is_err(ok)"]),
        ("parsed", ["is_ok(parsed)", "!is_err(parsed)"]),
    ] {
        for operation in [
            "x + 1",
            "1 + x",
            "x + [1]",
            "x + x",
            "x - 1",
            "x * 2",
            "2 / x",
            "x % 2",
            "x < 2",
            "2 <= x",
            "x > \"a\"",
            "x >= 2",
        ] {
            let operation = operation.replace('x', name);
            code += &format!("print(is_err(try {{ {operation} }}))\n");
            for check in checks {
                code += &format!("if {check} {{ print(is_err(try {{ {operation} }})) }}\n");
            }
        }
    }
    let last = code.lines().count();
    let mut app = Fixture::start(
        &code,
        &["run"],
        &[("SIZE", "1"), ("NTNT_LINT_MODE", "warn")],
    );
    assert!(app.wait().success(), "{}", app.stderr());
    let ran = app.stdout();
    assert_eq!(ran.lines().count(), last - first + 1, "{ran}");
    assert!(ran.lines().all(|line| line == "true"), "{ran}");
    assert_eq!(stops(&code), (first..=last).collect::<Vec<_>>());
    assert_eq!(
        stops("fn f() {\nlet size = get_env(\"SIZE\")\nif size == None { return 0 }\nreturn size * 2\n}"),
        [4]
    );
    // The arithmetic runs before its result becomes text.
    assert_eq!(
        stops("let n = Some(1)\nprint(\"total: #{n * 2}\")\nprint(\"n: #{n}\")"),
        [2]
    );
}

#[test]
fn arithmetic_that_may_work_is_not_reported() {
    for source in [
        "if x != None { print(unwrap(x) + 1) }",
        "print((x ?? 0) + 1)",
        "print(\"x: \" + x)",
        "print(\"#{x} #{\"x: \" + x} #{(x ?? 0) + 1}\")",
        "fn f(label) { print(label + x) }\nf(\"x: \")",
        "print(match x { Some(x) => x + 1, None => 0 })",
        "fn f() { let n = x otherwise { return 0 }\nreturn n + 1 }\nprint(f())",
        "fn f() { let n = x?\nreturn n + 1 }\nprint(f())",
        "let mut best = None\nfor v in [3, 9] { if best == None || v > best { best = v } }",
        "let mut y = None\nfn set() { y = 5 }\nset()\nprint(y + 1)",
        "let mut y = Some(1)\ny = 5\nprint(y + 1)",
        "fn f(n: Int? = None) { if n != None { return n + 1 } return 0 }\nfn untyped(n) { return f(n) }\nprint(untyped(5))",
    ] {
        let source = format!("let x = Some(1)\n{source}\n");
        let mut app = Fixture::start(&source, &["run"], &[("NTNT_LINT_MODE", "warn"), ("NTNT_TYPE_MODE", "warn")]);
        assert!(app.wait().success(), "{source}: {}", app.stderr());
        let found = lint(&source, false);
        assert!(
            !found.iter().any(|i| i.1.contains("stops with") || i.1.contains("incompatible")),
            "{source}: {found:?}"
        );
    }
}
