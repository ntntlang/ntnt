//! Real parser output must reach the optimized execution branches, not merely
//! their recognizers. Value assertions alone also pass on the slow fallback.
use super::*;
use crate::{lexer::Lexer, parser::Parser};

fn run(interpreter: &mut Interpreter, source: &str) -> Result<Value> {
    let program = Parser::new(Lexer::new(source).collect()).parse()?;
    interpreter.eval(&program)
}

#[test]
fn array_append_dispatch_runs_on_parsed_for_and_while_loops() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
let mut rows = []
for i in 0..3 { rows = rows + [i] }
let mut i = 3
while i < 5 {
    rows = rows + [i]
    i = i + 1
}
rows
"#,
    )
    .unwrap();
    assert_eq!(interpreter.fast_path_hits.array_append, 5);
    assert!(
        matches!(result, Value::Array(ref values) if values.iter().enumerate().all(|(i, v)| matches!(v, Value::Int(n) if *n == i as i64)) && values.len() == 5)
    );
}

#[test]
fn push_appends_to_the_same_binding_without_copying_the_prefix() {
    for import in ["", r#"import { push } from "std/collections""#] {
        let mut interpreter = Interpreter::new();
        let result = run(
            &mut interpreter,
            &format!(
                r#"
{import}
let mut rows = [42]
let snapshot = rows
for i in 0..512 {{ rows = push(rows, i) }}
let result = [len(snapshot), snapshot[0], len(rows), rows[1], rows[-1]]
result
"#
            ),
        )
        .unwrap();
        assert_eq!(result.to_string(), "[1, 42, 513, 0, 511]");
        assert_eq!(interpreter.fast_path_hits.array_append, 512, "{import}");
    }
}

#[test]
fn push_preserves_shadowing_and_observable_evaluation_order() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
let mut rows = [1]
fn reset() { rows = [9]; return 2 }
for i in 0..1 { rows = push(rows, reset()) }
let saved = (rows = push(rows, 3))
fn push(a, b) { return [b, a[0]] }
for i in 0..1 { rows = push(rows, 4) }
let result = [saved, rows]
result
"#,
    )
    .unwrap();
    assert_eq!(result.to_string(), "[[1, 2, 3], [4, 1]]");
    assert_eq!(interpreter.fast_path_hits.array_append, 0);
}

#[test]
fn push_error_leaves_the_prior_array_untouched() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        "let mut a = [5]\nfor i in 0..1 { a = push(a, 1 / i) }",
    );
    assert!(matches!(result, Err(IntentError::DivisionByZero { .. })));
    assert_eq!(
        interpreter
            .environment
            .borrow()
            .get("a")
            .unwrap()
            .to_string(),
        "[5]"
    );
    assert_eq!(interpreter.fast_path_hits.array_append, 0);
}

#[test]
fn discarded_if_branches_append_and_preserve_control_flow() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
fn build() {
    let mut rows = []
    for i in 0..8 {
        if i == 0 { continue }
        if i == 4 { break }
        if i == 1 {
            rows = push(rows, i)
        } else {
            if i == 2 { rows = rows + [i] } else { rows = push(rows, i) }
        }
    }
    while true { if true { return rows } }
}
build()
"#,
    )
    .unwrap();
    assert_eq!(result.to_string(), "[1, 2, 3]");
    assert_eq!(interpreter.fast_path_hits.array_append, 3);
}

#[test]
fn a_returned_if_keeps_its_assignment_values() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
fn build(flag) {
    let mut rows = [1]
    if flag { rows = push(rows, 2) } else { rows = rows + [3] }
}
let result = [build(true), build(false)]
result
"#,
    )
    .unwrap();
    assert_eq!(result.to_string(), "[[1, 2], [1, 3]]");
    assert_eq!(interpreter.fast_path_hits.array_append, 0);
}

#[test]
fn append_does_not_reorder_implicit_invariant_calls() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
let mut rows = [1]
fn reset() { rows = [9]; return true }
struct Point { value: Int }
impl Point { invariant reset() }
for i in 0..1 { rows = push(rows, Point { value: 5 }) }
for i in 0..1 { if true { rows = rows + [Point { value: 6 }] } }
let result = [rows[0], rows[1].value, rows[2].value]
result
"#,
    )
    .unwrap();
    assert_eq!(result.to_string(), "[1, 5, 6]");
    assert_eq!(interpreter.fast_path_hits.array_append, 0);
}

#[test]
fn push_uses_ordinary_dispatch_for_other_bindings_and_packed_bytes() {
    let mut interp = Interpreter::new();
    interp.define_variable("bytes".into(), Value::byte_array(vec![1]));
    let result = run(
        &mut interp,
        "let mut a = bytes\nfor i in 0..1 { a = push(a, 2) }\na",
    )
    .unwrap();
    assert_eq!(result.as_packed_bytes(), Some(&[1, 2][..]));
    assert_eq!(
        interp
            .environment
            .borrow()
            .get("bytes")
            .unwrap()
            .as_packed_bytes(),
        Some(&[1][..])
    );
    let result = run(
        &mut interp,
        "let mut dst = []\nlet src = [7]\nfor i in 0..1 { dst = push(src, 8) }\ndst",
    )
    .unwrap();
    assert_eq!(result.to_string(), "[7, 8]");
    let err = run(
        &mut interp,
        "let mut n = 4\nfor i in 0..1 { n = push(n, 5) }",
    )
    .unwrap_err();
    assert!(err.to_string().contains("push() requires an array"));
    interp.define_variable(
        "push".into(),
        Value::NativeFunction {
            name: "push".into(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |_| Ok(Value::Int(7)),
        },
    );
    let result = run(&mut interp, "for i in 0..1 { dst = push(dst, 9) }\ndst").unwrap();
    assert!(matches!(result, Value::Int(7)));
    assert_eq!(interp.fast_path_hits.array_append, 0);
}

#[test]
fn discarded_branches_keep_binary_secret_checks_distinct_from_push() {
    for (prepare, statement) in [
        ("", "rows = rows + [hidden]"),
        ("rows = push(rows, hidden)", "rows = rows + [7]"),
        ("rows[0] = hidden", "rows = rows + [7]"),
        ("", "text = text + hidden"),
    ] {
        let mut interp = Interpreter::new();
        interp.define_variable(
            "hidden".into(),
            Value::some(Value::Secret(
                SecretValue::new("SYNTHETIC", "fixture").unwrap(),
            )),
        );
        run(
            &mut interp,
            &format!(
                r#"
let mut rows = []
let mut text = ""
for i in 0..1 {{ rows = rows + [i]; {prepare} }}
"#
            ),
        )
        .unwrap();
        let before = interp.environment.borrow().get("rows").unwrap();
        let error = run(
            &mut interp,
            &format!("for i in 0..1 {{ if true {{ {statement} }} }}"),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("Secret values cannot be used with binary operators"));
        assert_eq!(
            interp.environment.borrow().get("rows").unwrap().to_string(),
            before.to_string()
        );
    }
}

#[test]
fn string_concat_dispatch_runs_on_parsed_loops_and_chains() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
let mut text = ""
let piece = "y"
for i in 0..3 { text = text + "x" }
for i in 0..2 { text = text + piece + "z" }
let mut i = 0
while i < 2 {
    text = text + "!"
    i = i + 1
}
text
"#,
    )
    .unwrap();
    assert_eq!(interpreter.fast_path_hits.string_concat, 7);
    assert!(matches!(result, Value::String(ref s) if s == "xxxyzyz!!"));
}

#[test]
fn append_dispatch_rejects_side_effects_and_value_producing_assignments() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
let mut text = "a"
let mut rows = [1]
fn suffix() { text = "z"; return "b" }
fn item() { rows = [9]; return 2 }
for i in 0..1 {
    text = text + suffix()
    rows = rows + [item()]
}
let string_value = (text = text + "c")
let array_value = (rows = rows + [3])
let values = [string_value, array_value]
values
"#,
    )
    .unwrap();
    assert_eq!(interpreter.fast_path_hits.string_concat, 0);
    assert_eq!(interpreter.fast_path_hits.array_append, 0);
    let Value::Array(values) = result else {
        panic!("expected values")
    };
    assert!(matches!(&values[0], Value::String(s) if s == "abc"));
    assert!(
        matches!(&values[1], Value::Array(rows) if matches!(rows.to_vec().as_slice(), [Value::Int(1), Value::Int(2), Value::Int(3)]))
    );
}

#[test]
fn len_binding_dispatch_runs_on_parsed_collection_and_parent_bindings() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
let rows = [1, 2, 3]
let labels = map { "a": 1, "b": 2 }
let word = "éx"
fn parent_length() { return len(rows) }
[len(rows), len(labels), len(word), parent_length()]
"#,
    )
    .unwrap();
    assert_eq!(interpreter.fast_path_hits.len_binding, 4);
    assert!(
        matches!(result, Value::Array(ref values) if matches!(values.to_vec().as_slice(), [Value::Int(3), Value::Int(2), Value::Int(3), Value::Int(3)]))
    );
}

#[test]
fn len_binding_dispatch_preserves_fallback_and_shadowing() {
    let mut interpreter = Interpreter::new();
    let literal = run(&mut interpreter, "len([1, 2])").unwrap();
    assert!(matches!(literal, Value::Int(2)));
    let shadowed = run(
        &mut interpreter,
        r#"
fn len(value) { return 99 }
let rows = [1, 2, 3]
len(rows)
"#,
    )
    .unwrap();
    assert!(matches!(shadowed, Value::Int(99)));
    assert_eq!(interpreter.fast_path_hits.len_binding, 0);

    let mut interpreter = Interpreter::new();
    let error = run(&mut interpreter, "let n = 123\nlen(n)").unwrap_err();
    assert!(error.to_string().contains("len() requires a collection"));
    assert_eq!(interpreter.fast_path_hits.len_binding, 1);
}

#[test]
fn file_import_dispatch_reuses_exact_and_canonical_exports() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("module.tnt");
    std::fs::write(&path, "export fn answer() { return 42 }").unwrap();
    let canonical = path.canonicalize().unwrap();
    let import = format!(
        "import {{ answer }} from {}\nanswer",
        serde_json::to_string(canonical.to_str().unwrap()).unwrap()
    );
    let mut interpreter = Interpreter::new();
    interpreter.set_current_file(dir.path().join("app.tnt").to_str().unwrap());
    let Value::Function {
        closure: original, ..
    } = run(&mut interpreter, &import).unwrap()
    else {
        panic!("expected exported function")
    };
    assert_eq!(interpreter.fast_path_hits.import_exact, 0);
    assert_eq!(interpreter.fast_path_hits.import_canonical, 0);
    // A reload would fail to parse. Cache hits must retain the original closure.
    std::fs::write(&path, "fn broken(").unwrap();
    let Value::Function { closure: exact, .. } = run(&mut interpreter, &import).unwrap() else {
        panic!("expected cached function")
    };
    assert!(Rc::ptr_eq(&original, &exact));
    assert_eq!(interpreter.fast_path_hits.import_exact, 1);
    for source in ["./module", "./module.tnt"] {
        let source = format!("import {{ answer }} from \"{source}\"\nanswer");
        let Value::Function {
            closure: cached, ..
        } = run(&mut interpreter, &source).unwrap()
        else {
            panic!("expected cached function")
        };
        assert!(Rc::ptr_eq(&original, &cached));
    }
    assert_eq!(interpreter.fast_path_hits.import_canonical, 2);
    assert!(matches!(
        run(&mut interpreter, "answer()").unwrap(),
        Value::Int(42)
    ));
}

// is_production_mode() uses a process-global OnceLock. Execute these two modes
// in fresh processes even under ordinary `cargo test`, not only nextest.
fn template_cache_mode(mode: &str, test_name: &str) {
    const CHILD: &str = "NTNT_CACHE_PATH_TEST_CHILD";
    if std::env::var(CHILD).as_deref() != Ok(test_name) {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD, test_name)
            .env("NTNT_ENV", mode)
            .status()
            .unwrap();
        assert!(status.success(), "{mode} template cache child failed");
        return;
    }
    assert_eq!(is_production_mode(), mode == "production");
    let dir = tempfile::tempdir().unwrap();
    let views = dir.path().join("views");
    let partials = views.join("partials");
    std::fs::create_dir_all(&partials).unwrap();
    let page = views.join("page.html");
    let card = partials.join("card.html");
    std::fs::write(&page, "Hello {{name}} {{> card}}").unwrap();
    std::fs::write(&card, "Partial {{name}}").unwrap();
    let mut interpreter = Interpreter::new();
    interpreter.set_current_file(dir.path().join("app.tnt").to_str().unwrap());
    let first = run(
        &mut interpreter,
        r#"template("views/page.html", map { "name": "A" })"#,
    )
    .unwrap();
    assert!(matches!(first, Value::String(ref s) if s == "Hello A Partial A"));
    let cached: HashMap<_, _> = interpreter
        .external_template_cache
        .iter()
        .map(|(path, entry)| (path.clone(), Rc::clone(&entry.parts)))
        .collect();
    assert_eq!(cached.len(), 2);
    let second = run(
        &mut interpreter,
        r#"template("views/page.html", map { "name": "B" })"#,
    )
    .unwrap();
    assert!(matches!(second, Value::String(ref s) if s == "Hello B Partial B"));
    for (path, original) in &cached {
        assert!(
            Rc::ptr_eq(original, &interpreter.external_template_cache[path].parts),
            "unchanged AST was reparsed: {path}"
        );
    }
    // Advance file metadata explicitly: no sleeps or filesystem clock races.
    for (path, content) in [(&page, "New {{name}} {{> card}}"), (&card, "Card {{name}}")] {
        let newer = std::fs::metadata(path).unwrap().modified().unwrap()
            + std::time::Duration::from_secs(60);
        std::fs::write(path, content).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(newer))
            .unwrap();
    }
    let third = run(
        &mut interpreter,
        r#"template("views/page.html", map { "name": "C" })"#,
    )
    .unwrap();
    let expected = if mode == "production" {
        "Hello C Partial C"
    } else {
        "New C Card C"
    };
    assert!(matches!(third, Value::String(ref s) if s == expected));
    for (path, original) in &cached {
        assert_eq!(
            Rc::ptr_eq(original, &interpreter.external_template_cache[path].parts),
            mode == "production",
            "incorrect {mode} cache invalidation: {path}"
        );
    }
}

#[test]
fn template_cache_dispatch_reuses_asts_in_development() {
    template_cache_mode(
        "development",
        "interpreter::fast_path_tests::template_cache_dispatch_reuses_asts_in_development",
    );
}

#[test]
fn template_cache_dispatch_reuses_asts_in_production() {
    template_cache_mode(
        "production",
        "interpreter::fast_path_tests::template_cache_dispatch_reuses_asts_in_production",
    );
}

#[test]
fn reads_copy_only_the_value_they_find() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r#"
let items = [map { "name": "a", "tags": ["x", "y"] }, map { "name": "b", "tags": [] }]
let page = map { "title": "T", "rows": items }
let i = 1
let key = "name"
let part = "me"
let result = [items[0]["name"], items[i][key], items[i - 1]["tags"][-1], page.title, page.rows[0].name, items[7 % 2]["na#{part}"], page["missing"], page.missing, items[0]["missing"]]
result
"#,
    )
    .unwrap();
    assert_eq!(result.to_string(), "[a, b, y, T, a, b, none, none, none]");
    assert_eq!(interpreter.fast_path_hits.read_in_place, 9);
}

/// Whatever the short path can't answer has to end as it always did.
#[test]
fn other_reads_take_the_general_path() {
    for (source, expected) in [
        (r#"items[5] ?? "none""#, "none"),
        (r#"items[-3] ?? "none""#, "none"),
        (r#"word[1]"#, "o"),
        (r#"point.x"#, "3"),
        (r#"Ok(page).title ?? "none""#, "T"),
        (r#"items[next()]"#, "2"),
    ] {
        let mut interpreter = Interpreter::new();
        let result = run(
            &mut interpreter,
            &format!(
                r#"
struct Point {{ x: Int }}
let items = [1, 2]
let page = map {{ "title": "T" }}
let word = "word"
let point = Point {{ x: 3 }}
let mut calls = 0
fn next() {{
    calls = calls + 1
    return calls
}}
let result = {source}
assert(calls <= 1)
result
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{source}: {e}"));
        assert_eq!(result.to_string(), expected, "{source}");
        assert_eq!(interpreter.fast_path_hits.read_in_place, 0, "{source}");
    }
    // Only the last key may be missing.
    let source = "let m = map { \"a\": 1 }\nm[\"b\"][\"c\"] ?? \"none\"";
    let mut interpreter = Interpreter::new();
    let result = run(&mut interpreter, source).unwrap();
    assert_eq!(result.to_string(), "none");
    assert_eq!(interpreter.fast_path_hits.read_in_place, 1, "only m[\"b\"]");
    let mut interpreter = Interpreter::new();
    let error = run(&mut interpreter, "let m = map { \"a\": 1 }\nm[missing]").unwrap_err();
    assert!(error.to_string().contains("missing"), "{error}");
}

#[test]
fn a_partial_reads_its_callers_scope_and_cannot_change_it() {
    let dir = tempfile::tempdir().unwrap();
    let views = dir.path().join("views/partials");
    std::fs::create_dir_all(&views).unwrap();
    std::fs::write(
        dir.path().join("views/page.html"),
        "{{#for row in rows}}{{> cell}}{{/for}}{{title}}{{shared}}",
    )
    .unwrap();
    std::fs::write(
        views.join("cell.html"),
        "[{{title}}:{{row}}:{{shared}}{{title = \"changed\"}}{{shared = shared + \"!\"}}]",
    )
    .unwrap();
    let mut interpreter = Interpreter::new();
    interpreter.set_current_file(&dir.path().join("app.tnt").to_string_lossy());
    let result = run(
        &mut interpreter,
        r#"
let mut shared = "s"
let page = template("views/page.html", map { "title": "T", "rows": [1, 2] })
page + "|" + shared
"#,
    )
    .unwrap();
    assert_eq!(result.to_string(), "[T:1:schangeds!][T:2:schangeds!]Ts|s");
}

/// `x?` copies nothing when it gives a value, and appends nothing when it
/// leaves.
#[test]
fn appends_of_an_unwrapped_value_stay_in_place() {
    let mut interpreter = Interpreter::new();
    let result = run(
        &mut interpreter,
        r##"
fn build(items, words) {
    let mut out = []
    let mut text = ""
    for i in 0..len(items) {
        out = push(out, items[i]?)
        out = out + [items[i]?]
        text = text + words[i]?
    }
    return "#{len(out)} #{text}"
}
[build([Some(1), Some(2)], [Some("a"), Some("b")]), str(build([Some(1), None], [Some("a"), Some("b")]))]
"##,
    )
    .unwrap();
    assert_eq!(result.to_string(), "[4 ab, none]");
    assert_eq!(interpreter.fast_path_hits.array_append, 6);
    assert_eq!(interpreter.fast_path_hits.string_concat, 3);
}

/// The caller of `eval`, such as the REPL, gets what the code returned.
#[test]
fn eval_gives_an_early_return_to_its_caller() {
    for (source, expected) in [
        ("return None", "none"),
        ("return 5", "5"),
        ("str(Err(\"no\")?)", "error: no"),
    ] {
        let value = run(&mut Interpreter::new(), source).unwrap();
        assert_eq!(value.to_string(), expected, "{source}");
    }
}

thread_local! {
    /// Whole lists and maps copied out of a variable on this thread.
    pub(super) static COLLECTIONS_COPIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A write changes one item where it is, so it costs the same however large
/// the list or map is (#696).
#[test]
fn item_writes_copy_no_collection() {
    let before = COLLECTIONS_COPIED.get();
    let result = run(
        &mut Interpreter::new(),
        r##"
let mut totals = map {}
let mut list = [0, 0, 0]
let mut state = map { "players": [map { "x": 0 }, map { "x": 0 }] }
fn key(i) { return "k#{i % 7}" }
fn play(rounds) {
    for i in 0..rounds {
        let k = key(i)
        totals[k] = (totals[k] ?? 0) + i
        totals["row#{i}"] = (totals["row#{i}"] ?? 0) + 1
        list[i % 3] = list[i % 3] + i
        state["players"][i % 2]["x"] = i
    }
}
play(50)
"#{len(totals)} #{totals["k6"]} #{list[2]} #{state["players"][1]["x"]}"
"##,
    )
    .unwrap();
    assert_eq!(result.to_string(), "57 189 392 49");
    assert_eq!(COLLECTIONS_COPIED.get(), before);
}

#[test]
fn item_writes_keep_copies_apart_and_failures_harmless() {
    for (source, expected) in [
        (
            "let mut a = [[1], [2]]\nlet b = a\nlet inner = a[0]\na[0][0] = 9\n\"#{a} #{b} #{inner}\"",
            "[[9], [2]] [[1], [2]] [1]",
        ),
        (
            "let mut a = [1, 2]\nfn change(list) { let mut own = list\nown[0] = 9\nreturn own }\nlet c = change(a)\n\"#{a} #{c}\"",
            "[1, 2] [9, 2]",
        ),
        (
            "let mut a = [1, 2]\na[1] = a\n\"#{a}\"",
            "[1, [1, 2]]",
        ),
        // What the index expression changes is kept too.
        (
            "let mut m = map { \"n\": 0 }\nfn next() { m[\"n\"] = m[\"n\"] + 1\nreturn \"k#{m[\"n\"]}\" }\nm[next()] = true\n\"#{m[\"n\"]} #{m[\"k1\"]}\"",
            "1 true",
        ),
        (
            "let mut a = 1\nfn f() { let mut a = [0]\na[0] = 5\nreturn a[0] }\n\"#{f()} #{a}\"",
            "5 1",
        ),
    ] {
        let result = run(&mut Interpreter::new(), source).unwrap();
        assert_eq!(result.to_string(), expected, "{source}");
    }

    let setup = "let mut a = [[1], map { \"k\": [2] }, 3]\n";
    for (write, message) in [
        ("a[3] = 0", "Index out of bounds: index 3, length 3"),
        ("a[-1] = 0", "Index out of bounds"),
        ("a[0][1] = 0", "Index out of bounds: index 1, length 1"),
        ("a[\"x\"] = 0", "Array index must be an integer"),
        ("a[1][0] = 0", "Map key must be a string"),
        ("a[1][\"none\"][0] = 0", "Key 'none' not found in map"),
        ("a[2][0] = 0", "Cannot index into non-collection value"),
        ("fixed[0] = 1", "not declared with 'let mut'"),
        ("missing[0] = 1", "missing"),
    ] {
        let mut interpreter = Interpreter::new();
        run(&mut interpreter, &format!("{setup}let fixed = [0]")).unwrap();
        let error = run(&mut interpreter, write).unwrap_err().to_string();
        assert!(error.contains(message), "{write}: {error}");
        let after = run(&mut interpreter, "\"#{a} #{fixed}\"").unwrap();
        assert_eq!(after.to_string(), "[[1], { k: [2] }, 3] [0]", "{write}");
    }
}
