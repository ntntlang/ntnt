//! Tests of the `ntnt intent` commands, and of `NTNT_LISTEN_PORT`.

use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

// ============================================================================
// Helper Functions
// ============================================================================

/// Helper to run ntnt command and capture output
///
/// Prefers debug binary since that's what `cargo test` rebuilds.
/// Set NTNT_TEST_BINARY env var to override.
fn run_ntnt(args: &[&str]) -> (String, String, i32) {
    let binary = std::env::var("NTNT_TEST_BINARY").ok().unwrap_or_else(|| {
        // Account for .exe extension on Windows
        let exe = std::env::consts::EXE_SUFFIX;
        let debug_path = format!("./target/debug/ntnt{}", exe);
        let dev_release_path = format!("./target/dev-release/ntnt{}", exe);
        let release_path = format!("./target/release/ntnt{}", exe);

        // Prefer debug binary since cargo test rebuilds it
        if std::path::Path::new(&debug_path).exists() {
            debug_path
        } else if std::path::Path::new(&dev_release_path).exists() {
            dev_release_path
        } else {
            release_path
        }
    });

    let output = Command::new(binary)
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("Failed to execute ntnt");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let code = output.status.code().unwrap_or(-1);

    (stdout, stderr, code)
}

/// Kill a child process and all its descendants
fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }

    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }

    let _ = child.wait();
}

/// Helper to wait for a server to be ready
fn wait_for_server(url: &str, timeout_secs: u64) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed().as_secs() < timeout_secs {
        if let Ok(response) = reqwest::blocking::get(url) {
            if response.status().is_success() {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    false
}

// ============================================================================
// Integration Tests - Server Endpoints (Network Required)
// ============================================================================

// ============================================================================
// Intent Check Tests (Regression Tests - Run on CI)
// ============================================================================

#[test]
fn test_intent_check_json_flag() {
    let (stdout, _stderr, code) = run_ntnt(&[
        "intent",
        "check",
        "tests/fixtures/simple_server/server.tnt",
        "--port",
        "0",
        "--json",
    ]);

    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("--json should output valid JSON");

    assert!(json["features"].is_array(), "Should have features array");
    assert!(
        json["total_assertions"].is_number(),
        "Should have total_assertions"
    );
    assert!(
        json["passed_assertions"].is_number(),
        "Should have passed_assertions"
    );
    assert!(
        json["failed_assertions"].is_number(),
        "Should have failed_assertions"
    );
    assert_eq!(code, 0, "Simple server tests should pass");
}

#[test]
fn test_intent_check_actually_passes() {
    let (stdout, stderr, code) = run_ntnt(&[
        "intent",
        "check",
        "tests/fixtures/simple_server/server.tnt",
        "--port",
        "0",
    ]);
    let output = format!("{}{}", stdout, stderr);

    assert_eq!(
        code, 0,
        "intent check should pass on simple_server fixture.\nOutput:\n{}",
        output
    );

    assert!(
        output.contains("passed") && output.contains("0 failed"),
        "Should show passing tests with 0 failures.\nOutput:\n{}",
        output
    );
}

#[test]
fn test_intent_check_fails_on_bad_assertions() {
    let temp_dir = tempfile::tempdir().unwrap();
    let test_tnt = temp_dir
        .path()
        .join("test_fail_check.tnt")
        .to_string_lossy()
        .to_string();
    let test_intent = temp_dir
        .path()
        .join("test_fail_check.intent")
        .to_string_lossy()
        .to_string();

    fs::write(
        &test_tnt,
        r#"
import { html } from "std/http/server"

fn handler(req) {
    return html("<html><body>hello</body></html>")
}

get("/", handler)
listen(8080)
"#,
    )
    .unwrap();

    fs::write(
        &test_intent,
        r#"# Failing Test
## Overview
Test that should fail.

---

## Glossary

| Term | Means |
|------|-------|
| a user visits $path | GET $path |
| they see {text} | body contains {text} |

---

Feature: Bad Test
  id: feature.bad_test
  description: "This should fail"

  Scenario: Wrong content
    description: "Expects goodbye but gets hello"
    When a user visits /
    → status 200
    → they see "goodbye"
"#,
    )
    .unwrap();

    let (stdout, stderr, code) = run_ntnt(&["intent", "check", &test_tnt, "--port", "0"]);
    assert!(
        stdout.contains("Assertions: 1 passed, 1 failed"),
        "{stdout} {stderr}"
    );

    let output = format!("{}{}", stdout, stderr);

    assert_ne!(
        code, 0,
        "intent check should fail when assertions don't match.\nOutput:\n{}",
        output
    );
}

#[test]
fn test_async_server_respects_listen_port_env_var() {
    let temp_dir = std::env::temp_dir();
    let test_file = temp_dir
        .join("test_port_env.tnt")
        .to_string_lossy()
        .to_string();

    fs::write(
        &test_file,
        r#"
import { json } from "std/http/server"

fn handler(req) {
    return json(map { "port_test": "ok" })
}

get("/", handler)
listen(8080)
"#,
    )
    .unwrap();

    let test_port = 19876;
    let binary = std::env::var("NTNT_TEST_BINARY").ok().unwrap_or_else(|| {
        // Account for .exe extension on Windows
        let exe = std::env::consts::EXE_SUFFIX;
        let debug_path = format!("./target/debug/ntnt{}", exe);
        let dev_release_path = format!("./target/dev-release/ntnt{}", exe);
        let release_path = format!("./target/release/ntnt{}", exe);

        if std::path::Path::new(&debug_path).exists() {
            debug_path
        } else if std::path::Path::new(&dev_release_path).exists() {
            dev_release_path
        } else {
            release_path
        }
    });

    let mut cmd = Command::new(&binary);
    cmd.args(["run", &test_file])
        .env("NTNT_LISTEN_PORT", test_port.to_string())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    cmd.process_group(0);

    let child = cmd.spawn();

    if let Ok(mut child) = child {
        thread::sleep(Duration::from_secs(2));

        let correct_url = format!("http://127.0.0.1:{}", test_port);
        let on_correct_port = wait_for_server(&correct_url, 3);

        kill_process_tree(&mut child);
        fs::remove_file(&test_file).ok();

        assert!(
            on_correct_port,
            "Server should listen on NTNT_LISTEN_PORT ({})",
            test_port
        );
    } else {
        fs::remove_file(&test_file).ok();
        panic!("Failed to start ntnt process");
    }
}

// ============================================================================
// CLI Help Tests
// ============================================================================

#[test]
fn test_intent_subcommand_help() {
    let (stdout, stderr, _) = run_ntnt(&["intent", "--help"]);
    let output = format!("{}{}", stdout, stderr);

    assert!(
        output.contains("check") || output.contains("Check"),
        "Help should mention check"
    );
    assert!(
        output.contains("init") || output.contains("Init"),
        "Help should mention init"
    );
}

// ============================================================================
// Intent File Format Tests
// ============================================================================

#[test]
fn test_intent_init_generates_stub() {
    let temp_dir = std::env::temp_dir();
    let test_intent = temp_dir
        .join("test_init.intent")
        .to_string_lossy()
        .to_string();
    let test_tnt = temp_dir.join("test_init.tnt").to_string_lossy().to_string();

    fs::write(
        &test_intent,
        r#"# Test Project
# A simple test

## Overview
Test project for init command.

## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| they see {text} | body contains {text} |
| success response | status 200 |

---

Feature: Hello World
  id: feature.hello_world
  description: "Display hello world"

  Scenario: View hello world
    When a user visits /
    → success response
    → they see "Hello"
"#,
    )
    .unwrap();

    let (_stdout, _stderr, code) = run_ntnt(&["intent", "init", &test_intent, "-o", &test_tnt]);

    fs::remove_file(&test_intent).ok();

    if code == 0 {
        assert!(
            fs::metadata(&test_tnt).is_ok(),
            "Should create output .tnt file"
        );

        let content = fs::read_to_string(&test_tnt).unwrap_or_default();
        assert!(
            content.contains("Feature: Hello World") || content.contains("feature.hello_world"),
            "Generated file should reference the feature"
        );

        fs::remove_file(&test_tnt).ok();
    }
}

#[test]
fn test_intent_check_valid_file() {
    let (stdout, stderr, code) = run_ntnt(&["intent", "check", "examples/intent_demo/server.tnt"]);
    let output = format!("{}{}", stdout, stderr);

    assert!(
        code == 0 || code == 1 || output.contains("Intent file not found"),
        "intent check should work, have test failures, or report missing intent file"
    );
}

#[test]
fn test_intent_coverage_command() {
    let (stdout, stderr, code) =
        run_ntnt(&["intent", "coverage", "examples/intent_demo/server.tnt"]);

    if code == 0 {
        assert!(
            stdout.contains("%")
                || stderr.contains("%")
                || stdout.contains("Feature")
                || stderr.contains("Feature"),
            "Coverage should show percentage or feature info"
        );
    }
}

// ============================================================================
// ntnt intent lint (DD-063 Rec 4b)
// ============================================================================

/// Write an intent file to a unique temp path, run `ntnt intent lint` on it
/// (plus extra args), clean up, and return (stdout, stderr, exit_code).
fn run_intent_lint(content: &str, extra_args: &[&str]) -> (String, String, i32) {
    use std::io::Write as _;
    static LINT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = LINT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "ntnt_intent_lint_{}_{}.intent",
        std::process::id(),
        counter
    ));
    let mut file = std::fs::File::create(&path).expect("create intent file");
    write!(file, "{}", content).expect("write intent file");
    drop(file);

    let path_str = path.to_string_lossy().to_string();
    let mut args = vec!["intent", "lint", path_str.as_str()];
    args.extend_from_slice(extra_args);
    let result = run_ntnt(&args);

    std::fs::remove_file(&path).ok();
    result
}

const CLEAN_INTENT: &str = r#"## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the homepage | / |
| they see {text} | body contains {text} |
| success response | status 200 |

---

Feature: Home Page
  id: feature.home

  Scenario: First visit
    When a user visits the homepage
    → success response
    → they see "Welcome"
"#;

#[test]
fn intent_lint_clean_file_exits_zero() {
    let (stdout, _stderr, exit_code) = run_intent_lint(CLEAN_INTENT, &[]);
    assert_eq!(exit_code, 0, "clean intent should pass: {stdout}");
    assert!(stdout.contains("No issues found"), "{stdout}");
}

/// Regression for #224: documented header primitives must resolve.
#[test]
fn intent_lint_resolves_header_exists_and_equals_terms() {
    let content = r#"## Glossary

| Term | Means |
|------|-------|
| a visitor opens {path} | GET {path} |

---

Feature: Redirect header
  id: feature.redirect_header

  Scenario: The redirect identifies its destination
    When a visitor opens /
    → status: 302
    → header location exists
    → header location equals /login
    → header "location" equals "/login"
    → header "Content-Type" contains "text/html"
"#;
    let (stdout, _stderr, exit_code) = run_intent_lint(content, &[]);
    assert_eq!(exit_code, 0, "header terms should resolve: {stdout}");
    assert!(!stdout.contains("unresolved_term"), "{stdout}");
    assert!(stdout.contains("No issues found"), "{stdout}");
}

#[test]
fn intent_lint_unknown_term_exits_one_with_suggestion() {
    let content = CLEAN_INTENT.replace("→ success response", "→ succes response");
    let (stdout, _stderr, exit_code) = run_intent_lint(&content, &[]);
    assert_eq!(exit_code, 1, "unresolved term should fail: {stdout}");
    assert!(stdout.contains("unresolved_term"), "{stdout}");
    assert!(
        stdout.contains("did you mean") && stdout.contains("success response"),
        "should suggest the near-miss glossary term: {stdout}"
    );
}

#[test]
fn intent_lint_unresolved_when_clause_exits_one() {
    let content = CLEAN_INTENT.replace(
        "When a user visits the homepage",
        "When a user creates a task",
    );
    let (stdout, _stderr, exit_code) = run_intent_lint(&content, &[]);
    assert_eq!(exit_code, 1, "{stdout}");
    assert!(stdout.contains("unresolved_when"), "{stdout}");
}

#[test]
fn intent_lint_detects_glossary_cycle() {
    let content = r#"## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the homepage | / |
| term alpha | term beta |
| term beta | term alpha |

---

Feature: Home Page
  id: feature.home

  Scenario: First visit
    When a user visits the homepage
    → term alpha
"#;
    let (stdout, _stderr, exit_code) = run_intent_lint(content, &[]);
    assert_eq!(exit_code, 1, "{stdout}");
    assert!(stdout.contains("cycle"), "{stdout}");
    assert!(stdout.contains("term alpha"), "{stdout}");
}

#[test]
fn intent_lint_orphan_term_warns_but_exits_zero() {
    let content = CLEAN_INTENT.replace(
        "| success response | status 200 |",
        "| success response | status 200 |\n| never used term | status 418 |",
    );
    let (stdout, _stderr, exit_code) = run_intent_lint(&content, &[]);
    assert_eq!(exit_code, 0, "orphans are warnings only: {stdout}");
    assert!(stdout.contains("orphan_term"), "{stdout}");
    assert!(stdout.contains("never used term"), "{stdout}");
}

#[test]
fn intent_lint_json_output_shape() {
    let content = CLEAN_INTENT.replace("→ success response", "→ succes response");
    let (stdout, _stderr, exit_code) = run_intent_lint(&content, &["--json"]);
    assert_eq!(exit_code, 1);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert!(json["errors"].is_array());
    assert!(json["warnings"].is_array());
    assert_eq!(json["errors"][0]["kind"], "unresolved_term");
    assert!(json["errors"][0]["suggestions"].is_array());
    assert!(json["scenarios_checked"].is_number());
}

#[test]
fn intent_lint_reports_each_cycle_exactly_once() {
    // A two-term cycle must yield ONE finding, not one per participant —
    // and not once more via the scenario that references it
    let content = r#"## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the homepage | / |
| term alpha | term beta |
| term beta | term alpha |

---

Feature: Home Page
  id: feature.home

  Scenario: First visit
    When a user visits the homepage
    → term alpha
"#;
    let (stdout, _stderr, exit_code) = run_intent_lint(content, &["--json"]);
    assert_eq!(exit_code, 1);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let cycle_count = json["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "cycle")
        .count();
    assert_eq!(
        cycle_count, 1,
        "cycle reported {cycle_count} times: {stdout}"
    );
}

#[test]
fn intent_lint_json_suggestions_is_empty_array_when_no_near_miss() {
    // Cycle findings carry no suggestions — the key must still be present
    let content = r#"## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the homepage | / |
| term alpha | term beta |
| term beta | term alpha |

---

Feature: Home Page
  id: feature.home

  Scenario: First visit
    When a user visits the homepage
    → term alpha
"#;
    let (stdout, _stderr, _exit) = run_intent_lint(content, &["--json"]);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let cycle = json["errors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "cycle")
        .expect("cycle finding present");
    assert!(
        cycle["suggestions"].is_array() && cycle["suggestions"].as_array().unwrap().is_empty(),
        "suggestions must serialize as an empty array: {stdout}"
    );
}

#[test]
fn intent_lint_warns_on_vacuous_scenario() {
    // A scenario with no outcome lines verifies nothing — warn, don't fail
    let content = r#"## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the homepage | / |

---

Feature: Home Page
  id: feature.home

  Scenario: First visit
    When a user visits the homepage
"#;
    let (stdout, _stderr, exit_code) = run_intent_lint(content, &[]);
    assert_eq!(exit_code, 0, "vacuous scenarios are warnings: {stdout}");
    assert!(stdout.contains("vacuous_scenario"), "{stdout}");
    assert!(
        stdout.contains("passes vacuously") || stdout.contains("pass vacuously"),
        "{stdout}"
    );
}

#[test]
fn intent_lint_warns_on_vacuous_component_scenario() {
    let content = r#"## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |

---

Component: Error Popup
  id: component.error_popup

  Scenario: Popup appears
    When a user visits /error
"#;
    let (stdout, _stderr, exit_code) = run_intent_lint(content, &[]);
    assert_eq!(exit_code, 0, "{stdout}");
    assert!(
        stdout.contains("vacuous_scenario") && stdout.contains("a user visits /error"),
        "component scenarios need the same guard: {stdout}"
    );
    assert!(
        !stdout.contains("orphan_term"),
        "component-scenario clauses count as term usage: {stdout}"
    );
}

#[test]
fn intent_lint_accepts_tnt_path_with_paired_intent() {
    use std::io::Write as _;
    let dir = std::env::temp_dir().join(format!("ntnt_lint_pair_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let intent_path = dir.join("app.intent");
    let tnt_path = dir.join("app.tnt");
    write!(
        std::fs::File::create(&intent_path).unwrap(),
        "{}",
        CLEAN_INTENT
    )
    .unwrap();
    write!(
        std::fs::File::create(&tnt_path).unwrap(),
        "get(\"/\", fn(req) {{ \"Welcome\" }})\nlisten(8080)\n"
    )
    .unwrap();

    let tnt_str = tnt_path.to_string_lossy().to_string();
    let (stdout, _stderr, exit_code) = run_ntnt(&["intent", "lint", &tnt_str]);

    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(exit_code, 0, "should locate paired .intent: {stdout}");
    assert!(stdout.contains("app.intent"), "{stdout}");
}
