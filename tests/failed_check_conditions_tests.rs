//! A check that failed, or answered no, never reads as yes. Correct answers
//! read as they always did.
use std::process::Command;

fn run(mode: &str, body: &str) -> (String, String, bool) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.tnt");
    std::fs::write(&file, body).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .arg("run")
        .arg(&file)
        .env("NTNT_TYPE_MODE", mode)
        .output()
        .unwrap();
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
        output.status.success(),
    )
}

const PASSWORDS: &str = r#"
import { hash_password, verify_password } from "std/crypto"
let hash = unwrap(hash_password("right", 10))
fn refuses(password, stored) {
    if !verify_password(password, stored) { return "refused" }
    return "accepted"
}
fn accepts(password, stored) {
    if verify_password(password, stored) { return "accepted" }
    return "refused"
}
for check in [refuses, accepts] {
    print(check("right", hash) + " " + check("wrong", hash) + " " + check("right", "damaged"))
}
"#;

#[test]
fn a_wrong_password_is_refused_without_unwrapping_the_check() {
    for mode in ["warn", "forgiving"] {
        let (out, err, ok) = run(mode, PASSWORDS);
        assert!(ok, "{mode}: {err}");
        assert_eq!(
            out, "accepted refused refused\naccepted refused refused\n",
            "{mode}"
        );
        // The error that counted as no is named, with its place.
        for line in [5, 9] {
            assert!(
                err.contains("counted as no") && err.contains(&format!("app.tnt, line {line})")),
                "{mode}: {err}"
            );
        }
    }
    let (_, err, ok) = run("strict", PASSWORDS);
    assert!(!ok && err.contains("Non-boolean operand for !"), "{err}");
}

#[test]
fn conditions_agree_on_wrapped_answers() {
    let (out, err, ok) = run(
        "warn",
        r##"
fn yes(value) { return if value { "yes" } else { "no" } }
fn guarded(value) { return match 1 { n if value => "yes", _ => "no" } }
fn looped(value) {
    while value { return "yes" }
    return "no"
}
fn either(value) { return if value || false { "yes" } else { "no" } }
fn both(value) { return if true && value { "yes" } else { "no" } }
fn not(value) { return if !value { "no" } else { "yes" } }
fn kept(value) { return if len(filter([1], fn(n) { value })) == 1 { "yes" } else { "no" } }
fn page(value) { return """{{#if value}}yes{{#else}}no{{/if}}""" }
let negative = [Ok(false), Ok(Ok(false)), Err("broken"), Ok(Err("broken")), None,
                Some(false), Some(Some(false)), Ok(Some(false)), Some(Ok(false)), Some(Err("no"))]
let positive = [Ok(true), Ok(0), Ok(""), Ok(None), Some(true), Some(0), Some(""),
                Some(None), Some(Ok(true))]
for read in [yes, guarded, looped, either, both, not, kept, page] {
    for answer in negative { assert(read(answer) == "no") }
    for answer in positive { assert(read(answer) == "yes") }
}
print("checked")
"##,
    );
    assert!(ok, "{err}");
    assert_eq!(out, "checked\n");
}

#[test]
fn optional_condition_hint_does_not_recommend_presence_alone() {
    let source = "if Some(false) { print(1) } else { print(0) }";
    for mode in ["warn", "strict"] {
        let (out, err, ok) = run(mode, source);
        assert_eq!(ok, mode == "warn", "{err}");
        assert_eq!(out, if ok { "0\n" } else { "" });
        assert!(
            err.contains("(value ?? false)") && err.contains("(value != None)"),
            "{err}"
        );
    }
    // A bare `value ?? false && allowed` would skip `allowed` for Some(true).
    let (out, err, ok) = run(
        "strict",
        "let value = Some(true)\nprint((value ?? false) && false)\nprint(!(value != None))",
    );
    assert!(ok, "{err}");
    assert_eq!(out, "false\nfalse\n");
}

#[test]
fn a_custom_some_is_not_an_optional_boolean() {
    let (out, err, ok) = run(
        "warn",
        r#"
enum Verdict { Some(Bool), Other }
let answer = Verdict::Some(false)
assert(!is_some(answer))
assert(answer)
print("custom")
"#,
    );
    assert!(ok, "{err}");
    assert_eq!(out, "custom\n");
}

#[test]
fn a_negative_answer_is_present_but_fails_a_check() {
    let source = r#"
fn needs(x) requires x { return true }
fn gives(x) ensures result { return x }
for flag in [false, true] {
    let answer = Some(flag)
    assert(is_some(answer))
    assert(answer != None)
    assert((answer ?? true) == flag)
    assert(is_ok(try { assert(answer) }) == flag)
    assert(is_ok(try { needs(answer) }) == flag)
    assert(is_ok(try { gives(answer) }) == flag)
}
print("checked")
"#;
    for mode in ["strict", "warn", "forgiving"] {
        let (out, err, ok) = run(mode, source);
        assert!(ok, "{mode}: {err}");
        assert_eq!(out, "checked\n", "{mode}: {err}");
    }
}

#[test]
fn the_log_names_the_file_that_holds_the_condition() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("checks.tnt"),
        "fn fails() {\n    let detail = \"first\\nsecond\"\n    return Err(detail)\n}\nfn allowed() {\n    let unused = 1\n    if fails() { return true }\n    return false\n}\n",
    )
    .unwrap();
    let main = dir.path().join("app.tnt");
    std::fs::write(
        &main,
        "import { allowed } from \"./checks\"\nprint(str(allowed()))\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .arg("run")
        .arg(&main)
        .env("NTNT_TYPE_MODE", "forgiving")
        .output()
        .unwrap();
    let err = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "false\n",
        "{err}"
    );
    let logged: Vec<_> = err
        .lines()
        .filter(|l| l.contains("counted as no"))
        .collect();
    assert_eq!(logged.len(), 1, "{err}");
    assert!(logged[0].contains(r"first\nsecond"), "{err}");
    assert!(logged[0].contains("checks.tnt, line 7)"), "{err}");
}
