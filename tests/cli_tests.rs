//! Integration tests for NTNT CLI commands
//!
//! Tests the CLI commands: check, inspect, validate, parse, lex

use std::process::{Command, Stdio};

#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;

/// Helper to run ntnt command and capture output
fn run_ntnt(args: &[&str]) -> (String, String, i32) {
    // Prefer debug binary (matches cargo test profile), fall back to release
    // This ensures we test the freshly built binary, not a cached release build
    // Account for .exe extension on Windows
    let exe = std::env::consts::EXE_SUFFIX;
    let debug_path = format!("./target/debug/ntnt{}", exe);
    let release_path = format!("./target/release/ntnt{}", exe);

    let binary = if std::path::Path::new(&debug_path).exists() {
        debug_path
    } else if std::path::Path::new(&release_path).exists() {
        release_path
    } else {
        panic!("No ntnt binary found. Run 'cargo build' first.");
    };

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

fn project_cli_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
    command
        .env_remove("NTNT_LINT_MODE")
        .env_remove("NTNT_STRICT")
        .env("NTNT_ENV", "development")
        .env("APP_ENV", "development")
        .env("NTNT_SECRETS_PROVIDER", "env");
    command
}

fn project_cli(source: &std::path::Path, args: &[&str]) -> std::process::Output {
    project_cli_command()
        .args(args)
        .arg(source)
        .output()
        .unwrap()
}

#[test]
fn load_env_skips_invalid_assignments_without_printing_their_contents() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("main.tnt");
    std::fs::write(
        &source,
        r#"
import { get_env, load_env } from "std/env"
unwrap(load_env(".env"))
assert(unwrap(get_env("NTNT_DOTENV_TEST_BEFORE")) == "loaded-before")
assert(unwrap(get_env("NTNT_DOTENV_TEST_AFTER")) == "loaded=after")
assert(unwrap(get_env("NTNT_DOTENV_TEST_EMPTY")) == "")
assert(unwrap(get_env("NTNT_DOTENV_TEST_NUL")) == "from-host")
print("dotenv loaded")
"#,
    )
    .unwrap();

    for malformed in [
        "  =fixture-private-value",
        "fixture-private-key\0suffix=fixture-private-value",
        "NTNT_DOTENV_TEST_NUL=fixture-private-value\0suffix",
    ] {
        std::fs::write(
            root.path().join(".env"),
            format!(
                "# comment\r\n\r\nNTNT_DOTENV_TEST_BEFORE=loaded-before\r\n{malformed}\r\nNTNT_DOTENV_TEST_AFTER=loaded=after\r\nNTNT_DOTENV_TEST_EMPTY=\r\n"
            ),
        )
        .unwrap();
        let output = project_cli_command()
            .current_dir(root.path())
            .env("NTNT_DOTENV_TEST_BEFORE", "from-host")
            .env("NTNT_DOTENV_TEST_NUL", "from-host")
            .args(["run", "main.tnt"])
            .bounded_output();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{output:?}");
        assert!(
            stdout.lines().any(|line| line == "dotenv loaded"),
            "{stdout}"
        );
        assert!(
            stderr.contains("[WARN] load_env:") && stderr.contains("line 4"),
            "{stderr}"
        );
        for marker in ["fixture-private-key", "fixture-private-value"] {
            assert!(!stderr.contains(marker) && !stdout.contains(marker));
        }
    }
}

#[test]
fn lint_reports_project_manifest_errors_without_printing_manifest_contents() {
    let root = tempfile::tempdir().unwrap();
    let sub = root.path().join("nested");
    std::fs::create_dir(&sub).unwrap();
    let source = sub.join("main.tnt");
    std::fs::write(&source, "print(\"hello\")\n").unwrap();
    let manifest = root.path().join("ntnt.toml");

    let output = project_cli(&source, &["lint"]);
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["summary"]["total_files"], 1);

    // A valid ancestor still supplies the default lint policy.
    std::fs::write(&source, "fn untyped(value) { return value }\n").unwrap();
    std::fs::write(&manifest, "[lint]\nstrict = true\n").unwrap();
    let output = project_cli(&source, &["lint"]);
    assert!(!output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(json["summary"]["errors"].as_u64().unwrap() > 0);
    std::fs::write(&source, "print(\"hello\")\n").unwrap();

    std::fs::write(&manifest, "[lint]\nstrict = [fixture-private-marker").unwrap();
    for args in [&["lint"][..], &["lint", "--strict"][..]] {
        let output = project_cli(&source, args);
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("not valid TOML") && stderr.contains("ntnt.toml"),
            "{stderr}"
        );
        assert!(!stderr.contains("fixture-private-marker"), "{stderr}");
    }

    std::fs::remove_file(&manifest).unwrap();
    std::fs::create_dir(&manifest).unwrap();
    let output = project_cli(&source, &["lint"]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("could not read") && stderr.contains("ntnt.toml"),
        "{stderr}"
    );
}

#[test]
fn relative_project_paths_find_parent_manifest() {
    let root = tempfile::tempdir().unwrap();
    let sub = root.path().join("src");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(
        sub.join("main.tnt"),
        "import { get_secret } from \"std/secrets\"\nget_secret(\"NTNT_MANIFEST_TEST_ONLY\")\n",
    )
    .unwrap();
    std::fs::write(root.path().join("ntnt.toml"), "[lint\n").unwrap();

    for args in [["lint", "."], ["lint", "main.tnt"], ["run", "main.tnt"]] {
        let output = project_cli_command()
            .current_dir(&sub)
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(
            stderr.contains("not valid TOML") && stderr.contains("ntnt.toml"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn secret_lookup_distinguishes_manifest_syntax_read_and_declaration_errors() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("main.tnt");
    std::fs::write(
        &source,
        "import { get_secret } from \"std/secrets\"\nget_secret(\"NTNT_MANIFEST_TEST_ONLY\")\n",
    )
    .unwrap();
    let manifest = root.path().join("ntnt.toml");
    for (content, message) in [
        ("secrets = [fixture-private-marker", "not valid TOML"),
        (
            "secrets = false",
            "Secret declarations in ntnt.toml are invalid",
        ),
    ] {
        std::fs::write(&manifest, content).unwrap();
        let output = project_cli(&source, &["run"]);
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
        assert!(!stderr.contains("fixture-private-marker"), "{stderr}");
    }
    // Opening the entry succeeds, but reading it as text does not.
    std::fs::write(&manifest, [0xff]).unwrap();
    let output = project_cli(&source, &["run"]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("could not read") && stderr.contains("ntnt.toml"),
        "{stderr}"
    );
}

// ============================================================================
// ntnt check tests
// ============================================================================

#[test]
fn test_check_valid_file() {
    let (stdout, stderr, code) = run_ntnt(&["check", "examples/hello.tnt"]);
    assert_eq!(code, 0, "check should succeed for valid file");
    assert!(stdout.contains("No errors found") || stderr.contains("No errors found"));
}

#[test]
fn test_check_nonexistent_file() {
    let (_, _, code) = run_ntnt(&["check", "examples/nonexistent.tnt"]);
    assert_ne!(code, 0, "check should fail for nonexistent file");
}

// ============================================================================
// ntnt validate tests
// ============================================================================

#[test]
fn test_validate_valid_file() {
    let (stdout, _, code) = run_ntnt(&["validate", "examples/hello.tnt"]);
    assert_eq!(code, 0, "validate should succeed for valid file");

    // Should output JSON
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate should output valid JSON");

    assert!(json["summary"]["errors"].as_i64().unwrap() == 0);
    assert!(json["summary"]["valid"].as_i64().unwrap() == 1);
}

#[test]
fn test_validate_directory() {
    let (stdout, stderr, code) = run_ntnt(&["validate", "examples/"]);
    assert_eq!(
        code, 0,
        "validate should succeed when all files are valid.\nstderr:\n{}\nstdout:\n{}",
        stderr, stdout
    );

    // Should output JSON with multiple files
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate should output valid JSON");

    let total = json["summary"]["total"].as_i64().unwrap();
    assert!(total > 10, "Should validate multiple files");

    // Check stderr has progress indicators
    assert!(stderr.contains("✓") || stderr.contains("⚠"));
}

#[test]
fn test_validate_outputs_structured_json() {
    let (stdout, _, code) = run_ntnt(&["validate", "examples/http_server.tnt"]);

    assert_eq!(code, 0, "validate should succeed on a valid file");

    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate should output valid JSON");

    // Verify expected structure
    assert!(
        json["summary"]["errors"].is_number(),
        "summary should have errors count"
    );
    assert!(
        json["summary"]["warnings"].is_number(),
        "summary should have warnings count"
    );
    assert!(json["files"].is_array(), "should have files array");

    let files = json["files"].as_array().unwrap();
    assert!(!files.is_empty(), "should have at least one file entry");
    assert!(
        files[0]["valid"].as_bool().unwrap(),
        "http_server.tnt should be valid"
    );
}

// ============================================================================
// ntnt inspect tests
// ============================================================================

#[test]
fn test_inspect_outputs_json() {
    let (stdout, _, code) = run_ntnt(&["inspect", "examples/hello.tnt"]);
    assert_eq!(code, 0, "inspect should succeed");

    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("inspect should output valid JSON");

    assert!(json["files"].is_array());
    assert!(json["functions"].is_array());
    assert!(json["routes"].is_array());
}

#[test]
fn test_inspect_detects_functions() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/hello.tnt"]);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let functions = json["functions"].as_array().unwrap();

    // hello.tnt has greet and factorial functions
    assert!(functions.len() >= 2, "Should detect functions");

    let func_names: Vec<&str> = functions
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();

    assert!(func_names.contains(&"greet"), "Should find greet function");
    assert!(
        func_names.contains(&"factorial"),
        "Should find factorial function"
    );
}

#[test]
fn test_inspect_detects_routes() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/http_server.tnt"]);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let routes = json["routes"].as_array().unwrap();

    assert!(!routes.is_empty(), "Should detect HTTP routes");

    // Check route structure
    let first_route = &routes[0];
    assert!(first_route["method"].is_string());
    assert!(first_route["path"].is_string());
    assert!(first_route["handler"].is_string());
    assert!(first_route["line"].is_number());
}

#[test]
fn test_inspect_detects_middleware() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/website.tnt"]);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let middleware = json["middleware"].as_array().unwrap();

    assert!(!middleware.is_empty(), "Should detect middleware");
    assert_eq!(middleware[0]["handler"].as_str().unwrap(), "logger");
}

#[test]
fn test_inspect_detects_static_dirs() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/website.tnt"]);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let static_dirs = json["static"].as_array().unwrap();

    assert!(!static_dirs.is_empty(), "Should detect static directories");
    assert_eq!(static_dirs[0]["prefix"].as_str().unwrap(), "/assets");
}

#[test]
fn test_inspect_includes_line_numbers() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/hello.tnt"]);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let functions = json["functions"].as_array().unwrap();

    // All functions should have line numbers
    for func in functions {
        assert!(
            func["line"].is_number(),
            "Functions should have line numbers"
        );
        let line = func["line"].as_i64().unwrap();
        assert!(line > 0, "Line numbers should be positive");
    }
}

#[test]
fn test_inspect_detects_contracts() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/contracts.tnt"]);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let functions = json["functions"].as_array().unwrap();

    // Find the divide function which has contracts
    let divide_fn = functions
        .iter()
        .find(|f| f["name"].as_str().unwrap() == "divide")
        .expect("Should find divide function");

    let contracts = &divide_fn["contracts"];
    assert!(!contracts.is_null(), "divide should have contracts");
    assert!(!contracts["requires"].as_array().unwrap().is_empty());
}

#[test]
fn test_inspect_pretty_flag() {
    let (stdout_compact, _, _) = run_ntnt(&["inspect", "examples/hello.tnt"]);
    let (stdout_pretty, _, _) = run_ntnt(&["inspect", "examples/hello.tnt", "--pretty"]);

    // Pretty output should have newlines and indentation
    assert!(
        stdout_pretty.contains("\n  "),
        "Pretty output should be indented"
    );

    // Both should parse to the same JSON
    let json_compact: serde_json::Value = serde_json::from_str(&stdout_compact).unwrap();
    let json_pretty: serde_json::Value = serde_json::from_str(&stdout_pretty).unwrap();

    assert_eq!(json_compact["functions"], json_pretty["functions"]);
}

// ============================================================================
// ntnt parse tests
// ============================================================================

#[test]
fn test_parse_outputs_ast() {
    let (stdout, _, code) = run_ntnt(&["parse", "examples/hello.tnt"]);
    assert_eq!(code, 0, "parse should succeed");
    assert!(stdout.contains("Program") || stdout.contains("statements"));
}

#[test]
fn test_parse_json_flag() {
    let (stdout, _, code) = run_ntnt(&["parse", "examples/hello.tnt", "--json"]);
    assert_eq!(code, 0, "parse --json should succeed");

    // Should be valid JSON
    let _: serde_json::Value =
        serde_json::from_str(&stdout).expect("parse --json should output valid JSON");
}

// ============================================================================
// ntnt lex tests
// ============================================================================

#[test]
fn test_lex_outputs_tokens() {
    let (stdout, _, code) = run_ntnt(&["lex", "examples/hello.tnt"]);
    assert_eq!(code, 0, "lex should succeed");
    assert!(stdout.contains("Token"), "Should output tokens");
}

// ============================================================================
// Error handling tests
// ============================================================================

#[test]
fn test_validate_exits_nonzero_on_syntax_error() {
    use std::fs;
    use std::io::Write;

    // Create a file with a syntax error in temp directory
    let temp_dir = std::env::temp_dir();
    let test_file = temp_dir.join("ntnt_test_invalid.tnt");
    let mut file = fs::File::create(&test_file).unwrap();
    writeln!(file, "fn broken(").unwrap();

    let test_path = test_file.to_str().unwrap();
    let (stdout, _, code) = run_ntnt(&["validate", test_path]);

    // Clean up
    fs::remove_file(&test_file).ok();

    assert_ne!(
        code, 0,
        "validate should exit with error code on syntax error"
    );

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(json["summary"]["errors"].as_i64().unwrap() > 0);
}

#[test]
fn test_inspect_handles_invalid_file_gracefully() {
    use std::fs;
    use std::io::Write;

    // Create a file with a syntax error in temp directory
    let temp_dir = std::env::temp_dir();
    let test_file = temp_dir.join("ntnt_test_invalid2.tnt");
    let mut file = fs::File::create(&test_file).unwrap();
    writeln!(file, "fn broken(").unwrap();

    let test_path = test_file.to_str().unwrap();
    let (stdout, stderr, code) = run_ntnt(&["inspect", test_path]);

    // Clean up
    fs::remove_file(&test_file).ok();

    // Should still output JSON (with empty arrays) and warn
    assert_eq!(code, 0, "inspect should succeed even with parse errors");
    assert!(stderr.contains("Warning") || stderr.contains("Failed"));

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(json["functions"].as_array().unwrap().is_empty());
}

// ============================================================================
// File-based routing detection tests
// ============================================================================

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "File-based routing detection has Windows path issues"
)]
fn test_inspect_detects_file_based_routes() {
    let (stdout, _, code) = run_ntnt(&["inspect", "examples/myapp"]);
    assert_eq!(code, 0);

    let json: serde_json::Value = serde_json::from_str(&stdout).expect("Should output valid JSON");

    let routes = json["routes"].as_array().expect("Should have routes array");

    // Should detect all file-based routes
    assert!(
        routes.len() >= 6,
        "Should detect at least 6 routes, found {}",
        routes.len()
    );

    // Check for specific routes
    let route_paths: Vec<&str> = routes.iter().filter_map(|r| r["path"].as_str()).collect();

    assert!(route_paths.contains(&"/"), "Should detect root route");
    assert!(
        route_paths.contains(&"/about"),
        "Should detect /about route"
    );
    assert!(
        route_paths.contains(&"/api/status"),
        "Should detect /api/status route"
    );
    assert!(
        route_paths.contains(&"/api/users"),
        "Should detect /api/users route"
    );
    assert!(
        route_paths
            .iter()
            .any(|p| p.contains("/api/users/") && p.contains("id")),
        "Should detect /api/users/{{id}} route"
    );
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "File-based routing detection has Windows path issues"
)]
fn test_inspect_file_based_routes_have_correct_methods() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/myapp"]);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();

    let routes = json["routes"].as_array().unwrap();

    // Find routes for /api/users/{id} - should have GET, PUT, DELETE
    let user_routes: Vec<&serde_json::Value> = routes
        .iter()
        .filter(|r| {
            r["path"]
                .as_str()
                .map(|p| p.contains("/api/users/") && p.contains("id"))
                .unwrap_or(false)
        })
        .collect();

    let methods: Vec<&str> = user_routes
        .iter()
        .filter_map(|r| r["method"].as_str())
        .collect();

    assert!(methods.contains(&"GET"), "Should have GET method");
    assert!(methods.contains(&"PUT"), "Should have PUT method");
    assert!(methods.contains(&"DELETE"), "Should have DELETE method");
}

#[test]
fn test_inspect_file_based_routes_marked_correctly() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/myapp"]);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();

    let routes = json["routes"].as_array().unwrap();

    // All routes in myapp should be marked as "file-based"
    for route in routes {
        assert_eq!(
            route["routing"].as_str(),
            Some("file-based"),
            "Route {} should be marked as file-based",
            route["path"]
        );
    }
}

#[test]
fn test_inspect_file_based_routes_have_line_numbers() {
    let (stdout, _, _) = run_ntnt(&["inspect", "examples/myapp"]);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();

    let routes = json["routes"].as_array().unwrap();

    for route in routes {
        assert!(
            route["line"].is_number(),
            "Route {} should have a line number",
            route["path"]
        );
    }
}

// ============================================================================
// Route pattern auto-detection tests (inspect)
// ============================================================================

#[test]
fn test_inspect_detects_auto_detected_route_params() {
    use std::fs;
    use std::io::Write;

    // Create a file with routes using regular strings (no raw strings)
    let temp_dir = std::env::temp_dir();
    let test_file = temp_dir.join("ntnt_test_route_autodetect.tnt");
    let mut file = fs::File::create(&test_file).unwrap();
    writeln!(
        file,
        r#"import {{ json }} from "std/http/server"
fn get_user(req) {{ return json(map {{ "ok": true }}) }}
fn list_items(req) {{ return json(map {{ "ok": true }}) }}

get("/users/{{id}}", get_user)
post("/api/{{category}}/items/{{id}}", list_items)
get("/", get_user)
listen(8080)"#
    )
    .unwrap();

    let test_path = test_file.to_str().unwrap();
    let (stdout, _, code) = run_ntnt(&["inspect", test_path]);

    // Clean up
    fs::remove_file(&test_file).ok();

    assert_eq!(code, 0, "inspect should succeed");

    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("inspect should output valid JSON");
    let routes = json["routes"].as_array().expect("Should have routes array");

    // Should detect all 3 routes including those with auto-detected params
    assert!(
        routes.len() >= 3,
        "Should detect at least 3 routes, found {}",
        routes.len()
    );

    let route_paths: Vec<&str> = routes.iter().filter_map(|r| r["path"].as_str()).collect();

    assert!(
        route_paths.contains(&"/users/{id}"),
        "Should detect /users/{{id}} route from regular string. Found: {:?}",
        route_paths
    );
    assert!(
        route_paths.contains(&"/api/{category}/items/{id}"),
        "Should detect /api/{{category}}/items/{{id}} route. Found: {:?}",
        route_paths
    );
    assert!(route_paths.contains(&"/"), "Should detect / route");
}

// =========================================================================
// ntnt learn tests
// =========================================================================

#[test]
fn test_learn_stdout_outputs_rules() {
    let (stdout, _, exit_code) = run_ntnt(&["learn"]);
    assert_eq!(exit_code, 0, "ntnt learn should exit 0");
    assert!(
        stdout.contains("Critical Syntax Rules"),
        "Should contain critical rules header"
    );
    assert!(stdout.contains("#{"), "Should mention interpolation syntax");
}

#[test]
fn test_learn_unknown_platform_exits_nonzero() {
    let (_, stderr, exit_code) = run_ntnt(&["learn", "nonexistent"]);
    assert_ne!(exit_code, 0, "Unknown platform should exit non-zero");
    assert!(
        stderr.contains("Unknown platform"),
        "Should report unknown platform"
    );
}

#[test]
fn test_learn_check_no_files() {
    // Run in a temp dir with no learn files — should exit 0 (nothing to check)
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_1", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["learn", "--check"])
        .current_dir(&dir_path)
        .output()
        .expect("Failed to run ntnt learn --check");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code().unwrap(), 0);
    assert!(
        stdout.contains("No ntnt learn files found"),
        "Should report no files found"
    );
}

#[test]
fn test_learn_claude_code_creates_files() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_2", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["learn", "claude-code"])
        .current_dir(&dir_path)
        .output()
        .expect("Failed to run ntnt learn claude-code");
    assert_eq!(output.status.code().unwrap(), 0);
    assert!(
        &dir_path.join(".claude/CLAUDE.md").exists(),
        "Should create .claude/CLAUDE.md"
    );
    assert!(
        &dir_path.join(".claude/rules/ntnt.md").exists(),
        "Should create .claude/rules/ntnt.md"
    );

    // Verify content
    let claude_md = std::fs::read_to_string(dir_path.join(".claude/CLAUDE.md")).unwrap();
    assert!(
        claude_md.contains("Generated by ntnt v"),
        "Should have version header"
    );
    assert!(
        claude_md.contains("Critical Syntax Rules"),
        "Should have rules content"
    );
}

#[test]
fn test_learn_check_detects_stale_legacy_cursorrules() {
    let dir_path =
        std::env::temp_dir().join(format!("ntnt_test_{}_legacy_check", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let exe = find_ntnt_binary();

    std::fs::write(
        dir_path.join(".cursorrules"),
        "# Generated by ntnt v0.0.1 — do not edit manually\nold cursor rules",
    )
    .unwrap();

    let output = Command::new(&exe)
        .args(["learn", "--check"])
        .current_dir(&dir_path)
        .output()
        .expect("Failed to run ntnt learn --check");

    assert_eq!(
        output.status.code().unwrap(),
        1,
        "Stale legacy .cursorrules should exit 1"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(".cursorrules (legacy cursor)"),
        "Should mention legacy cursor file"
    );
    assert!(
        stdout.contains("stale"),
        "Should report stale legacy cursor file"
    );
}

#[test]
fn test_learn_check_detects_stale() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_3", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let exe = find_ntnt_binary();

    // Create a stale file with an old version
    let claude_dir = &dir_path.join(".claude");
    std::fs::create_dir_all(claude_dir).unwrap();
    std::fs::write(
        claude_dir.join("CLAUDE.md"),
        "# Generated by ntnt v0.0.1 — do not edit manually\nold content",
    )
    .unwrap();

    let output = Command::new(&exe)
        .args(["learn", "--check"])
        .current_dir(&dir_path)
        .output()
        .expect("Failed to run ntnt learn --check");
    assert_eq!(
        output.status.code().unwrap(),
        1,
        "Stale files should exit 1"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("stale"), "Should report stale file");
}

#[test]
fn test_learn_update_migrates_managed_legacy_cursorrules() {
    let dir_path =
        std::env::temp_dir().join(format!("ntnt_test_{}_legacy_cursor", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let exe = find_ntnt_binary();

    std::fs::write(
        dir_path.join(".cursorrules"),
        "# Generated by ntnt v0.0.1 — do not edit manually\nold cursor rules",
    )
    .unwrap();

    let output = Command::new(&exe)
        .args(["learn", "--update"])
        .current_dir(&dir_path)
        .output()
        .expect("Failed to run ntnt learn --update");

    assert_eq!(
        output.status.code().unwrap(),
        0,
        "learn --update should succeed"
    );
    assert!(
        dir_path.join(".cursor/rules/ntnt-primer.mdc").exists(),
        "Should create the Cursor primer file"
    );
    assert!(
        dir_path.join(".cursor/rules/ntnt-reference.mdc").exists(),
        "Should create the Cursor reference file"
    );
    assert!(
        !dir_path.join(".cursorrules").exists(),
        "Managed legacy .cursorrules should be removed after migration"
    );
}

#[test]
fn test_learn_cursor_preserves_user_managed_legacy_cursorrules() {
    let dir_path =
        std::env::temp_dir().join(format!("ntnt_test_{}_user_cursor", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let exe = find_ntnt_binary();

    std::fs::write(
        dir_path.join(".cursorrules"),
        "# user-managed cursor rules\nkeep me",
    )
    .unwrap();

    let output = Command::new(&exe)
        .args(["learn", "cursor"])
        .current_dir(&dir_path)
        .output()
        .expect("Failed to run ntnt learn cursor");

    assert_eq!(
        output.status.code().unwrap(),
        0,
        "learn cursor should succeed"
    );
    assert!(
        dir_path.join(".cursorrules").exists(),
        "User-managed legacy .cursorrules should not be deleted"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("skipping removal"),
        "Should explain why the legacy file was preserved"
    );
}

// =========================================================================
// ntnt migrate tests
// =========================================================================

#[test]
fn test_migrate_dry_run_no_writes() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_4", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    let original = r#"let x = "Hello {name}""#;
    std::fs::write(test_file, original).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap(), "--dry-run"])
        .output()
        .expect("Failed to run ntnt migrate --dry-run");
    assert_eq!(output.status.code().unwrap(), 0);

    // File should NOT be modified
    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(after, original, "Dry run should not modify files");
}

#[test]
fn test_migrate_applies_changes() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_5", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"let x = "Hello {name}""#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"let x = "Hello #{name}""#,
        "Should migrate old interpolation to new"
    );
}

#[test]
fn test_migrate_preserves_route_params() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_6", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"get("/users/{id}", handler)"#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"get("/users/{id}", handler)"#,
        "Route params should not be migrated"
    );
}

#[test]
fn test_migrate_skips_template_strings() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_7", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"let x = """hello {{name}}""""#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"let x = """hello {{name}}""""#,
        "Template strings should not be modified"
    );
}

#[test]
fn test_migrate_already_migrated_idempotent() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_8", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    let content = r#"let x = "Hello #{name}""#;
    std::fs::write(test_file, content).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(after, content, "Already-migrated files should be untouched");
}

#[test]
fn test_migrate_redirect_urls_are_migrated() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_9", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"let url = "/project/{slug}/""#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"let url = "/project/#{slug}/""#,
        "Redirect URLs should have interpolation migrated"
    );
}

#[test]
fn test_migrate_api_urls_are_migrated() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_10", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"let url = "https://{domain}/health""#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"let url = "https://#{domain}/health""#,
        "API URLs with interpolation should be migrated"
    );
}

#[test]
fn test_migrate_file_paths_are_migrated() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_11", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"let path = "projects/{slug}/{path}/file""#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"let path = "projects/#{slug}/#{path}/file""#,
        "File path interpolation should be migrated"
    );
}

#[test]
fn test_migrate_route_params_in_post() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_12", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"post("/api/domains/{slug}/add", handler)"#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"post("/api/domains/{slug}/add", handler)"#,
        "Route params in post() should not be migrated"
    );
}

#[test]
fn test_migrate_route_params_with_multiple_params() {
    let dir_path = std::env::temp_dir().join(format!("ntnt_test_{}_13", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let test_file = &dir_path.join("test.tnt");
    std::fs::write(test_file, r#"get("/project/{slug}/{path}/", handler)"#).unwrap();

    let exe = find_ntnt_binary();
    let output = Command::new(&exe)
        .args(["migrate", test_file.to_str().unwrap()])
        .output()
        .expect("Failed to run ntnt migrate");
    assert_eq!(output.status.code().unwrap(), 0);

    let after = std::fs::read_to_string(test_file).unwrap();
    assert_eq!(
        after, r#"get("/project/{slug}/{path}/", handler)"#,
        "Multiple route params in get() should not be migrated"
    );
}

/// Helper to find the ntnt binary (works from any current_dir)
fn find_ntnt_binary() -> String {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let exe = std::env::consts::EXE_SUFFIX;
    let debug_path = format!("{}/target/debug/ntnt{}", manifest_dir, exe);
    let release_path = format!("{}/target/release/ntnt{}", manifest_dir, exe);
    let dev_release_path = format!("{}/target/dev-release/ntnt{}", manifest_dir, exe);
    if std::path::Path::new(&debug_path).exists() {
        debug_path
    } else if std::path::Path::new(&dev_release_path).exists() {
        dev_release_path
    } else if std::path::Path::new(&release_path).exists() {
        release_path
    } else {
        panic!("No ntnt binary found in {}/target/", manifest_dir);
    }
}

// ===========================================================================
// Worker pool CLI (DD-057 Phase 1 gaps)
// ===========================================================================

#[test]
fn run_help_documents_workers_flag() {
    let binary = find_ntnt_binary();
    let output = std::process::Command::new(binary)
        .args(["run", "--help"])
        .output()
        .expect("run ntnt");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--workers"),
        "run --help should document --workers: {stdout}"
    );
}

#[test]
fn workers_flag_reaches_server_banner() {
    use std::io::Read as _;

    let dir = std::env::temp_dir().join(format!("ntnt_workers_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let server = dir.join("srv.tnt");
    std::fs::write(&server, "get(\"/\", fn(req) { \"ok\" })\nlisten(8391)\n").unwrap();

    let binary = find_ntnt_binary();
    let mut child = std::process::Command::new(binary)
        .args(["run", "--workers", "3", server.to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn server");

    // Poll the banner for the worker count
    let mut stdout = child.stdout.take().unwrap();
    let mut collected = String::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut buf = [0u8; 1024];
    let found = loop {
        if std::time::Instant::now() > deadline {
            break false;
        }
        match stdout.read(&mut buf) {
            Ok(0) => break collected.contains("Workers: 3"),
            Ok(n) => {
                collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                if collected.contains("Workers: 3") {
                    break true;
                }
            }
            Err(_) => break false,
        }
    };

    let _ = child.kill();
    let _ = child.wait();
    std::fs::remove_dir_all(&dir).ok();

    assert!(found, "banner should show Workers: 3, got: {collected}");
}

// ===========================================================================
// Strict verification contexts (DD-063 Rec 7)
// ===========================================================================

#[test]
fn ntnt_test_defaults_to_strict_type_mode() {
    use std::io::Write as _;
    let dir = std::env::temp_dir().join(format!("ntnt_strict_verify_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let server = dir.join("srv.tnt");
    write!(
        std::fs::File::create(&server).unwrap(),
        "import {{ json }} from \"std/http/server\"\nget(\"/risky\", fn(req) {{\n    let arr = [1, 2]\n    return json(map {{ \"third\": arr[10] }})\n}})\nlisten(8080)\n"
    )
    .unwrap();

    let binary = find_ntnt_binary();

    // Default: verification is strict — OOB in the handler fails the request
    let out = std::process::Command::new(&binary)
        .args(["test", server.to_str().unwrap(), "--get", "/risky"])
        .env_remove("NTNT_TYPE_MODE")
        .output()
        .expect("run ntnt test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("0 passed, 1 failed"),
        "default verification should be strict: {stdout}"
    );

    // Explicit NTNT_TYPE_MODE=warn wins over the verification default
    let out = std::process::Command::new(&binary)
        .args(["test", server.to_str().unwrap(), "--get", "/risky"])
        .env("NTNT_TYPE_MODE", "warn")
        .output()
        .expect("run ntnt test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("1 passed, 0 failed"),
        "explicit NTNT_TYPE_MODE must win: {stdout}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

// ===========================================================================
// enable_auth call forms through the real server-action dispatch (#223)
// ===========================================================================

#[test]
fn enable_auth_call_forms_start_a_server_through_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let binary = find_ntnt_binary();
    let run = |label: &str, args: &str| {
        let server = dir.path().join(format!("{label}.tnt"));
        std::fs::write(
            &server,
            format!(
                "import {{ enable_auth }} from \"std/auth\"\nimport {{ text }} from \"std/http/server\"\nenable_auth({args})\nget(\"/\", fn(req) {{ return text(\"home\") }})\nlisten(8080)\n"
            ),
        )
        .unwrap();
        // A fresh OS-assigned port per run: parallel `ntnt test` runs from
        // other tests must not collide on the default port.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
            .to_string();
        let out = std::process::Command::new(&binary)
            .args([
                "test",
                server.to_str().unwrap(),
                "--port",
                &port,
                "--get",
                "/",
                "--get",
                "/auth",
            ])
            // A controlled environment: an inherited NTNT_ENV=production
            // rejects the preset's default session secret.
            .env("NTNT_ENV", "development")
            .output()
            .expect("run ntnt test");
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };

    // Each form must reach the server action, initialize the session store,
    // and register the built-in /auth route alongside the app route.
    for (label, args) in [
        (
            "local_options",
            r#"[], map { "session_secret": "s", "session_store": "memory", "cookie_same_site": "strict" }"#,
        ),
        ("preset", r#"[], "admin""#),
        (
            "preset_overrides",
            r#"[], "admin", map { "session_secret": "s", "session_store": "memory", "cookie_http_only": true }"#,
        ),
        (
            "providers_map",
            r#"map { "providers": [], "session_secret": "s", "session_store": "memory" }"#,
        ),
    ] {
        let output = run(label, args);
        assert!(
            output.contains("2 requests, 2 passed, 0 failed"),
            "{label}: {output}"
        );
    }

    // Undocumented keys still fail before any server starts...
    let output = run("login_url", r#"[], map { "login_url": "/login" }"#);
    assert!(output.contains("0 passed, 2 failed"), "login_url: {output}");
    // ...and for the right reason. `ntnt test` does not surface startup
    // diagnostics, so run the same file directly to see the error.
    let rejected = std::process::Command::new(&binary)
        .args(["run", dir.path().join("login_url.tnt").to_str().unwrap()])
        .env("NTNT_ENV", "development")
        .output()
        .expect("run ntnt run");
    let rejected = format!(
        "{}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(
        rejected.contains("unknown option \"login_url\""),
        "login_url: {rejected}"
    );
}

// ===========================================================================
// Built-in auth routes in server mode follow std/auth's manifest (#258)
// ===========================================================================

#[test]
fn server_mode_auth_routes_follow_manifest_and_route_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let binary = find_ntnt_binary();
    let run = |label: &str, options: &str, paths: &[&str]| -> Vec<String> {
        let server = dir.path().join(format!("{label}.tnt"));
        std::fs::write(
            &server,
            format!(
                "import {{ enable_auth, oauth }} from \"std/auth\"\nimport {{ text }} from \"std/http/server\"\nlet gh = oauth(\"github\", \"client-id\", \"client-secret\")\nenable_auth([gh], map {{ \"session_secret\": \"s\", \"session_store\": \"memory\"{options} }})\nget(\"/\", fn(req) {{ return text(\"home\") }})\nlisten(8080)\n"
            ),
        )
        .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
            .to_string();
        let mut args = vec!["test", server.to_str().unwrap(), "--port", &port];
        for path in paths {
            args.push("--get");
            args.push(path);
        }
        let out = std::process::Command::new(&binary)
            .args(&args)
            .env("NTNT_ENV", "development")
            .output()
            .expect("run ntnt test");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let statuses: Vec<String> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("[RESPONSE] "))
            .map(|rest| rest.split_whitespace().next().unwrap_or("").to_string())
            .collect();
        assert_eq!(statuses.len(), paths.len(), "{label}: {stdout}");
        statuses
    };

    // Default prefix: health is a fixed route, not a provider, and the OAuth
    // callback path that auth_start sends to the provider reaches the callback
    // handler (an invalid state redirects to failure_url instead of 404).
    let statuses = run(
        "default_prefix",
        "",
        &[
            "/auth",
            "/auth/health",
            "/auth/github/callback?code=c&state=bogus",
            "/auth/logout",
            "/auth/nosuchprovider",
        ],
    );
    // With a single provider, the index redirects straight to it (302).
    // GET logout and unknown providers are missing pages (404), not 500s.
    assert_eq!(statuses, ["302", "200", "302", "404", "404"]);

    // Custom prefix: routes move; the old /auth paths are not registered.
    let statuses = run(
        "custom_prefix",
        r#", "route_prefix": "/account""#,
        &[
            "/account",
            "/account/health",
            "/account/github/callback?code=c&state=bogus",
            "/auth",
            "/auth/health",
        ],
    );
    assert_eq!(statuses, ["302", "200", "302", "404", "404"]);
}

#[test]
fn provider_named_health_starts_oauth_instead_of_health_route() {
    let dir = tempfile::tempdir().unwrap();
    let server = dir.path().join("health_provider.tnt");
    std::fs::write(
        &server,
        "import { enable_auth, oauth } from \"std/auth\"\nimport { text } from \"std/http/server\"\nlet p = oauth(\"health\", map { \"client_id\": \"c\", \"client_secret\": \"s\", \"authorize_url\": \"https://example.com/a\", \"token_url\": \"https://example.com/t\" })\nenable_auth([p], map { \"session_secret\": \"s\", \"session_store\": \"memory\" })\nget(\"/\", fn(req) { return text(\"home\") })\nlisten(8080)\n",
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let out = std::process::Command::new(find_ntnt_binary())
        .args([
            "test",
            server.to_str().unwrap(),
            "--port",
            &port,
            "--get",
            "/auth/health",
        ])
        .env("NTNT_ENV", "development")
        .output()
        .expect("run ntnt test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    // OAuth start redirects to the provider (302); the health route would be 200.
    assert!(stdout.contains("[RESPONSE] 302"), "{stdout}");
}

/// Run ntnt with a hard deadline. Output goes to files so a full pipe cannot
/// block the child. On expiry the child is killed and reaped, and the test
/// fails with what it printed instead of hanging the suite.
fn run_ntnt_with_deadline(args: &[&str], limit: std::time::Duration) -> (String, String, i32) {
    let dir = tempfile::tempdir().unwrap();
    let stdout_path = dir.path().join("stdout");
    let stderr_path = dir.path().join("stderr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::fs::File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()))
        .spawn()
        .expect("Failed to execute ntnt");
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            // Already exited between try_wait and kill is fine: wait reaps either way.
            let _ = child.kill();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let stdout = std::fs::read_to_string(&stdout_path).unwrap();
    let stderr = std::fs::read_to_string(&stderr_path).unwrap();
    let Some(status) = status else {
        panic!("ntnt {args:?} did not exit within {limit:?}\nstdout:\n{stdout}\nstderr:\n{stderr}");
    };
    (stdout, stderr, status.code().unwrap_or(-1))
}

/// #245: an empty test selection is never success. `ntnt test` with no
/// requests must fail rather than report a zero-request pass.
#[test]
fn ntnt_test_without_requests_is_not_success() {
    let dir = tempfile::tempdir().unwrap();
    let server = dir.path().join("server.tnt");
    std::fs::write(&server, "get(\"/\", fn(req) { return text(\"ok\") })\n").unwrap();
    let (stdout, stderr, code) = run_ntnt_with_deadline(
        &["test", server.to_str().unwrap()],
        std::time::Duration::from_secs(60),
    );
    assert_ne!(code, 0, "zero requests must not pass: {stdout}");
    assert!(stderr.contains("No requests specified"), "{stderr}");
    assert!(!stdout.contains("passed"), "{stdout}");
}
