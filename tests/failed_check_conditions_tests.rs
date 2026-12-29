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
fn every_condition_reads_a_result_the_same_way() {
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
for read in [yes, guarded, looped, either, both, not, kept, page] {
    let answers = [Ok(true), Ok(false), Ok(Ok(false)), Err("broken"), Ok(Err("broken")), Ok(0), Ok(""), Ok(None), Some(true), Some(0), Some(false), Ok(Some(false)), Some(Ok(false)), None]
    let mut line = []
    for answer in answers { line = push(line, read(answer)) }
    print(join(line, " "))
}
"##
        .replace("fn yes", "import { join } from \"std/string\"\nfn yes")
        .as_str(),
    );
    assert!(ok, "{err}");
    // Ok or Some around false says no. Around any other value they mean that
    // the call succeeded, or that there is a value.
    let expected = "yes no no no no yes yes yes yes yes no no no no\n";
    assert_eq!(out, expected.repeat(8), "{err}");
}

#[test]
fn a_contract_and_assert_refuse_some_false() {
    for mode in ["warn", "strict"] {
        for check in ["assert(answer)", "needs(answer)"] {
            let app = format!(
                "fn needs(ok)\n    requires ok\n{{\n    return 1\n}}\nlet answer = Some(false)\n{check}\nprint(\"went on\")\n"
            );
            let (out, err, ok) = run(mode, &app);
            assert!(
                !ok && err.contains("Contract violation"),
                "{check}: {out}{err}"
            );
        }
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
