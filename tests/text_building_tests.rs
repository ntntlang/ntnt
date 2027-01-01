//! `Some`, `None` and `Err` in text built by `build_query`, `join` and
//! `concat` (#695).
#[path = "support/system_fixture.rs"]
mod system_fixture;
use system_fixture::Fixture;

fn run(line: &str, mode: &str) -> (bool, String) {
    let source = format!(
        "import {{ build_query }} from \"std/url\"\nimport {{ join, concat }} from \"std/string\"\nprint({line})\n"
    );
    let mut fixture = Fixture::start(
        &source,
        &["run"],
        &[("NTNT_TYPE_MODE", mode), ("NTNT_LINT_MODE", "warn")],
    );
    let ok = fixture.wait().success();
    (ok, format!("{}{}", fixture.stdout(), fixture.stderr()))
}

#[test]
fn wrapped_values_are_unwrapped_and_none_adds_no_word() {
    for (line, expected) in [
        (r#"build_query(map { "q": Some("a b") })"#, "q=a%20b"),
        (r#"build_query(map { "q": Ok(Some(5)) })"#, "q=5"),
        (r#"build_query(map { "q": true })"#, "q=true"),
        (r#"build_query(map { "q": "" })"#, "q="),
        (r#"build_query(map { "q": None, "r": "1" })"#, "r=1"),
        (r#""[" + build_query(map { "q": Some(None) }) + "]""#, "[]"),
        (
            r#"join(["a", Some("b"), Ok(3), 4, true], ",")"#,
            "a,b,3,4,true",
        ),
        (r#"join(["a", None, "b"], ",")"#, "a,,b"),
        (r#"concat(["a", Some("b"), None, 3], "")"#, "ab3"),
    ] {
        for mode in ["forgiving", "warn", "strict"] {
            assert_eq!(
                run(line, mode),
                (true, format!("{expected}\n")),
                "{mode}: {line}"
            );
        }
    }
}

#[test]
fn an_err_stops_and_is_not_shown() {
    for (line, expected) in [
        (
            r#"build_query(map { "q": Err("private detail") })"#,
            "build_query() can't use an Err for 'q'",
        ),
        (
            r#"build_query(map { "q": Some([1, Err("private detail")]) })"#,
            "build_query() can't use an Err for 'q'",
        ),
        (
            r#"join(["a", Err("private detail")], ",")"#,
            "join() can't use an Err",
        ),
        (
            r#"concat(["a", Ok(Err("private detail"))], "")"#,
            "concat() can't use an Err",
        ),
        (
            r#"fn() { join([Err("private detail")?], ",") }()"#,
            "join() can't use an Err",
        ),
    ] {
        for mode in ["forgiving", "warn", "strict"] {
            let (ok, output) = run(line, mode);
            assert!(!ok, "{mode}: {line}: {output}");
            assert!(output.contains(expected), "{mode}: {line}: {output}");
            assert!(
                !output.contains("private detail"),
                "{mode}: {line}: {output}"
            );
        }
    }
}
