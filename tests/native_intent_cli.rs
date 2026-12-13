//! Exercise native Intent through the actual command, without a paired server.
use std::process::{Command, Output};

fn check(source: &str, outcome: &str, json: bool) -> Output {
    check_call(source, "sample()", outcome, json)
}

fn check_call(source: &str, call: &str, outcome: &str, json: bool) -> Output {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("helpers.tnt"), source).unwrap();
    std::fs::write(
        root.path().join("library.intent"),
        format!(
            "# Native testing\n\n## Glossary\n\n| Term | Means |\n|------|-------|\n| exercising the helper | call: {call}, source: helpers.tnt |\n\nFeature: Native helper\n  id: feature.native\n\n  Scenario: Selected helper\n    When exercising the helper\n    → {outcome}\n"
        ),
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ntnt"));
    cmd.args(["intent", "check"])
        .arg(root.path().join("library.intent"))
        .arg("-v");
    if json {
        cmd.arg("--json");
    }
    cmd.bounded_output()
}

#[test]
fn native_async_callbacks_fail_closed_even_when_caught_or_aliased() {
    for source in [
        "import { parallel } from \"std/concurrent\"\nfn sample() { let result = parallel([fn() { assert(false) }])\n assert(is_err(result)) }",
        "import { spawn, await_task } from \"std/concurrent\"\nfn sample() { let start = spawn\n let task = start(fn() { assert(false) })\n await_task(task)\n assert(true) }",
        "import { parallel } from \"std/concurrent\"\nfn attempt() { let ignored = parallel([fn() { assert(false) }]) otherwise { return 0 }\n return 0 }\nfn sample() { attempt()\n assert(true) }",
    ] {
        for json in [false, true] {
            let output = check(source, "native assertions pass", json);
            assert!(!output.status.success(), "unsupported callback went green: {}", String::from_utf8_lossy(&output.stdout));
            assert!(String::from_utf8_lossy(&output.stdout).contains("Unsupported native test capability"));
            if json {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(report["passed"], false);
            }
        }
    }
}

#[test]
fn native_result_glossary_definitions_keep_priority() {
    for (term, meaning, value, expected) in [
        ("result is valid", "is non-empty", "\"hello\"", true),
        ("result is valid", "is non-empty", "\"\"", false),
        ("result equals valid", "result is 99", "\"valid\"", false),
        ("result is valid", "result equals accepted", "99", true),
        ("result is {label}", "is non-empty", "\"hello\"", true),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("helpers.tnt"),
            format!("fn sample() {{ return {value} }}"),
        )
        .unwrap();
        let outcome = if term.starts_with("result equals") {
            "result equals valid"
        } else {
            "result is valid"
        };
        let suite = write_suite(root.path(), outcome);
        let spec = std::fs::read_to_string(&suite).unwrap().replace(
            "\n\nFeature:",
            &format!(
                "\n| {term} | {meaning} |\n| result equals accepted | result is 99 |\n\nFeature:"
            ),
        );
        std::fs::write(&suite, spec).unwrap();
        for args in [vec!["-v"], vec!["--json"]] {
            let output = run_suite(&suite, &args);
            assert_eq!(
                output.status.success(),
                expected,
                "{term}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }
}

#[test]
fn native_selection_does_not_report_unselected_components_passing() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("helpers.tnt"), "fn sample() { return 42 }").unwrap();
    let suite = write_suite(root.path(), "result is 42");
    let mut spec = std::fs::read_to_string(&suite).unwrap();
    spec.push_str("\nComponent: Unselected\n  id: component.unselected\n  Scenario: Other case\n    When exercising the helper\n    → result is 0\n");
    std::fs::write(&suite, spec).unwrap();
    let output = run_suite(&suite, &["--case", "Selected helper", "--json"]);
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["components"].as_array().unwrap().is_empty(),
        "unexecuted components reported: {report}"
    );
}

#[test]
fn native_assertion_entries_report_actual_work() {
    for (source, success) in [
        ("fn sample() { assert(true) }", true),
        ("fn sample() { assert(false) }", false),
        (
            "fn sample() { assert(true)\nreturn Err(\"deliberate error\") }",
            false,
        ),
        ("fn sample() { return 42 }", false),
    ] {
        for json in [false, true] {
            let output = check(source, "native assertions pass", json);
            assert_eq!(
                output.status.success(),
                success,
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if json {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(
                    report["features"][0]["scenarios"][0]["status"],
                    if success { "pass" } else { "fail" }
                );
            }
        }
    }
}

#[test]
fn native_values_round_trip_without_string_coercion() {
    for literal in [
        r#""42""#,
        r#""{label}""#,
        r#""$label""#,
        "42",
        "42.0",
        "true",
        "false",
        "None",
        "Some(42)",
        r#"Err("expected")"#,
        r#"Ok(map { "items": [1, true, "x,y", None], "nested": Some(false) })"#,
    ] {
        let output = check_call(
            "fn sample(value) { return value }",
            &format!("sample({literal})"),
            &format!("result is {literal}"),
            true,
        );
        assert!(
            output.status.success(),
            "literal={literal}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for (source, expected) in [
        (r#"fn sample() { return "42" }"#, "42"),
        ("fn sample() { return 42 }", r#""42""#),
        ("fn sample() { return Some(42) }", "42"),
        ("fn sample() { return 42.0 }", "42"),
    ] {
        let output = check(source, &format!("result is {expected}"), true);
        assert!(
            !output.status.success(),
            "different native types compared equal: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn native_unresolved_given_is_not_descriptive_success() {
    for json in [false, true] {
        let output = check(
            "fn sample() { assert(true) }",
            "native assertions pass\n    Given an unprovisioned database",
            json,
        );
        assert!(
            !output.status.success(),
            "ignored Given became green: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        if json {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["passed"], false);
            assert_eq!(
                report["passed_assertions"], 0,
                "must not run native entry with unexecuted setup"
            );
        }
    }
}

#[test]
fn native_http_predicate_is_not_function_evidence() {
    for outcome in [
        "status 200",
        "header \"X-Test\" contains \"yes\"",
        "ends with \"...\" or equals original",
        "",
    ] {
        for json in [false, true] {
            let output = check(r#"fn sample() { return "short" }"#, outcome, json);
            assert!(
                !output.status.success(),
                "unsupported/empty predicate went green ({outcome}): {}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }
}

fn write_suite(root: &std::path::Path, outcome: &str) -> std::path::PathBuf {
    let path = root.join("library.intent");
    std::fs::write(&path, format!("# Native\n\n## Glossary\n\n| Term | Means |\n|------|-------|\n| exercising the helper | call: sample(), source: helpers.tnt |\n\nFeature: Native\n  id: feature.native\n  Scenario: Selected helper\n    When exercising the helper\n    → {outcome}\n")).unwrap();
    path
}

fn run_suite(path: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["intent", "check"])
        .arg(path)
        .args(args)
        .bounded_output()
}

#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;

#[test]
fn native_rerun_selects_one_declared_case_without_shell_expansion() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let original = write_suite(root, "result is true");
    let suite = "team's $HOME.intent";
    let name = "Sam's $HOME; $(echo WRONG)";
    let mut spec = std::fs::read_to_string(original)
        .unwrap()
        .replace("Selected helper", name);
    spec.push_str(
        "\n  Scenario: Not selected\n    When exercising the helper\n    → result is false\n",
    );
    std::fs::write(root.join(suite), spec).unwrap();
    let helper = root.join("helpers.tnt");
    std::fs::write(&helper, "fn sample() { return false }").unwrap();
    let binary = env!("CARGO_BIN_EXE_ntnt");
    let run = |args: &[&str]| {
        Command::new(binary)
            .current_dir(root)
            .args(args)
            .bounded_output()
    };
    let output = run(&["intent", "check", suite, "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let failure = &report["native_failures"][0];
    assert_eq!(failure["kind"], "predicate", "{report}");
    assert_eq!(failure["case"], name);
    assert_eq!(failure["scenario_line"], 11);
    assert_eq!(failure["step"], 1);
    assert_eq!(failure["expected"], "true");
    assert_eq!(failure["actual"], "false");
    let argv = failure["rerun"]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(argv, ["ntnt", "intent", "check", suite, "--case", name]);
    let check = |success: bool| {
        let focused = run(&argv[1..]);
        assert_eq!(focused.status.success(), success, "{:?}", focused);
        let json = run(&[&argv[1..], &["--json"]].concat());
        let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(report["passed"], success);
        assert_eq!(report["summary"]["total_scenarios"], 1);
        #[cfg(unix)]
        {
            let command = failure["rerun"]["posix"].as_str().unwrap();
            let result = Command::new("/bin/sh")
                .args(["-c", &format!("exec {command}")])
                .env("PATH", std::path::Path::new(binary).parent().unwrap())
                .current_dir(root)
                .bounded_output();
            assert_eq!(result.status.success(), success, "{command}: {result:?}");
            if !success {
                let text = String::from_utf8(result.stdout).unwrap();
                assert!(
                    text.contains(command)
                        && text.contains("Expected: true")
                        && text.contains("Observed: false"),
                    "{text}"
                );
            }
        }
    };
    check(false);
    std::fs::write(&helper, "fn sample() { return true }").unwrap();
    check(true);
}

#[test]
fn native_failure_does_not_publish_bindings_or_runtime_data() {
    for (source, outcome, kind) in [
        (
            r#"fn sample(v) { print(v); return "SECRET_OBSERVATION" }"#,
            r#"result is "SECRET_EXPECTATION""#,
            "predicate",
        ),
        (
            r#"fn sample(v) { assert(true); print("SECRET_MESSAGE"); assert(false) }"#,
            "native assertions pass",
            "assertion",
        ),
        (
            r#"fn sample(v) { unwrap(Err("SECRET_ERROR")) }"#,
            "native assertions pass",
            "execution",
        ),
    ] {
        for json in [true, false] {
            let result = check_call(source, r#"sample("SECRET_INPUT")"#, outcome, json);
            assert!(!result.status.success());
            for stream in [&result.stdout, &result.stderr] {
                let text = String::from_utf8_lossy(stream);
                assert!(!text.contains("SECRET_"), "{text}");
            }
            if json {
                let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
                assert_eq!(report["native_failures"][0]["kind"], kind, "{report}");
                if kind == "assertion" {
                    assert_eq!(report["native_failures"][0]["step"], 2);
                }
            }
        }
    }
}

#[test]
fn native_type_mismatch_identifies_the_rejected_predicate() {
    let output = check(
        "fn sample() { return 42 }",
        "result is 42\n    → body contains \"ok\"",
        true,
    );
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let failure = &report["native_failures"][0];
    assert_eq!(failure["kind"], "predicate", "{report}");
    assert_eq!(failure["step"], 2, "{report}");
}

#[test]
fn component_and_legacy_native_reports_omit_private_data() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("helpers.tnt"),
        r#"fn sample() { return "PRIVATE_ACTUAL" }"#,
    )
    .unwrap();
    let suite = dir.path().join("library.intent");
    for (legacy, spec) in [
        (
            false,
            r#"Component: Native
  id: component.native
  Inherent Behavior:
    → result is "PRIVATE_COMPONENT"
  Scenario: Selected helper
    When exercising the helper
    → result is true
"#,
        ),
        (
            true,
            r#"Feature: Legacy
  id: feature.legacy
  test:
    - request: FUNCTION_CALL helpers.tnt::sample
      assert:
        - body contains "PRIVATE_EXPECTED"
"#,
        ),
    ] {
        std::fs::write(&suite, format!("# Native\n\n## Glossary\n\n| Term | Means |\n|------|-------|\n| exercising the helper | call: sample(), source: helpers.tnt |\n| unused | call: sample(\"PRIVATE_BINDING\"), source: helpers.tnt |\n\n{spec}")).unwrap();
        for arg in ["--json", "-vv"] {
            let output = run_suite(&suite, &[arg]);
            assert_eq!(output.status.code(), Some(1));
            if legacy {
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(
                    text.contains("Native result did not satisfy the predicate"),
                    "{text}"
                );
            }
            if arg == "--json" {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert!(
                    report["failed_assertions"].as_u64().unwrap() > 0,
                    "{report}"
                );
                if legacy {
                    assert_eq!(report["features"][0]["tests"][0]["method"], "FUNCTION_CALL");
                } else {
                    assert_eq!(
                        report["native_failures"][0]["kind"], "predicate",
                        "{report}"
                    );
                }
            }
            for stream in [&output.stdout, &output.stderr] {
                let rendered = String::from_utf8_lossy(stream);
                assert!(!rendered.contains("PRIVATE_"), "{rendered}");
            }
        }
    }
}

#[test]
fn blocked_native_input_is_not_a_rerunnable_observation() {
    let output = check_call(
        "fn sample(v) { assert(false) }",
        r#"sample("SECRET_BINDING"), input: test_data.missing"#,
        "native assertions pass",
        true,
    );
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["passed"], false);
    assert_eq!(report["total_assertions"], 0);
    assert!(report.get("native_failures").is_none());
    assert!(!report.to_string().contains("SECRET_BINDING"), "{report}");
}

#[test]
fn native_rerun_handles_components_and_rejects_ambiguous_names() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("helpers.tnt"),
        "fn sample() { assert(false) }",
    )
    .unwrap();
    let suite = write_suite(dir.path(), "native assertions pass");
    let spec = std::fs::read_to_string(&suite)
        .unwrap()
        .replace("Feature: Native", "Component: Native");
    std::fs::write(&suite, &spec).unwrap();
    let report = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["intent", "check"])
            .arg(&suite)
            .arg("--json")
            .args(args)
            .bounded_output();
        assert_eq!(output.status.code(), Some(1));
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let single = report(&[]);
    assert_eq!(
        single["native_failures"][0]["location"], "helpers.tnt:1",
        "{single}"
    );
    assert!(single["native_failures"][0]["rerun"].is_object());
    std::fs::write(&suite, format!("{spec}\nFeature: Another\n  id: feature.another\n  Scenario: Selected helper\n    When exercising the helper\n    → native assertions pass\n")).unwrap();
    let all = report(&[]);
    assert_eq!(all["native_failures"].as_array().unwrap().len(), 2);
    for failure in all["native_failures"].as_array().unwrap() {
        assert_eq!(failure["unavailable"], "ambiguous scenario name");
        assert!(failure.get("rerun").is_none());
    }
    let duplicate = report(&["--case", "Selected helper"]);
    assert_eq!(duplicate["passed"], false);
    assert_eq!(duplicate["total_assertions"], 0);
    assert_eq!(duplicate["matches"], 2);
}

#[test]
fn native_rerun_uses_the_declared_name_not_expanded_row_data() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("helpers.tnt"), "fn sample(v) { return v }").unwrap();
    let suite = write_suite(dir.path(), "result is true");
    let spec = std::fs::read_to_string(&suite)
        .unwrap()
        .replace(
            "sample(), source: helpers.tnt",
            "sample({v}), source: helpers.tnt, input: test_data.rows",
        )
        .replace("Selected helper", "-Special");
    std::fs::write(&suite, format!("{spec}\nTest Cases: Rows\n  id: test_data.rows\n  | v |\n  | true |\n  | \"PRIVATE_ROW\" |\n")).unwrap();
    let result = run_suite(&suite, &["--json"]);
    let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(!json.to_string().contains("PRIVATE_ROW"));
    let failure = &json["native_failures"][0];
    assert_eq!(failure["row"], 2, "{json}");
    assert_eq!(failure["rerun"]["argv"][4], "--case=-Special");
    assert_eq!(failure["rerun"]["from"], "suite_directory");
    let rerun = run_suite(&suite, &["--case=-Special", "--json"]);
    assert_eq!(rerun.status.code(), Some(1));
    let focused: serde_json::Value = serde_json::from_slice(&rerun.stdout).unwrap();
    assert_eq!(focused["native_failures"], json["native_failures"]);
}

#[test]
fn native_relative_imports_and_assertion_source_locations() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("nested")).unwrap();
    std::fs::write(
        root.path().join("helpers.tnt"),
        "import { verify } from \"./nested/child.tnt\"\nfn sample() { verify() }",
    )
    .unwrap();
    let child = root.path().join("nested/child.tnt");
    let suite = write_suite(root.path(), "native assertions pass");
    for (condition, success) in [("true", true), ("false", false)] {
        std::fs::write(
            &child,
            format!("// Import-safe module\nfn verify() {{\n    assert({condition})\n}}\n"),
        )
        .unwrap();
        let output = run_suite(&suite, &["--json"]);
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("child.tnt:3"),
            "missing actual assertion location: {text}"
        );
    }
}

#[test]
fn native_case_selection_and_empty_runs_agree_with_json() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("helpers.tnt"),
        "fn sample() { assert(true) }",
    )
    .unwrap();
    let suite = write_suite(root.path(), "native assertions pass");
    for (name, success) in [("Selected helper", true), ("not present", false)] {
        for json in [false, true] {
            let mut args = vec!["--case", name];
            if json {
                args.push("--json");
            }
            let output = run_suite(&suite, &args);
            assert_eq!(
                output.status.success(),
                success,
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            if json {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(report["passed"], success);
                if !success {
                    assert_eq!(report["total_assertions"], 0);
                }
            }
        }
    }
    std::fs::write(
        &suite,
        "# Empty\n\nFeature: Unimplemented\n  id: feature.empty\n",
    )
    .unwrap();
    let output = run_suite(&suite, &["--json"]);
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["passed"], false);
    assert_eq!(report["features"][0]["passed"], false);
}

#[test]
fn native_clean_environment_and_failure_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let recorded = root.path().join("observed-root.txt");
    let record_literal = serde_json::to_string(recorded.to_str().unwrap()).unwrap();
    let suite = write_suite(root.path(), "native assertions pass");
    for ending in [
        "assert(true)",
        "assert(false)",
        "return Err(\"deliberate\")",
    ] {
        std::fs::write(root.path().join("helpers.tnt"), format!("import {{ get_env, cwd }} from \"std/env\"\nimport {{ write_file }} from \"std/fs\"\nfn sample() {{\n  assert(is_none(get_env(\"DATABASE_URL\")))\n  assert(is_none(get_env(\"NTNT_PROCESS_ENABLE\")))\n  unwrap(write_file({record_literal}, cwd()))\n  unwrap(write_file(\"fixture.txt\", \"disposable\"))\n  {ending}\n}}\n")).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["intent", "check"])
            .arg(&suite)
            .arg("--json")
            .env("DATABASE_URL", "must-not-inherit")
            .env("NTNT_PROCESS_ENABLE", "1")
            .bounded_output();
        assert_eq!(
            output.status.success(),
            ending == "assert(true)",
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let fixture_root = std::fs::read_to_string(&recorded).unwrap();
        assert!(
            !std::path::Path::new(&fixture_root).exists(),
            "owned fixture directory leaked: {fixture_root}"
        );
    }
}

#[test]
fn native_missing_binding_autorun_and_server_actions_fail() {
    for source in [
        "fn different() { assert(true) }",
        "fn sample() { assert(true) }\nsample()",
        "listen(19234)\nfn sample() { assert(true) }",
    ] {
        let output = check(source, "native assertions pass", true);
        assert!(
            !output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["passed"], false);
    }
}

#[test]
fn native_table_preserves_quoted_numeric_strings() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("helpers.tnt"),
        "fn sample(value) { assert(value == \"42\") }",
    )
    .unwrap();
    let suite = root.path().join("library.intent");
    std::fs::write(&suite, "# Typed rows\n\n## Glossary\n\n| Term | Means |\n|------|-------|\n| exercising rows | call: sample({input}), source: helpers.tnt, input: test_data.values |\n\nFeature: Rows\n  id: feature.rows\n  Scenario: Quoted input\n    When exercising rows\n    → native assertions pass\n\nTest Cases: Values\n  id: test_data.values\n  | input |\n  | \"42\" |\n").unwrap();
    let output = run_suite(&suite, &["--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn checked_in_native_sqlite_example_runs_through_cli() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/native_testing/library.intent");
    let output = run_suite(&fixture, &["--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["total_scenarios"], 3);
    assert_eq!(report["passed"], true);
}

#[test]
fn native_missing_data_cannot_fall_back_to_one_successful_call() {
    let output = check_call(
        "fn sample() { assert(true) }",
        "sample(), input: test_data.missing",
        "native assertions pass",
        true,
    );
    assert!(
        !output.status.success(),
        "missing data executed a fallback case: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn native_deadline_cleans_the_owned_fixture_root() {
    let root = tempfile::tempdir().unwrap();
    let record = root.path().join("observed.txt");
    let literal = serde_json::to_string(record.to_str().unwrap()).unwrap();
    std::fs::write(root.path().join("helpers.tnt"), format!("import {{ cwd }} from \"std/env\"\nimport {{ write_file }} from \"std/fs\"\nimport {{ sleep_ms }} from \"std/concurrent\"\nfn sample() {{ unwrap(write_file({literal}, cwd()))\n sleep_ms(60000)\n assert(true) }}")).unwrap();
    let suite = write_suite(root.path(), "native assertions pass");
    let output = run_suite(&suite, &["--json"]);
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("timed out"), "{text}");
    let fixture_root = std::fs::read_to_string(record).unwrap();
    assert!(!std::path::Path::new(&fixture_root).exists());
}

#[test]
fn native_cli_defaults_to_strict_runtime_checks() {
    let output = check(
        "fn sample() { let xs = [1]\n let ignored = xs[9]\n assert(true) }",
        "native assertions pass",
        true,
    );
    assert!(
        !output.status.success(),
        "native child silently used warn mode: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn native_library_value_call_needs_no_server() {
    for json in [false, true] {
        let output = check("fn sample() -> Int { return 42 }\n", "result is 42", json);
        assert!(
            output.status.success(),
            "stdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if json {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["failed_assertions"], 0);
            assert_eq!(report["features"][0]["scenarios"][0]["status"], "pass");
        } else {
            assert!(!String::from_utf8_lossy(&output.stdout).contains("Starting server"));
        }
    }
}

#[test]
fn simple_http_intent_remains_executable() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/simple_server/server.intent");
    for json in [false, true] {
        let mut args = vec!["--port", "0"];
        if json {
            args.push("--json");
        }
        let output = run_suite(&fixture, &args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if json {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["passed"], true);
            assert_eq!(report["summary"]["passing_scenarios"], 2);
            assert_eq!(report["passed_assertions"], 8);
        } else {
            assert!(
                stdout.contains("Assertions: 8 passed, 0 failed"),
                "{stdout}"
            );
        }
    }
}

#[test]
fn ephemeral_http_uses_the_child_listener_not_its_output() {
    let root = tempfile::tempdir().unwrap();
    let suite = root.path().join("app.intent");
    std::fs::write(&suite, include_str!("fixtures/simple_server/server.intent")).unwrap();
    let run = |app: &str| {
        std::fs::write(
            suite.with_extension("tnt"),
            format!(
                r#"
print("NTNT_READY {{\"host\":\"127.0.0.1\",\"port\":1}}")
{app}
"#
            ),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["intent", "check"])
            .arg(&suite)
            .args(["--port", "0", "--case", "Check server health", "--json"])
            .env("TMPDIR", root.path())
            .env("TMP", root.path())
            .env("TEMP", root.path())
            .bounded_output();
        assert!(!std::fs::read_dir(root.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("ntnt-intent-")));
        output
    };
    let output = run(r#"
import { json } from "std/http/server"
// @implements: feature.health_check
fn health(req) { json(map { "status": "ok", "version": "1.0.0" }) }
server 8080 { GET /health -> health }
"#);
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["passing_scenarios"], 1);
    assert_eq!(report["passed_assertions"], 4);

    for app in [
        "",
        r#"get("/health", fn(req) { text("ok") })
listen(0, map { "host": "0.0.0.0" })"#,
    ] {
        let output = run(app);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("before becoming ready"));
    }
}

/// Regression for #224: `header {name} exists|equals` must execute against a
/// real response, pass on the right value and fail on a wrong/missing one.
#[test]
fn http_header_exists_and_equals_execute_against_redirect() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("redirect.tnt"),
        "import { redirect } from \"std/http/server\"\n\n// @implements: feature.redirect_header\nfn home(req) {\n    return redirect(\"/login\")\n}\n\nget(\"/\", home)\nlisten(8080)\n",
    )
    .unwrap();
    let write_intent = |outcomes: &[&str]| {
        let body: String = outcomes.iter().map(|o| format!("    → {o}\n")).collect();
        let path = root.path().join("redirect.intent");
        std::fs::write(
            &path,
            format!("## Glossary\n\n| Term | Means |\n|------|-------|\n| a visitor opens {{path}} | GET {{path}} |\n\n---\n\nFeature: Redirect header\n  id: feature.redirect_header\n\n  Scenario: The redirect identifies its destination\n    When a visitor opens /\n{body}"),
        )
        .unwrap();
        path
    };
    let run = |path: &std::path::Path| {
        let output = run_suite(path, &["--port", "0", "--json"]);
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
                panic!(
                    "{e}: stdout={}\nstderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            });
        let assertions = report["features"][0]["scenarios"][0]["test_result"]["assertions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let results: Vec<(String, bool)> = assertions
            .iter()
            .map(|a| {
                (
                    a["assertion_text"].as_str().unwrap().to_string(),
                    a["passed"].as_bool().unwrap(),
                )
            })
            .collect();
        (output.status.success(), report, results)
    };

    let passing = write_intent(&[
        "status: 302",
        "header location exists",
        "header Location equals /login",
        "header \"location\" equals \"/login\"",
    ]);
    let (ok, report, results) = run(&passing);
    assert!(ok, "{report:#}");
    assert_eq!(report["total_assertions"], 4, "{report:#}");
    assert_eq!(report["passed_assertions"], 4, "{report:#}");
    assert_eq!(
        results,
        vec![
            ("status: 302".to_string(), true),
            ("header \"location\" exists".to_string(), true),
            ("header \"Location\" equals \"/login\"".to_string(), true),
            ("header \"location\" equals \"/login\"".to_string(), true),
        ]
    );

    // Equals is exact (a prefix is not a match) and a missing header fails.
    let failing = write_intent(&[
        "status: 302",
        "header x-not-present exists",
        "header location equals /log",
        "header \"location\" equals \"/login/extra\"",
    ]);
    let (ok, report, results) = run(&failing);
    assert!(!ok, "{report:#}");
    assert_eq!(report["total_assertions"], 4, "{report:#}");
    assert_eq!(report["failed_assertions"], 3, "{report:#}");
    assert_eq!(
        results,
        vec![
            ("status: 302".to_string(), true),
            ("header \"x-not-present\" exists".to_string(), false),
            ("header \"location\" equals \"/log\"".to_string(), false),
            (
                "header \"location\" equals \"/login/extra\"".to_string(),
                false
            ),
        ]
    );
}
