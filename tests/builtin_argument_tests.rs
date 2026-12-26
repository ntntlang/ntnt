//! Arguments of the right type but an impossible value return an error. They
//! used to end the process.
use ntnt::{interpreter::Interpreter, lexer::Lexer, parser::Parser};

fn eval_call(module: &str, call: &str) -> Result<String, String> {
    let function = call.split('(').next().unwrap();
    let source = format!("import {{ {function} }} from \"{module}\"\nstr({call})");
    let program = Parser::new(Lexer::new(&source).collect()).parse().unwrap();
    let value = Interpreter::new().eval(&program);
    value.map(|v| v.to_string()).map_err(|e| e.to_string())
}

const MAX: &str = "9223372036854775807";

#[test]
fn impossible_values_are_errors() {
    for (module, call, error) in [
        (
            "std/string",
            format!("repeat(\"ab\", {MAX})"),
            "100MB limit",
        ),
        (
            "std/string",
            "repeat(\"ab\", 52428801)".into(),
            "100MB limit",
        ),
        (
            "std/string",
            "pad_left(\"ab\", 104857601, \"0\")".into(),
            "100MB limit",
        ),
        (
            "std/string",
            format!("pad_left(\"a\", {MAX}, \"0\")"),
            "100MB limit",
        ),
        (
            "std/string",
            format!("pad_right(\"a\", {MAX}, \"é\")"),
            "100MB limit",
        ),
        (
            "std/string",
            format!("center(\"a\", {MAX}, \"0\")"),
            "100MB limit",
        ),
        (
            "std/time",
            "format(0, \"%Y %Q\")".into(),
            "Invalid date format: %Y %Q",
        ),
        (
            "std/time",
            "format_timestamp(0, \"%\")".into(),
            "Invalid date format: %",
        ),
        (
            "std/time",
            "format_in(0, \"UTC\", \"%Q\")".into(),
            "Invalid date format: %Q",
        ),
        (
            "std/math",
            "random_range(-1.7e308, 1.7e308)".into(),
            "bounds must be finite",
        ),
        (
            "std/math",
            "random_range(0.0, 1.0e308 * 10.0)".into(),
            "bounds must be finite",
        ),
        (
            "std/path",
            "with_extension(\"a.txt\", \"../b\")".into(),
            "path separator",
        ),
    ] {
        let failure = eval_call(module, &call).expect_err(&call);
        assert!(failure.contains(error), "{call}: {failure}");
    }
}

#[test]
fn unusual_values_that_mean_something_work() {
    for (module, call, expected) in [
        ("std/string", "pad_left(\"42\", -1, \"0\")", "42"),
        ("std/string", "pad_right(\"42\", 0, \"0\")", "42"),
        ("std/string", "center(\"42\", -9, \"0\")", "42"),
        ("std/string", "center(\"a\", 4, \"é\")", "éaéé"),
        ("std/string", "center(\"hi\", 6, \"-\")", "--hi--"),
        ("std/string", "pad_left(\"5\", 3, \"\")", "  5"),
        ("std/math", "random_range(5, 5)", "5"),
        ("std/time", "format(0, \"100%% %Y\")", "100% 1970"),
        ("std/path", "with_extension(\"a.txt\", \"md\")", "a.md"),
    ] {
        assert_eq!(eval_call(module, call).as_deref(), Ok(expected), "{call}");
    }
}
