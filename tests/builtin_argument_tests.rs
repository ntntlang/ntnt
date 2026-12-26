//! Arguments of the right type but an impossible value return an error. They
//! used to end the process.
use ntnt::{interpreter::Interpreter, lexer::Lexer, parser::Parser};

fn eval_import(import: &str, call: &str) -> Result<String, String> {
    let source = format!("import {{ {import}\"\nstr({call})");
    let program = Parser::new(Lexer::new(&source).collect()).parse().unwrap();
    let value = Interpreter::new().eval(&program);
    value.map(|v| v.to_string()).map_err(|e| e.to_string())
}

const MAX: &str = "9223372036854775807";

#[test]
fn impossible_values_are_errors() {
    for (import, call, error) in [
        (
            "repeat } from \"std/string",
            format!("repeat(\"ab\", {MAX})"),
            "100MB limit",
        ),
        (
            "repeat } from \"std/string",
            "repeat(\"ab\", 52428801)".into(),
            "100MB limit",
        ),
        (
            "pad_left } from \"std/string",
            format!("pad_left(\"a\", {MAX}, \"0\")"),
            "100MB limit",
        ),
        (
            "pad_right } from \"std/string",
            format!("pad_right(\"a\", {MAX}, \"é\")"),
            "100MB limit",
        ),
        (
            "center } from \"std/string",
            format!("center(\"a\", {MAX}, \"0\")"),
            "100MB limit",
        ),
        (
            "format } from \"std/time",
            "format(0, \"%Y %Q\")".into(),
            "Invalid date format: %Y %Q",
        ),
        (
            "format_timestamp } from \"std/time",
            "format_timestamp(0, \"%\")".into(),
            "Invalid date format: %",
        ),
        (
            "format_in } from \"std/time",
            "format_in(0, \"UTC\", \"%Q\")".into(),
            "Invalid date format: %Q",
        ),
        (
            "random_range } from \"std/math",
            "random_range(-1.7e308, 1.7e308)".into(),
            "bounds must be finite",
        ),
        (
            "random_range } from \"std/math",
            "random_range(0.0, 1.0e308 * 10.0)".into(),
            "bounds must be finite",
        ),
        (
            "with_extension } from \"std/path",
            "with_extension(\"a.txt\", \"../b\")".into(),
            "path separator",
        ),
    ] {
        let failure = eval_import(import, &call).expect_err(&call);
        assert!(failure.contains(error), "{call}: {failure}");
    }
}

#[test]
fn unusual_values_that_mean_something_work() {
    for (import, call, expected) in [
        (
            "pad_left } from \"std/string",
            "pad_left(\"42\", -1, \"0\")",
            "42",
        ),
        (
            "pad_right } from \"std/string",
            "pad_right(\"42\", 0, \"0\")",
            "42",
        ),
        (
            "center } from \"std/string",
            "center(\"42\", -9, \"0\")",
            "42",
        ),
        (
            "center } from \"std/string",
            "center(\"a\", 4, \"é\")",
            "éaéé",
        ),
        (
            "center } from \"std/string",
            "center(\"hi\", 6, \"-\")",
            "--hi--",
        ),
        (
            "pad_left } from \"std/string",
            "pad_left(\"5\", 3, \"\")",
            "  5",
        ),
        ("random_range } from \"std/math", "random_range(5, 5)", "5"),
        (
            "format } from \"std/time",
            "format(0, \"100%% %Y\")",
            "100% 1970",
        ),
        (
            "with_extension } from \"std/path",
            "with_extension(\"a.txt\", \"md\")",
            "a.md",
        ),
    ] {
        assert_eq!(eval_import(import, call).as_deref(), Ok(expected), "{call}");
    }
}
