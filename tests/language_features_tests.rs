//! Integration tests for NTNT language features
//!
//! Tests new language features including:
//! - Map iteration functions (keys, values, entries, has_key)
//! - Nested map inference
//! - CSV parsing

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::mpsc;

#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::os::unix::net::UnixListener;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn capture_http_request(listener: TcpListener) -> std::thread::JoinHandle<Option<String>> {
    listener
        .set_nonblocking(true)
        .expect("set HTTP capture nonblocking");
    std::thread::spawn(move || {
        for _ in 0..300 {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut request = Vec::new();
                    stream
                        .set_nonblocking(false)
                        .expect("set HTTP capture blocking");
                    stream
                        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                        .expect("request read timeout");
                    let mut chunk = [0_u8; 1024];
                    loop {
                        let read = stream.read(&mut chunk).expect("read local request");
                        if read == 0 {
                            break;
                        }
                        request.extend_from_slice(&chunk[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .expect("write local response");
                    return Some(String::from_utf8_lossy(&request).to_string());
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("HTTP capture accept failed: {error}"),
            }
        }
        None
    })
}

#[cfg(unix)]
fn serve_secret_agent_once(
    secret_value: &'static str,
) -> (std::path::PathBuf, std::thread::JoinHandle<()>) {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let directory = std::path::PathBuf::from("/tmp")
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join(format!("ntnt-sa-{}-{counter}", std::process::id()));
    fs::create_dir_all(&directory).expect("create socket fixture directory");
    let path = directory.join("agent.sock");
    let listener = UnixListener::bind(&path).expect("bind secret agent fixture");
    let (ready_tx, ready_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        ready_tx
            .send(())
            .expect("announce secret fixture readiness");
        let (mut stream, _) = listener.accept().expect("accept secret lookup");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .expect("set fixture read timeout");
        stream
            .set_write_timeout(Some(std::time::Duration::from_secs(2)))
            .expect("set fixture write timeout");
        let mut request = String::new();
        BufReader::new(&stream)
            .read_line(&mut request)
            .expect("read secret lookup");
        let request: serde_json::Value =
            serde_json::from_str(request.trim_end()).expect("valid secret lookup JSON");
        assert_eq!(request["protocol"], 1);
        assert!(request["request_id"].as_u64().is_some());
        assert_eq!(request["op"], "get");
        assert_eq!(request["name"], "PRODUCTION_SOCKET_SECRET");
        assert_eq!(request["scope"], "deployment-a");
        assert_eq!(request.as_object().expect("request object").len(), 5);

        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "protocol": 1,
                "request_id": request["request_id"],
                "status": "found",
                "scope": "deployment-a",
                "value": secret_value,
            })
        )
        .expect("write secret response");
    });
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("secret fixture became ready");
    (path, server)
}

/// Generate a unique test file path
fn unique_test_file(prefix: &str) -> String {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let thread_id = format!("{:?}", std::thread::current().id());
    let temp_dir = std::env::temp_dir();
    temp_dir
        .join(format!(
            "ntnt_{}_{}_{}_{}.tnt",
            prefix,
            std::process::id(),
            thread_id.replace(|c: char| !c.is_alphanumeric(), "_"),
            counter
        ))
        .to_string_lossy()
        .to_string()
}

/// Generate a unique test directory path
fn unique_test_dir(prefix: &str) -> std::path::PathBuf {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let thread_id = format!("{:?}", std::thread::current().id());
    let temp_dir = std::env::temp_dir();
    temp_dir.join(format!(
        "ntnt_{}_{}_{}_{}",
        prefix,
        std::process::id(),
        thread_id.replace(|c: char| !c.is_alphanumeric(), "_"),
        counter
    ))
}

fn write_test_file(path: &std::path::Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("Failed to create parent directory");
    }
    let mut file = fs::File::create(path).expect("Failed to create test file");
    writeln!(file, "{}", contents).expect("Failed to write test file");
}

fn run_ntnt_file(path: &std::path::Path, env_vars: &[(&str, &str)]) -> (String, String, i32) {
    let exe = std::env::consts::EXE_SUFFIX;
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let debug_path = manifest.join(format!("target/debug/ntnt{}", exe));
    let release_path = manifest.join(format!("target/release/ntnt{}", exe));

    let binary = if debug_path.exists() {
        debug_path
    } else if release_path.exists() {
        release_path
    } else {
        panic!("No ntnt binary found. Run 'cargo build' first.");
    };

    let mut cmd = Command::new(binary);
    cmd.arg("run")
        .arg(path)
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    for (k, v) in env_vars {
        cmd.env(k, v);
    }

    let output = cmd.output().expect("Failed to execute ntnt");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    (stdout, stderr, exit_code)
}

#[test]
fn test_std_env_dotenv_remains_available_in_production_when_secrets_are_unused() {
    let project = unique_test_dir("dotenv_compat");
    fs::create_dir_all(&project).expect("create dotenv compatibility project");
    let dotenv = project.join(".env");
    let source = project.join("main.tnt");
    let variable = format!(
        "NTNT_DOTENV_COMPAT_{}_{}",
        std::process::id(),
        TEST_COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    fs::write(&dotenv, format!("{variable}=still-works\n")).expect("write .env fixture");
    let dotenv_path = dotenv.to_string_lossy().replace('\\', "\\\\");
    write_test_file(
        &source,
        &format!(
            r#"import {{ get_env, load_env }} from "std/env"
import {{ get_secret }} from "std/secrets"

let loaded = load_env("{dotenv_path}")
print(is_ok(loaded))
print(get_env("{variable}") ?? "missing")
"#,
        ),
    );

    let (stdout, stderr, exit) = run_ntnt_file(
        &source,
        &[
            ("NTNT_ENV", "production"),
            ("APP_ENV", "production"),
            ("NTNT_SECRETS_PROVIDER", "not-a-provider"),
        ],
    );

    assert_eq!(exit, 0, "stderr={stderr}\nstdout={stdout}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        ["true", "still-works"],
        "std/env .env loading changed under production mode"
    );
    fs::remove_dir_all(project).ok();
}

/// Helper to run ntnt with a code string
fn run_ntnt_code(code: &str) -> (String, String, i32) {
    let test_file = unique_test_file("feature_test");

    let mut file = fs::File::create(&test_file).expect("Failed to create test file");
    writeln!(file, "{}", code).expect("Failed to write test file");
    drop(file);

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
        .args(["run", &test_file])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("Failed to execute ntnt");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    // Clean up
    fs::remove_file(&test_file).ok();

    (stdout, stderr, exit_code)
}

/// Helper to run ntnt with environment variables set
fn run_ntnt_code_with_env(code: &str, env_vars: &[(&str, &str)]) -> (String, String, i32) {
    let test_file = unique_test_file("feature_test");

    let mut file = fs::File::create(&test_file).expect("Failed to create test file");
    writeln!(file, "{}", code).expect("Failed to write test file");
    drop(file);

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

    let mut cmd = Command::new(binary);
    cmd.args(["run", &test_file])
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("Failed to execute ntnt");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    fs::remove_file(&test_file).ok();
    (stdout, stderr, exit_code)
}

/// Helper to run ntnt parse on code
fn run_ntnt_parse(code: &str) -> (String, String, i32) {
    let test_file = unique_test_file("parse_test");

    let mut file = fs::File::create(&test_file).expect("Failed to create test file");
    writeln!(file, "{}", code).expect("Failed to write test file");
    drop(file);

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
        .args(["parse", &test_file, "--json"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("Failed to execute ntnt");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    // Clean up
    fs::remove_file(&test_file).ok();

    (stdout, stderr, exit_code)
}

// ============================================================================
// Map Iteration Functions (keys, values, entries, has_key)
// ============================================================================

#[test]
fn test_keys_function() {
    let code = r#"
import { keys } from "std/collections"
let data = map { "a": 1, "b": 2, "c": 3 }
let k = keys(data)
print(len(k))
for key in k {
    print(key)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "keys() should work");
    assert!(stdout.contains("3"), "Should have 3 keys");
    assert!(stdout.contains("a"), "Should contain key 'a'");
    assert!(stdout.contains("b"), "Should contain key 'b'");
    assert!(stdout.contains("c"), "Should contain key 'c'");
}

#[test]
fn test_values_function() {
    let code = r#"
import { values } from "std/collections"
let data = map { "x": 10, "y": 20, "z": 30 }
let v = values(data)
print(len(v))
let mut sum = 0
for val in v {
    sum = sum + val
}
print(sum)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "values() should work");
    assert!(stdout.contains("3"), "Should have 3 values");
    assert!(stdout.contains("60"), "Sum should be 60");
}

#[test]
fn test_entries_function() {
    // entries() now returns [{key, value}] maps so callers can use entry["key"] / entry["value"]
    let code = r##"
import { entries } from "std/collections"
let data = map { "name": "Alice", "age": 30 }
let e = entries(data)
print(len(e))
for entry in e {
    print("#{entry["key"]}: #{entry["value"]}")
}
"##;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "entries() should work");
    assert!(stdout.contains("2"), "Should have 2 entries");
    assert!(
        stdout.contains("name: Alice") || stdout.contains("age: 30"),
        "Should contain entry data"
    );
}

#[test]
fn test_has_key_function() {
    let code = r#"
import { has_key } from "std/collections"
let data = map { "present": 1, "also_here": 2 }
print(has_key(data, "present"))
print(has_key(data, "missing"))
print(has_key(data, "also_here"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "has_key() should work");

    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines.len(), 3, "Should have 3 output lines");
    assert_eq!(lines[0], "true", "has_key for 'present' should be true");
    assert_eq!(lines[1], "false", "has_key for 'missing' should be false");
    assert_eq!(lines[2], "true", "has_key for 'also_here' should be true");
}

#[test]
fn test_keys_empty_map() {
    let code = r#"
import { keys } from "std/collections"
let empty = map {}
print(len(keys(empty)))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "keys() on empty map should work");
    assert!(stdout.contains("0"), "Empty map should have 0 keys");
}

#[test]
fn test_has_key_empty_map() {
    let code = r#"
import { has_key } from "std/collections"
let empty = map {}
print(has_key(empty, "anything"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "has_key() on empty map should work");
    assert!(
        stdout.contains("false"),
        "Empty map should not have any key"
    );
}

#[test]
fn test_iterate_over_keys() {
    let code = r#"
import { keys } from "std/collections"
let scores = map { "alice": 100, "bob": 85, "charlie": 92 }
let mut total = 0
for name in keys(scores) {
    total = total + scores[name]
}
print(total)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Iterating over keys should work");
    assert!(stdout.contains("277"), "Total should be 277");
}

// ============================================================================
// Nested Map Inference
// ============================================================================

#[test]
fn test_nested_map_inference_basic() {
    let code = r#"
let data = map {
    "user": { "name": "Alice", "age": 30 }
}
print(data["user"]["name"])
print(data["user"]["age"])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Nested map inference should work");
    assert!(stdout.contains("Alice"), "Should access nested name");
    assert!(stdout.contains("30"), "Should access nested age");
}

#[test]
fn test_nested_map_inference_deep() {
    let code = r#"
let config = map {
    "level1": {
        "level2": {
            "level3": { "value": 42 }
        }
    }
}
print(config["level1"]["level2"]["level3"]["value"])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Deep nested map inference should work");
    assert!(stdout.contains("42"), "Should access deeply nested value");
}

#[test]
fn test_nested_map_inference_mixed() {
    let code = r#"
let mixed = map {
    "explicit": map { "a": 1 },
    "inferred": { "b": 2 }
}
print(mixed["explicit"]["a"])
print(mixed["inferred"]["b"])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Mixed explicit and inferred maps should work");
    assert!(stdout.contains("1"), "Explicit map should work");
    assert!(stdout.contains("2"), "Inferred map should work");
}

#[test]
fn test_nested_map_inference_empty() {
    let code = r#"
import { keys } from "std/collections"
let data = map {
    "empty": {},
    "nested_empty": { "inner": {} }
}
print(len(keys(data["empty"])))
print(len(keys(data["nested_empty"]["inner"])))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Empty nested maps should work");

    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "0", "Empty map should have 0 keys");
    assert_eq!(lines[1], "0", "Nested empty map should have 0 keys");
}

#[test]
fn test_nested_map_with_iteration() {
    let code = r#"
import { keys, has_key } from "std/collections"
let users = map {
    "alice": { "score": 100, "level": 5 },
    "bob": { "score": 85, "level": 3 }
}

let mut total_score = 0
for name in keys(users) {
    let user = users[name]
    total_score = total_score + user["score"]
}
print(total_score)
print(has_key(users["alice"], "score"))
print(has_key(users["alice"], "missing"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Nested maps with iteration should work");
    assert!(stdout.contains("185"), "Total score should be 185");
    assert!(stdout.contains("true"), "has_key should find 'score'");
    assert!(
        stdout.contains("false"),
        "has_key should not find 'missing'"
    );
}

#[test]
fn test_block_expression_not_affected() {
    let code = r#"
let result = {
    let x = 10
    let y = 20
    x + y
}
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Block expressions should still work");
    assert!(stdout.contains("30"), "Block should evaluate to 30");
}

#[test]
fn test_nested_map_parses_correctly() {
    let code = r#"
let data = map {
    "a": { "x": 1 },
    "b": { "y": 2 }
}
"#;
    let (stdout, _, exit_code) = run_ntnt_parse(code);
    assert_eq!(exit_code, 0, "Nested map should parse");

    // The AST should contain MapLiteral nodes
    assert!(stdout.contains("MapLiteral"), "Should parse as MapLiteral");
}

// ============================================================================
// Backwards Compatibility
// ============================================================================

#[test]
fn test_explicit_nested_map_still_works() {
    let code = r#"
let old_style = map {
    "a": map { "x": 1, "y": 2 },
    "b": map { "z": 3 }
}
print(old_style["a"]["x"])
print(old_style["b"]["z"])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Explicit map syntax should still work");
    assert!(stdout.contains("1"), "Should access a.x");
    assert!(stdout.contains("3"), "Should access b.z");
}

#[test]
fn test_top_level_map_requires_keyword() {
    let code = r#"
let data = { "name": "Alice" }
print(data)
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    // This should either fail to parse or produce unexpected behavior
    // because {} at top level is a block, not a map
    assert!(
        exit_code != 0 || stderr.contains("error") || stderr.contains("Error"),
        "Top-level {{}} without map keyword should not work as a map"
    );
}

// ============================================================================
// CSV Parsing (if not already tested)
// ============================================================================

#[test]
fn test_csv_parse_basic() {
    let code = r#"
import { parse_csv } from "std/csv"
let csv_data = "name,age,city
Alice,30,NYC
Bob,25,LA"
let rows = parse_csv(csv_data)
print(len(rows))
print(rows[0][0])
print(rows[2][1])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "CSV parsing should work");
    assert!(stdout.contains("3"), "Should have 3 rows (header + 2 data)");
    assert!(stdout.contains("name"), "First cell should be 'name'");
    assert!(
        stdout.contains("25"),
        "Should access Bob's age (row 2, col 1)"
    );
}
// ============================================================================
// Truthy/Falsy Values
// ============================================================================

#[test]
fn test_truthy_numbers_including_zero() {
    let code = r#"
if 0 { print("zero-truthy") } else { print("zero-falsy") }
if 1 { print("one-truthy") }
if -1 { print("neg-truthy") }
if 0.0 { print("float-zero-truthy") } else { print("float-zero-falsy") }
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Number truthiness should work");
    assert!(stdout.contains("zero-truthy"), "0 should be truthy");
    assert!(stdout.contains("one-truthy"), "1 should be truthy");
    assert!(stdout.contains("neg-truthy"), "-1 should be truthy");
    assert!(stdout.contains("float-zero-truthy"), "0.0 should be truthy");
}

#[test]
fn test_truthy_empty_string_is_falsy() {
    let code = r#"
let empty = ""
let full = "hello"
if empty { print("empty-truthy") } else { print("empty-falsy") }
if full { print("full-truthy") }
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "String truthiness should work");
    assert!(
        stdout.contains("empty-falsy"),
        "Empty string should be falsy"
    );
    assert!(
        stdout.contains("full-truthy"),
        "Non-empty string should be truthy"
    );
}

#[test]
fn test_truthy_empty_array_is_falsy() {
    let code = r#"
let empty = []
let full = [1, 2, 3]
if empty { print("empty-truthy") } else { print("empty-falsy") }
if full { print("full-truthy") }
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Array truthiness should work");
    assert!(
        stdout.contains("empty-falsy"),
        "Empty array should be falsy"
    );
    assert!(
        stdout.contains("full-truthy"),
        "Non-empty array should be truthy"
    );
}

#[test]
fn test_truthy_empty_map_is_falsy() {
    let code = r#"
let empty = map {}
let full = map { "a": 1 }
if empty { print("empty-truthy") } else { print("empty-falsy") }
if full { print("full-truthy") }
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Map truthiness should work");
    assert!(stdout.contains("empty-falsy"), "Empty map should be falsy");
    assert!(
        stdout.contains("full-truthy"),
        "Non-empty map should be truthy"
    );
}

#[test]
fn test_truthy_none_is_falsy() {
    let code = r#"
let none_val = None
let some_val = Some(42)
if none_val { print("none-truthy") } else { print("none-falsy") }
if some_val { print("some-truthy") }
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Option truthiness should work");
    assert!(stdout.contains("none-falsy"), "None should be falsy");
    assert!(stdout.contains("some-truthy"), "Some should be truthy");
}

#[test]
fn test_truthy_in_conditionals() {
    let code = r#"
let query = "site=bear_lake"
let empty = ""

// Short-circuit with truthy check
if query && true {
    print("query-present")
}

if !empty {
    print("empty-absent")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Truthy conditionals should work");
    assert!(
        stdout.contains("query-present"),
        "Non-empty string in && should work"
    );
    assert!(
        stdout.contains("empty-absent"),
        "!empty_string should be true"
    );
}

// ==========================================================================
// Template String Tests (triple-quoted strings with {{}} interpolation)
// ==========================================================================

#[test]
fn test_template_string_basic_interpolation() {
    let code = r#"
let name = "World"
let greeting = """Hello, {{name}}!"""
print(greeting)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Template string basic interpolation should work"
    );
    assert!(
        stdout.contains("Hello, World!"),
        "Should interpolate {{name}}"
    );
}

#[test]
fn test_secret_prints_redacted_without_exposing_plaintext() {
    let code = r#"
import { require_secret } from "std/secrets"
let token = require_secret("NTNT_TEMPLATE_SECRET")
print(token)
"#;
    let (stdout, stderr, exit_code) =
        run_ntnt_code_with_env(code, &[("NTNT_TEMPLATE_SECRET", "template-secret-canary")]);
    assert_eq!(exit_code, 0, "stderr={stderr}");
    assert!(stdout.contains("[REDACTED]"), "stdout={stdout}");
    assert!(!stdout.contains("template-secret-canary"));
    assert!(!stderr.contains("template-secret-canary"));
}

#[test]
fn test_markdown_parse_blocks_exposes_exact_source_map() {
    let code = r##"
import { parse_blocks } from "std/markdown"
let blocks = parse_blocks("# Chaptér\n\nMara *paused*.")
print(blocks[0]["kind"])
print(blocks[0]["source"])
print(blocks[0]["start"])
print(blocks[0]["end"])
print(blocks[1]["text"])
"##;

    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines, ["heading", "# Chaptér", "0", "10", "Mara paused."]);
}

#[test]
fn test_http_download_accepts_request_map_and_streams_binary_response() {
    let expected = vec![b'R', b'I', b'F', b'F', 0, 255, 128, b'W', b'A', b'V', b'E'];
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind binary download fixture");
    let port = listener.local_addr().unwrap().port();
    let response_bytes = expected.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept binary download");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).expect("read download request");
            request.extend_from_slice(&buffer[..read]);
            let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        let request = String::from_utf8_lossy(&request);
        assert!(request.starts_with("POST /speech HTTP/1.1"));
        assert!(request.ends_with("{\"text\":\"Mara paused.\"}"));
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response_bytes.len()
        )
        .unwrap();
        stream.write_all(&response_bytes).unwrap();
    });

    let directory = std::env::temp_dir().join(format!(
        "ntnt-language-download-{}-{}",
        std::process::id(),
        TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let destination = directory.join("take.wav");
    let code = format!(
        r#"
import {{ download }} from "std/http"
let result = download(map {{
    "url": "http://127.0.0.1:{port}/speech",
    "method": "POST",
    "json": map {{ "text": "Mara paused." }}
}}, {}, map {{ "create_parent": true }})
match result {{
    Ok(info) => {{
        print(info["status"])
        print(info["bytes_written"])
    }},
    Err(error) => print("error:" + error)
}}
"#,
        serde_json::to_string(destination.to_string_lossy().as_ref()).unwrap()
    );

    let (stdout, stderr, exit_code) = run_ntnt_code(&code);
    server.join().expect("binary download fixture");
    assert_eq!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(stdout.lines().collect::<Vec<_>>(), ["200", "11"]);
    assert_eq!(fs::read(&destination).unwrap(), expected);
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn test_unix_socket_secret_provider_end_to_end() {
    const SECRET_CANARY: &str = "PRODUCTION_SOCKET_CANARY_DO_NOT_DISCLOSE";
    let (socket_path, server) = serve_secret_agent_once(SECRET_CANARY);
    let socket_path_text = socket_path.to_string_lossy().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind approved sink");
    let port = listener.local_addr().expect("approved sink address").port();
    let capture = capture_http_request(listener);
    let code = format!(
        r#"
import {{ fetch }} from "std/http"
import {{ require_secret }} from "std/secrets"
let token = require_secret("PRODUCTION_SOCKET_SECRET")
fetch(map {{
    "url": "http://127.0.0.1:{port}/secret-sink",
    "headers": map {{ "authorization": token }}
}})
print(token)
"#
    );

    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        &code,
        &[
            ("APP_ENV", "development"),
            ("NTNT_ENV", "staging"),
            ("NTNT_SECRETS_PROVIDER", "unix-socket"),
            ("NTNT_SECRETS_SOCKET_ENDPOINTS", &socket_path_text),
            ("NTNT_SECRETS_AUTHORIZATION_SCOPE", "deployment-a"),
            ("NTNT_SECRETS_TIMEOUT_MS", "250"),
        ],
    );

    assert_eq!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[REDACTED]"), "stdout={stdout}");
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!stderr.contains(SECRET_CANARY));
    let request = capture
        .join()
        .expect("capture approved sink")
        .expect("approved sink received request");
    assert!(
        request.contains(SECRET_CANARY),
        "approved sink did not receive socket-provided secret"
    );
    server.join().expect("secret agent fixture");
    if let Some(directory) = socket_path.parent() {
        fs::remove_dir_all(directory).ok();
    }
}

#[cfg(unix)]
#[test]
fn test_unix_socket_missing_scope_fails_before_socket_contact() {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let directory = std::path::PathBuf::from("/tmp")
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join(format!("ntnt-ms-{}-{counter}", std::process::id()));
    fs::create_dir_all(&directory).expect("create missing-scope fixture");
    let socket_path = directory.join("agent.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind missing-scope fixture");
    listener
        .set_nonblocking(true)
        .expect("set missing-scope fixture nonblocking");
    let socket_path_text = socket_path.to_string_lossy().to_string();
    let code = r#"
import { require_secret } from "std/secrets"
require_secret("PRODUCTION_SOCKET_SECRET")
"#;

    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        code,
        &[
            ("NTNT_ENV", "staging"),
            ("NTNT_SECRETS_PROVIDER", "unix-socket"),
            ("NTNT_SECRETS_SOCKET_ENDPOINTS", &socket_path_text),
        ],
    );

    assert_ne!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("configuration is invalid"),
        "stderr={stderr}"
    );
    let error = listener
        .accept()
        .expect_err("missing authorization scope must not contact socket");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    fs::remove_dir_all(directory).ok();
}

#[test]
fn test_environment_secret_provider_is_disabled_in_production() {
    let code = r#"
import { require_secret } from "std/secrets"
let token = require_secret("NTNT_PRODUCTION_SECRET")
print(token)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        code,
        &[
            ("NTNT_ENV", "production"),
            ("NTNT_SECRETS_PROVIDER", "env"),
            ("NTNT_PRODUCTION_SECRET", "production-secret-canary"),
        ],
    );
    assert_ne!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.contains("development-only"), "stderr={stderr}");
    assert!(!stdout.contains("production-secret-canary"));
    assert!(!stderr.contains("production-secret-canary"));
}

#[test]
fn test_secret_bearing_http_requires_https_outside_app_development() {
    let code = r#"
import { fetch } from "std/http"
import { require_secret } from "std/secrets"
let token = require_secret("NTNT_HTTP_TRANSPORT_SECRET")
fetch(map {
    "url": "http://127.0.0.1:9/private",
    "headers": map { "authorization": token }
})
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        code,
        &[
            ("APP_ENV", "production"),
            ("NTNT_HTTP_TRANSPORT_SECRET", "http-transport-secret-canary"),
        ],
    );

    assert_ne!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.contains("require HTTPS"), "stderr={stderr}");
    assert!(!stdout.contains("http-transport-secret-canary"));
    assert!(!stderr.contains("http-transport-secret-canary"));
}

#[test]
fn test_app_development_allows_secret_bearing_http_to_loopback() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local HTTP server");
    let port = listener.local_addr().expect("local HTTP address").port();
    let capture = capture_http_request(listener);

    let code = format!(
        r#"
import {{ fetch }} from "std/http"
import {{ require_secret }} from "std/secrets"
let token = require_secret("NTNT_HTTP_TRANSPORT_SECRET")
fetch(map {{
    "url": "http://localhost:{port}/private",
    "headers": map {{ "x-api-key": token }}
}})
"#
    );
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        &code,
        &[
            ("APP_ENV", "development"),
            ("NTNT_HTTP_TRANSPORT_SECRET", "http-transport-secret-canary"),
        ],
    );

    assert_eq!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    let request = capture
        .join()
        .expect("capture local request")
        .expect("loopback server received request");
    assert!(
        request.contains("x-api-key: http-transport-secret-canary"),
        "request={request}"
    );
    assert!(!stdout.contains("http-transport-secret-canary"));
    assert!(!stderr.contains("http-transport-secret-canary"));
}

#[test]
fn test_app_development_loopback_secret_http_bypasses_system_proxy() {
    let target = TcpListener::bind("127.0.0.1:0").expect("bind loopback target");
    let target_address = target.local_addr().expect("loopback target address");
    let target_capture = capture_http_request(target);

    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind proxy capture");
    let proxy_address = proxy.local_addr().expect("proxy capture address");
    let proxy_capture = capture_http_request(proxy);

    let code = format!(
        r#"
import {{ fetch }} from "std/http"
import {{ require_secret }} from "std/secrets"
let token = require_secret("NTNT_HTTP_TRANSPORT_SECRET")
fetch(map {{
    "url": "http://{target_address}/private",
    "headers": map {{ "x-api-key": token }}
}})
"#
    );
    let proxy_url = format!("http://{proxy_address}");
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        &code,
        &[
            ("APP_ENV", "development"),
            ("NTNT_HTTP_TRANSPORT_SECRET", "proxy-secret-canary"),
            ("HTTP_PROXY", &proxy_url),
            ("http_proxy", &proxy_url),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ],
    );

    assert_eq!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    let target_request = target_capture
        .join()
        .expect("target capture")
        .expect("loopback target received request");
    let proxy_request = proxy_capture.join().expect("proxy capture");
    assert!(
        target_request.contains("x-api-key: proxy-secret-canary"),
        "target request={target_request}"
    );
    assert!(
        proxy_request.is_none(),
        "secret-bearing loopback request reached proxy: {proxy_request:?}"
    );
    assert!(!stdout.contains("proxy-secret-canary"));
    assert!(!stderr.contains("proxy-secret-canary"));
}

#[test]
fn test_secret_manifest_allows_declared_names_and_rejects_undeclared_names() {
    let app_dir = unique_test_dir("secret_manifest");
    fs::create_dir_all(&app_dir).expect("create app dir");
    let app_path = app_dir.join("main.tnt");
    let manifest_path = app_dir.join("ntnt.toml");
    write_test_file(
        &app_path,
        r#"
import { require_secret } from "std/secrets"
let token = require_secret("DECLARED_SECRET")
print(token)
"#,
    );
    write_test_file(
        &manifest_path,
        r#"
[secrets.DECLARED_SECRET]
label = "Declared test secret"
required = true
"#,
    );

    let (stdout, stderr, exit_code) =
        run_ntnt_file(&app_path, &[("DECLARED_SECRET", "manifest-secret-canary")]);
    assert_eq!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[REDACTED]"));
    assert!(!stdout.contains("manifest-secret-canary"));
    assert!(!stderr.contains("manifest-secret-canary"));

    write_test_file(
        &app_path,
        r#"
import { require_secret } from "std/secrets"
let token = require_secret("UNDECLARED_SECRET")
print(token)
"#,
    );
    let (stdout, stderr, exit_code) = run_ntnt_file(
        &app_path,
        &[("UNDECLARED_SECRET", "undeclared-secret-canary")],
    );
    assert_ne!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.contains("not declared"), "stderr={stderr}");
    assert!(!stdout.contains("undeclared-secret-canary"));
    assert!(!stderr.contains("undeclared-secret-canary"));

    write_test_file(
        &app_path,
        r#"
import { require_secret } from "std/secrets"
let token = require_secret("DECLARED_SECRET")
print(token)
"#,
    );
    write_test_file(
        &manifest_path,
        r#"
[secrets.DECLARED_SECRET]
value = "manifest-value-canary"
"#,
    );
    let (stdout, stderr, exit_code) =
        run_ntnt_file(&app_path, &[("DECLARED_SECRET", "provider-value-canary")]);
    assert_ne!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.contains("declarations") && stderr.contains("invalid"));
    assert!(!stdout.contains("manifest-value-canary"));
    assert!(!stderr.contains("manifest-value-canary"));
    assert!(!stdout.contains("provider-value-canary"));
    assert!(!stderr.contains("provider-value-canary"));

    fs::remove_dir_all(&app_dir).ok();
}

#[test]
fn test_template_rejects_secret_interpolation_in_strict_mode() {
    let code = r#"
import { require_secret } from "std/secrets"
let token = require_secret("NTNT_TEMPLATE_SECRET")
let body = """token={{token}}"""
print(body)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        code,
        &[
            ("NTNT_TEMPLATE_SECRET", "template-secret-canary"),
            ("NTNT_TYPE_MODE", "strict"),
        ],
    );
    assert_ne!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(!stdout.contains("template-secret-canary"));
    assert!(!stderr.contains("template-secret-canary"));
    assert!(stderr.contains("Secret"), "stderr={stderr}");
}

#[test]
fn test_nested_secret_equality_is_rejected() {
    let code = r#"
import { require_secret } from "std/secrets"
let token = require_secret("NTNT_TEMPLATE_SECRET")
print(Some(token) == Some(token))
"#;
    let (stdout, stderr, exit_code) =
        run_ntnt_code_with_env(code, &[("NTNT_TEMPLATE_SECRET", "template-secret-canary")]);
    assert_ne!(exit_code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(!stdout.contains("template-secret-canary"));
    assert!(!stderr.contains("template-secret-canary"));
    assert!(stderr.contains("Secret"), "stderr={stderr}");
}

#[test]
fn test_template_string_css_passthrough() {
    let code = r#"
let css = """h1 { color: blue; }"""
print(css)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "CSS in template string should work");
    assert!(
        stdout.contains("h1 { color: blue; }"),
        "Single braces should pass through unchanged"
    );
}

#[test]
fn test_template_string_for_loop() {
    let code = r#"
let items = ["a", "b", "c"]
let out = """{{#for x in items}}[{{x}}]{{/for}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Template for loop should work");
    assert!(stdout.contains("[a]"), "Should iterate first item");
    assert!(stdout.contains("[b]"), "Should iterate second item");
    assert!(stdout.contains("[c]"), "Should iterate third item");
}

#[test]
fn test_template_string_if_condition() {
    let code = r#"
let show = true
let out = """{{#if show}}visible{{/if}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Template if condition should work");
    assert!(
        stdout.contains("visible"),
        "Should show content when condition is true"
    );
}

#[test]
fn test_template_string_if_else() {
    let code = r#"
let logged_in = false
let nav = """{{#if logged_in}}profile{{#else}}login{{/if}}"""
print(nav)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Template if-else should work");
    assert!(
        stdout.contains("login"),
        "Should show else branch when condition is false"
    );
    assert!(
        !stdout.contains("profile"),
        "Should not show then branch when condition is false"
    );
}

#[test]
fn test_template_string_escaped_braces() {
    let code = r#"
let out = """Use \{{ and \}} for literal braces"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Template escaped braces should work");
    assert!(
        stdout.contains("{{ and }}"),
        "Should output literal double braces"
    );
}

#[test]
fn test_template_string_complex_expressions() {
    let code = r#"
let items = [
    map { "name": "Widget", "price": 99 }
]
let out = """{{#for item in items}}{{item["name"]}}: ${{item["price"]}}{{/for}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Template complex expressions should work");
    assert!(
        stdout.contains("Widget: $99"),
        "Should interpolate map access expressions"
    );
}

#[test]
fn test_template_string_multiline() {
    let code = r#"
let name = "Test"
let page = """
<html>
<body>
    <h1>{{name}}</h1>
</body>
</html>
"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Multiline template string should work");
    assert!(
        stdout.contains("<h1>Test</h1>"),
        "Should interpolate in multiline content"
    );
    assert!(stdout.contains("<html>"), "Should preserve HTML tags");
}

/// Fix #56: #{expr} interpolation in triple-quoted strings
#[test]
fn test_template_string_hash_interpolation() {
    let code = r#"
let name = "World"
let result = """Hello, #{name}!"""
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "#{{}} interpolation should work in triple-quoted strings"
    );
    assert!(
        stdout.contains("Hello, World!"),
        "Should interpolate #{{}} in template strings, got: {}",
        stdout
    );
}

/// Fix #56: CSS hex colors must remain literal (not trigger interpolation)
#[test]
fn test_template_string_hash_interp_with_css_hex() {
    let code = r#"
let error_str = "timeout after 30s"
let cell = """<td style="color:#ff6b6b">#{error_str}</td>"""
print(cell)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "CSS hex color and #{{}} interp should coexist"
    );
    assert!(
        stdout.contains("<td style=\"color:#ff6b6b\">timeout after 30s</td>"),
        "CSS hex color must be literal and #{{}} must interpolate, got: {}",
        stdout
    );
}

/// Fix #56: both {{expr}} and #{expr} can coexist in same template string
#[test]
fn test_template_string_hash_interp_mixed() {
    let code = r#"
let a = "mustache"
let b = "hash"
let result = """{{a}} and #{b}"""
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Mixed interpolation styles should work");
    assert!(
        stdout.contains("mustache and hash"),
        "Both {{{{}}}} and #{{}} should interpolate, got: {}",
        stdout
    );
}

/// Fix #56: \#{expr} should be a literal #{expr} (escaped)
#[test]
fn test_template_string_hash_interp_escaped() {
    let code = r#"
let name = "World"
let result = """literal \#{name} here"""
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Escaped #{{}} should be literal");
    assert!(
        stdout.contains("literal #{name} here"),
        "\\#{{}} should produce literal #{{...}}, got: {}",
        stdout
    );
}

/// Fix #56: \# not followed by { should preserve both characters
#[test]
fn test_template_string_backslash_hash_not_brace() {
    let code = r#"
let result = """color is \#ff6b6b"""
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "\\# not followed by {{ should work");
    assert!(
        stdout.contains("color is \\#ff6b6b"),
        "\\# not followed by {{ should preserve backslash, got: {}",
        stdout
    );
}

/// @since v0.3.16
/// Finding #35: Template filter aliases (upper/lower) and space-separated args
#[test]
fn test_template_filter_aliases() {
    let code = r#"
let name = "hello"
let result = """{{name | upper}} {{name | lower}}"""
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Filter aliases should work");
    assert!(
        stdout.contains("HELLO hello"),
        "upper/lower aliases should work, got: {}",
        stdout
    );
}

/// @since v0.3.16
/// Finding #35: Template filter with space-separated arguments
#[test]
fn test_template_filter_space_args() {
    let code = r#"
let page = """{{missing | default "fallback"}}"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Default filter with space args should work");
    assert!(
        stdout.contains("fallback"),
        "Default filter should provide fallback, got: {}",
        stdout
    );
}

/// @since v0.3.16
/// Finding #35: Comparisons work in template {{#if}} conditions
#[test]
fn test_template_if_comparison() {
    let code = r#"
let status = "draft"
let page = """{{#if status == "active"}}ACTIVE{{#elif status == "draft"}}DRAFT{{#else}}OTHER{{/if}}"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Comparisons in if should work");
    assert!(
        stdout.contains("DRAFT"),
        "Should match elif branch, got: {}",
        stdout
    );
}

/// @since v0.3.16
/// Finding #36: Undefined template variables should render as empty string
#[test]
fn test_template_undefined_var_renders_empty() {
    let code = r#"
let name = "Josh"
let page = """Hello {{name}}, {{title}}!"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Undefined template var should not crash");
    assert!(
        stdout.contains("Hello Josh, !"),
        "Undefined var should render as empty string, got: {}",
        stdout
    );
}

/// @since v0.3.16
/// Finding #36: Undefined raw template variables should render as empty string
#[test]
fn test_template_undefined_raw_var_renders_empty() {
    let code = r#"
let content = "<b>Hello</b>"
let page = """{{{content}}}{{{extra_head}}}"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Undefined raw template var should not crash");
    assert!(
        stdout.contains("<b>Hello</b>"),
        "Defined raw var should render, got: {}",
        stdout
    );
}

/// @since v0.3.16
/// Finding #36: Undefined vars in {{#if}} should be falsy, not crash
#[test]
fn test_template_undefined_var_in_if_is_falsy() {
    let code = r#"
let page = """{{#if show_header}}<header>Hello</header>{{/if}}Footer"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Undefined var in if condition should not crash"
    );
    assert!(
        !stdout.contains("<header>"),
        "Undefined if condition should be falsy, got: {}",
        stdout
    );
    assert!(
        stdout.contains("Footer"),
        "Content after if block should render, got: {}",
        stdout
    );
}

/// @since v0.3.16
/// Finding #36: {{#if}} with undefined var should fall through to {{#else}}
#[test]
fn test_template_undefined_var_if_else_falls_to_else() {
    let code = r#"
let page = """{{#if page_css}}HAS CSS{{#else}}NO CSS{{/if}}"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Undefined var in if/else should not crash");
    assert!(
        stdout.contains("NO CSS"),
        "Should fall through to else branch, got: {}",
        stdout
    );
}

#[test]
fn template_absence_is_blank_but_false_and_zero_are_values() {
    let code = r#"
let absent = None
let content = Some(Ok("<ok>"))
print("""<p>{{absent}}|{{{absent}}}|{{Ok(None)}}|{{Some(false)}}|{{Ok(0)}}|{{content}}|{{{content}}}</p>""")
"#;
    for mode in ["strict", "warn", "forgiving"] {
        let (out, err, status) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", mode)]);
        assert_eq!(status, 0, "{mode}: {err}");
        assert_eq!(out.trim(), "<p>|||false|0|&lt;ok&gt;|<ok></p>", "{mode}");
        assert!(!err.contains("[WARN]"), "{mode}: {err}");
    }
}

fn assert_template_failure(slot: &str) {
    let code = r#"let problem = Err("private-detail")
print("""beforeSLOTafter""")"#
        .replace("SLOT", slot);
    for mode in ["strict", "warn", "forgiving"] {
        let (out, err, status) = run_ntnt_code_with_env(
            &code,
            &[("NTNT_TYPE_MODE", mode), ("NTNT_ENV", "production")],
        );
        let report = format!("{mode} {slot}: stdout={out} stderr={err}");
        assert!(
            !format!("{out}{err}")
                .to_lowercase()
                .contains("private-detail"),
            "{report}"
        );
        match mode {
            "strict" => {
                assert_ne!(status, 0, "{report}");
                assert!(err.contains("Err") && !out.contains("before"), "{report}");
            }
            "warn" => {
                assert_eq!(status, 0, "{report}");
                assert!(err.contains("[WARN]") && err.contains("Err"), "{report}");
                assert_eq!(out.trim(), "before<!-- template error -->after", "{report}");
            }
            _ => {
                assert_eq!(status, 0, "{report}");
                assert!(!err.contains("[WARN]"), "{report}");
                assert_eq!(out.trim(), "beforeafter", "{report}");
            }
        }
    }
}

#[test]
fn template_errors_follow_type_mode_without_printing_the_payload() {
    for slot in ["{{problem}}", "{{{Some(Ok(problem))}}}", "{{[problem]}}"] {
        assert_template_failure(slot);
    }
}

#[test]
fn template_filters_keep_absence_until_default_or_json() {
    let code = r#"
let absent = Ok(None)
let items = Some([Some("<one>"), None])
print("""{{absent | upper}}|{{absent | default("<alt>")}}|{{{absent | json}}}|{{absent | upper | default("n/a")}}|{{items | first | upper}}|{{{items | last}}}|{{items | json | safe}}|{{Ok(false) | default("x")}}|{{Some(0) | default(1)}}""")
"#;
    let (out, err, status) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_eq!(status, 0, "{err}");
    assert_eq!(
        out.trim(),
        r#"|&lt;alt&gt;|null|n/a|&lt;ONE&gt;||["<one>",null]|false|0"#
    );
}

#[test]
fn template_filters_do_not_turn_errors_into_text() {
    for slot in [
        "{{problem | upper}}",
        "{{{problem | safe}}}",
        "{{problem | default(0)}}",
        "{{None | default(problem) | upper}}",
        "{{[problem] | first}}",
        "{{[problem] | join}}",
        "{{{[problem] | json}}}",
    ] {
        assert_template_failure(slot);
    }
}

#[test]
fn template_loops_accept_wrapped_collections_and_treat_none_as_empty() {
    let code = r#"
let rows = Some([Some(false), Ok(0), None])
let pairs = Ok(map { "key": "<text>" })
let empty = Ok(Some([]))
print("""{{#for row in rows}}{{@index}}:{{row}};{{/for}}|{{#for p in pairs}}{{p[0]}}={{p[1]}}{{/for}}|{{#for x in None}}bad{{#empty}}none{{/for}}|{{#for x in empty}}bad{{#empty}}empty{{/for}}""")
"#;
    for mode in ["strict", "warn", "forgiving"] {
        let (out, err, status) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", mode)]);
        assert_eq!(status, 0, "{mode}: {err}");
        assert_eq!(
            out.trim(),
            "0:false;1:0;2:;|key=&lt;text&gt;|none|empty",
            "{mode}"
        );
        assert!(!err.contains("[WARN]"), "{mode}: {err}");
    }
}

#[test]
fn template_loop_errors_do_not_look_like_absence_in_strict_or_warn_mode() {
    assert_template_failure("{{#for x in Some(problem)}}bad{{/for}}");
}

#[test]
fn template_filters_only_format_the_selected_values() {
    let code = r#"
let rows = ["visible", Err("not selected")]
let cells = [Some("a"), None, Ok(0)]
print("""{{rows | default([]) | first}}|{{rows | safe | first}}|{{rows | raw | length}}|{{cells | join("/")}}""")
"#;
    let (out, err, status) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_eq!(status, 0, "{err}");
    assert_eq!(out.trim(), "visible|visible|2|a//0");
}

#[test]
fn absent_template_value_does_not_hide_a_misspelled_filter() {
    let code = r#"print("""{{None | uppper}}""")"#;
    let (_, err, status) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_ne!(status, 0);
    assert!(err.contains("Unknown template filter: uppper"), "{err}");
}

#[test]
fn template_unit_is_not_an_absent_option() {
    let code = r#"
let u = ()
print("""{{u}}|{{{Ok(u)}}}|{{[None, u] | join("/")}}""")
print("""{{#for x in u}}bad{{#empty}}empty{{/for}}""")
"#;
    let (out, err, status) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_eq!(out.trim(), "()|()|/()");
    assert_ne!(status, 0);
    assert!(
        err.contains("requires a collection") && err.contains("Unit"),
        "{err}"
    );
}

#[test]
fn template_numbers_preserve_integer_digits() {
    let code = r#"
let n = Ok(9007199254740993)
print("""{{n | number(0)}}|{{n | number(2)}}|{{Some(-2) | number}}|{{Ok(1.25) | number(3)}}""")
"#;
    let (out, err, status) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_eq!(status, 0, "{err}");
    assert_eq!(
        out.trim(),
        "9007199254740993|9007199254740993.00|-2.00|1.250"
    );
}

#[test]
fn template_filter_arguments_are_validated_before_formatting_or_skipping() {
    for (expr, message) in [
        ("Some(1) | number(-1)", "precision"),
        ("Ok(1.25) | number(65536)", "precision"),
        ("None | number(-1)", "precision"),
        (r#"None | truncate("bad")"#, "requires an integer"),
        (r#"None | replace("a")"#, "requires two string"),
    ] {
        let code = r#"print("""before{{EXPR}}after""")"#.replace("EXPR", expr);
        let (_, err, status) = run_ntnt_code_with_env(&code, &[("NTNT_TYPE_MODE", "strict")]);
        assert_eq!(status, 1, "{expr}: {err}");
        assert!(err.contains(message), "{expr}: {err}");
    }
}

#[test]
fn template_failed_loop_uses_empty_without_inspecting_the_payload() {
    let code = r#"
import { require_secret } from "std/secrets"
let token = require_secret("NTNT_TEMPLATE_SECRET")
print("""{{#for x in Err(["private-detail", token])}}bad{{#empty}}empty{{/for}}""")
"#;
    for mode in ["strict", "warn", "forgiving"] {
        let (out, err, status) = run_ntnt_code_with_env(
            code,
            &[
                ("NTNT_TYPE_MODE", mode),
                ("NTNT_ENV", "development"),
                ("NTNT_TEMPLATE_SECRET", "stub-secret"),
            ],
        );
        for text in [&out, &err] {
            assert!(
                !text.contains("private-detail") && !text.contains("stub-secret"),
                "{text}"
            );
        }
        if mode == "strict" {
            assert_eq!(status, 1, "{err}");
            assert!(err.contains("Err"), "{err}");
        } else {
            assert_eq!(status, 0, "{err}");
            assert!(out.trim().ends_with("empty"), "{mode}: {out}");
        }
    }
}

#[test]
fn template_warns_once_per_failed_slot_not_once_per_message() {
    let code = r#"
let a = Err("private-detail")
let b = Err("private-detail")
print("""{{a}}|{{b}}|{{#for x in [1,2]}}{{a}}{{/for}}""")
"#;
    let (out, err, status) = run_ntnt_code_with_env(
        code,
        &[("NTNT_TYPE_MODE", "warn"), ("NTNT_ENV", "production")],
    );
    assert_eq!(status, 0, "{err}");
    assert_eq!(out.matches("<!-- template error -->").count(), 3, "{out}");
    assert_eq!(err.matches("[WARN]").count(), 3, "{err}");
    assert!(
        err.contains("slot.1 ") && err.contains("slot.3 ") && err.contains("slot.5.1 "),
        "{err}"
    );
    assert!(!err.contains("private-detail"));
}

#[test]
fn template_warning_is_not_silenced_by_an_earlier_http_request() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.tnt");
    fs::write(
        &file,
        r#"
import { html } from "std/http/server"
get("/", fn(req) { return html("""{{Err("private-detail")}}""") })
listen(0, map { "fixture": true, "readiness": "json" })
"#,
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["test", "--port", "0", "--get", "/", "--get", "/"])
        .arg(file)
        .env("NTNT_TYPE_MODE", "warn")
        .env("NTNT_ENV", "production")
        .env_remove("NTNT_LISTEN_PORT")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&result.stdout);
    let err = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{out} {err}");
    assert_eq!(out.matches("[RESPONSE] 200").count(), 2, "{out}");
    assert_eq!(out.matches("<!-- template error -->").count(), 2, "{out}");
    assert_eq!(err.matches("[WARN] Template").count(), 2, "{err}");
    assert!(!err.contains("private-detail") && !out.contains("private-detail"));
}

/// DD-061 PR1: Non-undefined template condition errors must honor TypeMode.
#[test]
fn test_template_if_condition_errors_honor_type_mode() {
    let code = r#"
let page = """{{#if 1 / 0}}YES{{#else}}NO{{/if}}"""
print(page)
"#;

    let (_, strict_stderr, strict_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_ne!(
        strict_exit, 0,
        "strict mode should fail closed for template condition errors: {}",
        strict_stderr
    );

    let (warn_stdout, warn_stderr, warn_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "warn")]);
    assert_eq!(warn_exit, 0, "warn mode should continue: {}", warn_stderr);
    assert!(
        warn_stderr.contains("[WARN]") && warn_stderr.contains("Template if condition failed"),
        "warn mode should log through the template warning path: {}",
        warn_stderr
    );
    assert!(
        warn_stdout.contains("NO"),
        "warn mode should treat the failed condition as false: {}",
        warn_stdout
    );
    assert!(
        warn_stdout.contains("TEMPLATE ERROR"),
        "warn mode should include the normal template error comment: {}",
        warn_stdout
    );

    let (forgiving_stdout, forgiving_stderr, forgiving_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "forgiving")]);
    assert_eq!(
        forgiving_exit, 0,
        "forgiving mode should continue: {}",
        forgiving_stderr
    );
    assert!(
        forgiving_stdout.contains("NO"),
        "forgiving mode should treat the failed condition as false: {}",
        forgiving_stdout
    );
    assert!(
        !forgiving_stderr.contains("[WARN]") && !forgiving_stdout.contains("TEMPLATE ERROR"),
        "forgiving mode should stay silent; stdout={}, stderr={}",
        forgiving_stdout,
        forgiving_stderr
    );
}

/// DD-061 PR1: Elif condition errors use the same TypeMode policy as if conditions.
#[test]
fn test_template_elif_condition_errors_honor_type_mode() {
    let code = r#"
let page = """{{#if false}}NO{{#elif 1 / 0}}ELIF{{#else}}ELSE{{/if}}"""
print(page)
"#;

    let (_, strict_stderr, strict_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_ne!(
        strict_exit, 0,
        "strict mode should fail closed for elif condition errors: {}",
        strict_stderr
    );

    let (warn_stdout, warn_stderr, warn_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "warn")]);
    assert_eq!(warn_exit, 0, "warn mode should continue: {}", warn_stderr);
    assert!(
        warn_stderr.contains("[WARN]") && warn_stderr.contains("Template elif condition failed"),
        "warn mode should log elif errors through the template warning path: {}",
        warn_stderr
    );
    assert!(
        warn_stdout.contains("ELSE"),
        "warn mode should fall through after failed elif condition: {}",
        warn_stdout
    );
}

/// DD-061 PR1: Filter errors should use the same TypeMode boundary as expressions.
#[test]
fn test_template_filter_errors_honor_type_mode() {
    let code = r#"
let page = """before {{"abcdef" | truncate("bad")}} after"""
print(page)
"#;

    let (_, strict_stderr, strict_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_ne!(
        strict_exit, 0,
        "strict mode should fail closed for filter errors: {}",
        strict_stderr
    );

    let (warn_stdout, warn_stderr, warn_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "warn")]);
    assert_eq!(warn_exit, 0, "warn mode should continue: {}", warn_stderr);
    assert!(
        warn_stderr.contains("[WARN]") && warn_stderr.contains("Template filter failed"),
        "warn mode should report filter errors through template warning path: {}",
        warn_stderr
    );
    assert!(
        warn_stdout.contains("before") && warn_stdout.contains("after"),
        "warn mode should preserve surrounding template output: {}",
        warn_stdout
    );

    let (forgiving_stdout, forgiving_stderr, forgiving_exit) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "forgiving")]);
    assert_eq!(
        forgiving_exit, 0,
        "forgiving mode should continue: {}",
        forgiving_stderr
    );
    assert!(
        forgiving_stdout.contains("before") && forgiving_stdout.contains("after"),
        "forgiving mode should preserve surrounding template output: {}",
        forgiving_stdout
    );
    assert!(
        !forgiving_stderr.contains("[WARN]") && !forgiving_stdout.contains("TEMPLATE ERROR"),
        "forgiving mode should stay silent; stdout={}, stderr={}",
        forgiving_stdout,
        forgiving_stderr
    );
}

/// @since v0.3.16
/// Finding #36: Shared layout pattern with optional slots
#[test]
fn test_template_optional_layout_slots() {
    let code = r#"
let title = "My Page"
let content = "<p>Hello World</p>"
let page = """<!DOCTYPE html>
<html>
<head><title>{{title}}</title>{{{extra_head}}}</head>
<body>{{{content}}}</body>
</html>"""
print(page)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Optional layout slots should not crash");
    assert!(
        stdout.contains("<title>My Page</title>"),
        "Defined var should render"
    );
    assert!(
        stdout.contains("<body><p>Hello World</p></body>"),
        "Defined raw var should render"
    );
    assert!(
        stdout.contains("</title></head>"),
        "Undefined extra_head should render as empty"
    );
}

/// @since v0.3.13
#[test]
fn test_template_nested_if_both_true() {
    let code = r#"
let outer = true
let inner = true
let out = """{{#if outer}}{{#if inner}}yes{{/if}}{{/if}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Nested if blocks should work");
    assert_eq!(
        stdout.trim(),
        "yes",
        "Both conditions true should render inner content"
    );
}

/// @since v0.3.13
#[test]
fn test_template_nested_if_inner_false() {
    let code = r#"
let outer = true
let inner = false
let out = """{{#if outer}}{{#if inner}}yes{{/if}}no{{/if}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Nested if with inner false should work");
    assert_eq!(
        stdout.trim(),
        "no",
        "Inner false should skip inner block but keep outer content"
    );
}

/// @since v0.3.13
#[test]
fn test_template_triple_nested_if() {
    let code = r#"
let a = true
let b = true
let c = true
let out = """{{#if a}}{{#if b}}{{#if c}}deep{{/if}}{{/if}}{{/if}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Triple nested if should work");
    assert_eq!(stdout.trim(), "deep", "Three levels deep should render");
}

/// @since v0.3.13
#[test]
fn test_template_nested_if_with_else() {
    let code = r#"
let a = true
let b = false
let out = """{{#if a}}{{#if b}}both{{#else}}only a{{/if}}{{#else}}neither{{/if}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Nested if with else should work");
    assert_eq!(stdout.trim(), "only a", "Should render else of inner block");
}

/// @since v0.3.13
#[test]
fn test_template_nested_if_mixed_content() {
    let code = r#"
let show = true
let detail = true
let out = """before{{#if show}} outer {{#if detail}}(detail){{/if}} end{{/if}} after"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Mixed content around nested blocks should work"
    );
    assert_eq!(stdout.trim(), "before outer (detail) end after");
}

#[test]
fn test_get_key_with_two_args() {
    let code = r#"
import { get_key } from "std/collections"
let data = map { "name": "Alice", "age": 30 }

// Get existing key - returns Some
let name = get_key(data, "name")
print(name)

// Get missing key - returns None
let missing = get_key(data, "missing")
print(missing)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "get_key() with 2 args should work");
    assert!(
        stdout.contains("Alice"),
        "Should display Alice for existing key"
    );
    assert!(
        stdout.contains("none"),
        "Should return None for missing key"
    );
}

#[test]
fn test_get_key_with_default() {
    let code = r#"
import { get_key } from "std/collections"
let data = map { "name": "Alice" }

// Get existing key with default - returns value
let name = get_key(data, "name", "Unknown")
print(name)

// Get missing key with default - returns default
let city = get_key(data, "city", "Boston")
print(city)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "get_key() with default should work");
    assert!(
        stdout.contains("Alice"),
        "Should return value for existing key"
    );
    assert!(
        stdout.contains("Boston"),
        "Should return default for missing key"
    );
}

#[test]
fn test_null_coalesce_operator() {
    let code = r#"
import { get_key } from "std/collections"
let data = map { "name": "Alice" }

// ?? unwraps Some value
let name = get_key(data, "name") ?? "Default"
print(name)

// ?? returns right side for None
let city = get_key(data, "city") ?? "Unknown"
print(city)

// ?? with built-in None
let x = None
let result = x ?? "Fallback"
print(result)

// ?? with Some
let y = Some(42)
let val = y ?? 0
print(val)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "?? operator should work");
    assert!(stdout.contains("Alice"), "Should unwrap Some to Alice");
    assert!(stdout.contains("Unknown"), "Should return default for None");
    assert!(
        stdout.contains("Fallback"),
        "Should return fallback for explicit None"
    );
    assert!(stdout.contains("42"), "Should unwrap Some(42)");
}

#[test]
fn test_null_coalesce_operator_unwraps_result() {
    let code = r#"
let good = Ok(42) ?? 0
let bad = Err("nope") ?? 7
print(good)
print(bad)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "?? operator should work with Result");
    assert!(stdout.contains("42"), "Should unwrap Ok value");
    assert!(stdout.contains("7"), "Should use fallback for Err");
}

#[test]
fn test_numeric_conversions_return_results() {
    let code = r#"
let good = int("42") ?? 0
let bad = int("none") ?? 7
let fgood = float("3.5") ?? 0.0
let fbad = float("nope") ?? 2.5
match int("42") {
    Ok(v) => print("int-ok:" + str(v)),
    Err(_) => print("int-unexpected")
}
match int("none") {
    Ok(_) => print("int-unexpected"),
    Err(e) => print("int-err:" + e)
}
match float("3.5") {
    Ok(v) => print("float-ok:" + str(v)),
    Err(_) => print("float-unexpected")
}
match float("nope") {
    Ok(_) => print("float-unexpected"),
    Err(e) => print("float-err:" + e)
}
print(good)
print(bad)
print(fgood)
print(fbad)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "int()/float() parse failures should be handleable\nstdout:\n{}\nstderr:\n{}",
        stdout, stderr
    );
    assert!(stdout.contains("42"), "int should unwrap valid parse");
    assert!(
        stdout.contains("7"),
        "int should fall back on invalid parse"
    );
    assert!(stdout.contains("3.5"), "float should unwrap valid parse");
    assert!(
        stdout.contains("2.5"),
        "float should fall back on invalid parse"
    );
    assert!(
        stdout.contains("int-ok:42"),
        "int should return Ok for valid parse"
    );
    assert!(
        stdout.contains("int-err:Cannot parse as int: none"),
        "int should return Err for invalid parse"
    );
    assert!(
        stdout.contains("float-ok:3.5"),
        "float should return Ok for valid parse"
    );
    assert!(
        stdout.contains("float-err:Cannot parse as float: nope"),
        "float should return Err for invalid parse"
    );
}

#[test]
fn test_int_or_returns_converted_value_or_fallback() {
    let code = r#"
print(int_or("42", 0))
print(int_or(3.7, 0))
print(int_or(true, 0))
print(int_or(false, 9))
print(int_or("", 7))
print(int_or("nope", -1))
print(int_or(None, 8))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "int_or() should convert supported values and fall back locally\nstdout:\n{}\nstderr:\n{}",
        stdout, stderr
    );
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        vec!["42", "3", "1", "0", "7", "-1", "8"]
    );
}

#[test]
fn test_int_or_rejects_non_integer_fallback_at_runtime() {
    let code = r#"print(int_or("nope", "bad"))"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(stdout, "");
    assert_eq!(exit_code, 1, "stderr:\n{}", stderr);
    assert!(
        stderr.contains("int_or() fallback must be Int, got String"),
        "stderr:\n{}",
        stderr
    );
}

#[test]
fn test_runtime_errors_show_approximate_source_context() {
    let code = r#"
let x = 1 / 0
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "division by zero should fail");
    assert!(
        stderr.contains("Source context"),
        "runtime error should include source context: {}",
        stderr
    );
    assert!(
        stderr.contains("approximate failing statement"),
        "runtime error without expression column should label the pointer approximate: {}",
        stderr
    );
}

// ============================================================================
// String Functions: replace_chars, remove_chars, keep_chars
// ============================================================================

#[test]
fn test_replace_chars_basic() {
    let code = r#"
import { replace_chars } from "std/string"
let result = replace_chars("hello world", " ", "-")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "replace_chars should work");
    assert!(
        stdout.contains("hello-world"),
        "Should replace space with hyphen"
    );
}

#[test]
fn test_replace_chars_multiple() {
    let code = r#"
import { replace_chars } from "std/string"
let result = replace_chars("a.b,c;d", ".,;", "-")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "replace_chars with multiple chars should work"
    );
    assert!(
        stdout.contains("a-b-c-d"),
        "Should replace all specified chars"
    );
}

#[test]
fn test_replace_chars_empty_replacement() {
    let code = r#"
import { replace_chars } from "std/string"
let result = replace_chars("a1b2c3", "123", "")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "replace_chars with empty replacement should work"
    );
    assert!(stdout.contains("abc"), "Should remove digits");
}

#[test]
fn test_remove_chars_basic() {
    let code = r#"
import { remove_chars } from "std/string"
let result = remove_chars("hello123world", "0123456789")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "remove_chars should work");
    assert!(stdout.contains("helloworld"), "Should remove all digits");
}

#[test]
fn test_remove_chars_punctuation() {
    let code = r#"
import { remove_chars } from "std/string"
let result = remove_chars("Hello, World!", ",.! ")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "remove_chars with punctuation should work");
    assert!(
        stdout.contains("HelloWorld"),
        "Should remove punctuation and spaces"
    );
}

#[test]
fn test_keep_chars_basic() {
    let code = r#"
import { keep_chars } from "std/string"
let result = keep_chars("abc123def456", "0123456789")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "keep_chars should work");
    assert!(stdout.contains("123456"), "Should keep only digits");
}

#[test]
fn test_keep_chars_letters() {
    let code = r#"
import { keep_chars } from "std/string"
let result = keep_chars("H3ll0 W0rld!", "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "keep_chars with letters should work");
    assert!(stdout.contains("HllWrld"), "Should keep only letters");
}

#[test]
fn test_replace_all_function() {
    let code = r#"
import { replace_all } from "std/string"
let result = replace_all("foo bar foo baz foo", "foo", "qux")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "replace_all should work");
    assert!(
        stdout.contains("qux bar qux baz qux"),
        "Should replace all occurrences"
    );
}

// ============================================================================
// Regex Functions: replace_pattern, matches_pattern, find_pattern, etc.
// ============================================================================

#[test]
fn test_replace_pattern_basic() {
    let code = r#"
import { replace_pattern } from "std/string"
let result = replace_pattern("hello 123 world 456", r"[0-9]+", "NUM")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "replace_pattern should work");
    assert!(
        stdout.contains("hello NUM world NUM"),
        "Should replace all number sequences"
    );
}

#[test]
fn test_replace_pattern_whitespace() {
    let code = r#"
import { replace_pattern } from "std/string"
let result = replace_pattern("hello   world  test", r"\s+", " ")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "replace_pattern with whitespace should work");
    assert!(
        stdout.contains("hello world test"),
        "Should normalize whitespace"
    );
}

#[test]
fn test_replace_pattern_slugify() {
    let code = r#"
import { replace_pattern, to_lower, trim_chars } from "std/string"
let title = "Hello, World! (2024)"
let slug = to_lower(title)
let slug = replace_pattern(slug, r"[^a-z0-9]+", "-")
let slug = trim_chars(slug, "-")
print(slug)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "replace_pattern for slugify should work");
    assert!(
        stdout.contains("hello-world-2024"),
        "Should create a proper slug"
    );
}

#[test]
fn test_matches_pattern_basic() {
    let code = r#"
import { matches_pattern } from "std/string"
print(matches_pattern("hello123", r"[0-9]+"))
print(matches_pattern("hello", r"[0-9]+"))
print(matches_pattern("test@example.com", r"@"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "matches_pattern should work");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true", "Should match digits");
    assert_eq!(lines[1], "false", "Should not match when no digits");
    assert_eq!(lines[2], "true", "Should match @ symbol");
}

#[test]
fn test_matches_pattern_email() {
    let code = r#"
import { matches_pattern } from "std/string"
let email_pattern = r"^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}$"
print(matches_pattern("test@example.com", email_pattern))
print(matches_pattern("invalid-email", email_pattern))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "matches_pattern for email should work");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true", "Should match valid email");
    assert_eq!(lines[1], "false", "Should not match invalid email");
}

#[test]
fn test_find_pattern_basic() {
    let code = r#"
import { find_pattern } from "std/string"
let result = find_pattern("hello 123 world", r"[0-9]+")
match result {
    Some(m) => print("found: " + m),
    None => print("not found")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "find_pattern should work");
    assert!(stdout.contains("found: 123"), "Should find the number");
}

#[test]
fn test_find_pattern_no_match() {
    let code = r#"
import { find_pattern } from "std/string"
let result = find_pattern("hello world", r"[0-9]+")
match result {
    Some(m) => print("found: " + m),
    None => print("not found")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "find_pattern with no match should work");
    assert!(stdout.contains("not found"), "Should return None");
}

#[test]
fn test_find_all_pattern_basic() {
    let code = r#"
import { find_all_pattern } from "std/string"
let matches = find_all_pattern("a1b2c3d4", r"[0-9]")
print(len(matches))
for m in matches {
    print(m)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "find_all_pattern should work");
    assert!(stdout.contains("4"), "Should find 4 matches");
    assert!(stdout.contains("1"), "Should find 1");
    assert!(stdout.contains("2"), "Should find 2");
    assert!(stdout.contains("3"), "Should find 3");
    assert!(stdout.contains("4"), "Should find 4");
}

#[test]
fn test_find_all_pattern_words() {
    let code = r#"
import { find_all_pattern } from "std/string"
let matches = find_all_pattern("foo bar baz foo qux foo", r"foo")
print(len(matches))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "find_all_pattern for words should work");
    assert!(stdout.contains("3"), "Should find 3 occurrences of foo");
}

#[test]
fn test_split_pattern_basic() {
    let code = r#"
import { split_pattern } from "std/string"
let parts = split_pattern("a1b2c3d", r"[0-9]")
print(len(parts))
for p in parts {
    print(p)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "split_pattern should work");
    assert!(stdout.contains("4"), "Should have 4 parts");
    assert!(stdout.contains("a"), "Should contain a");
    assert!(stdout.contains("b"), "Should contain b");
    assert!(stdout.contains("c"), "Should contain c");
    assert!(stdout.contains("d"), "Should contain d");
}

#[test]
fn test_split_pattern_whitespace() {
    let code = r#"
import { split_pattern } from "std/string"
let parts = split_pattern("hello   world  test", r"\s+")
print(len(parts))
for p in parts {
    print("[" + p + "]")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "split_pattern with whitespace should work");
    assert!(stdout.contains("3"), "Should have 3 parts");
    assert!(stdout.contains("[hello]"), "Should contain hello");
    assert!(stdout.contains("[world]"), "Should contain world");
    assert!(stdout.contains("[test]"), "Should contain test");
}

// ============================================================================
// Regex Capture Groups
// ============================================================================

#[test]
fn test_capture_pattern_basic() {
    let code = r#"
import { capture_pattern } from "std/string"
let result = capture_pattern("Bear Lake (1042)", r"(.+) \((\d+)\)")
match result {
    Some(groups) => {
        print(groups[0])
        print(groups[1])
        print(groups[2])
    },
    None => print("no match")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "capture_pattern should work");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "Bear Lake (1042)");
    assert_eq!(lines[1], "Bear Lake");
    assert_eq!(lines[2], "1042");
}

#[test]
fn test_capture_pattern_no_match() {
    let code = r#"
import { capture_pattern } from "std/string"
let result = capture_pattern("no numbers here", r"(\d+)-(\d+)")
match result {
    Some(groups) => print("matched"),
    None => print("none")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("none"));
}

#[test]
fn test_capture_pattern_date() {
    let code = r#"
import { capture_pattern } from "std/string"
let result = capture_pattern("2024-01-15", r"(\d{4})-(\d{2})-(\d{2})")
match result {
    Some(groups) => {
        print(groups[1])
        print(groups[2])
        print(groups[3])
    },
    None => print("no match")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "2024");
    assert_eq!(lines[1], "01");
    assert_eq!(lines[2], "15");
}

#[test]
fn test_capture_pattern_optional_group() {
    let code = r#"
import { capture_pattern } from "std/string"
let result = capture_pattern("foo123", r"(\w+?)(\d+)(\s+)?")
match result {
    Some(groups) => {
        print(len(groups))
        print(groups[1])
        print(groups[2])
        print("[" + groups[3] + "]")
    },
    None => print("no match")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "4");
    assert_eq!(lines[1], "foo");
    assert_eq!(lines[2], "123");
    assert_eq!(
        lines[3], "[]",
        "Unmatched optional group should be empty string"
    );
}

#[test]
fn test_capture_all_pattern_basic() {
    let code = r#"
import { capture_all_pattern } from "std/string"
let results = capture_all_pattern("2024-01 and 2025-02", r"(\d{4})-(\d{2})")
print(len(results))
for groups in results {
    print(groups[1] + "/" + groups[2])
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "2");
    assert_eq!(lines[1], "2024/01");
    assert_eq!(lines[2], "2025/02");
}

#[test]
fn test_capture_all_pattern_no_match() {
    let code = r#"
import { capture_all_pattern } from "std/string"
let results = capture_all_pattern("no matches", r"(\d+)-(\d+)")
print(len(results))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("0"));
}

#[test]
fn test_capture_named_pattern_basic() {
    let code = r#"
import { capture_named_pattern } from "std/string"
let result = capture_named_pattern("2024-01-15", r"(?P<year>\d{4})-(?P<month>\d{2})-(?P<day>\d{2})")
match result {
    Some(m) => {
        print(m["year"])
        print(m["month"])
        print(m["day"])
    },
    None => print("no match")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "2024");
    assert_eq!(lines[1], "01");
    assert_eq!(lines[2], "15");
}

#[test]
fn test_capture_named_pattern_no_match() {
    let code = r#"
import { capture_named_pattern } from "std/string"
let result = capture_named_pattern("no digits", r"(?P<num>\d+)")
match result {
    Some(m) => print("matched"),
    None => print("none")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("none"));
}

#[test]
fn test_capture_named_pattern_mixed() {
    let code = r#"
import { capture_named_pattern } from "std/string"
let result = capture_named_pattern("hello 42 world", r"(\w+) (?P<num>\d+) (\w+)")
match result {
    Some(m) => {
        print(m["0"])
        print(m["1"])
        print(m["num"])
        print(m["3"])
    },
    None => print("no match")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "hello 42 world");
    assert_eq!(lines[1], "hello");
    assert_eq!(lines[2], "42");
    assert_eq!(lines[3], "world");
}

// ============================================================================
// Map Destructuring
// ============================================================================

#[test]
fn test_map_destructuring_basic() {
    let code = r##"
let data = map { "name": "Alice", "age": 30 }
let { name, age } = data
print("#{name} is #{age}")
"##;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Map destructuring should work");
    assert!(stdout.contains("Alice is 30"));
}

#[test]
fn test_map_destructuring_rename() {
    let code = r#"
let data = map { "name": "Alice" }
let { name: n } = data
print(n)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("Alice"));
}

#[test]
fn test_map_destructuring_nested() {
    let code = r#"
let data = map { "user": { "name": "Bob" } }
let { user: { name } } = data
print(name)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("Bob"));
}

#[test]
fn test_map_destructuring_struct() {
    let code = r#"
struct User { name: String }
let u = User { name: "Eve" }
let { name } = u
print(name)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("Eve"));
}

#[test]
fn test_map_destructuring_missing_key() {
    let code = r#"
let data = map { "name": "Alice" }
let { missing } = data
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail on missing key");
    assert!(
        stderr.contains("Pattern destructuring failed")
            || stderr.contains("error")
            || stderr.contains("Error"),
        "Should report a destructuring error: {stderr}"
    );
}

#[test]
fn test_map_destructuring_in_match() {
    let code = r##"
let data = map { "x": 1, "y": 2 }
match data {
    { x, y } => print("#{x},#{y}"),
    _ => print("no match")
}
"##;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("1,2"));
}

// ============================================================================
// Rest/Spread Patterns
// ============================================================================

#[test]
fn test_array_exact_destructuring() {
    let code = r#"
let [a, b, c] = [1, 2, 3]
print(b)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("2"));
}

#[test]
fn test_array_rest_pattern() {
    let code = r#"
let [first, ...rest] = [1, 2, 3, 4]
print(first)
print(len(rest))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Array rest pattern should work");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(lines[1], "3");
}

#[test]
fn test_array_rest_empty() {
    let code = r#"
let [a, ...rest] = [1]
print(a)
print(len(rest))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(lines[1], "0");
}

#[test]
fn test_map_rest_pattern() {
    let code = r#"
let { name, ...other } = map { "name": "Alice", "age": 30, "city": "NYC" }
print(name)
print(other["age"])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Map rest pattern should work");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "Alice");
    assert_eq!(lines[1], "30");
}

#[test]
fn test_array_rest_with_multiple_leading() {
    let code = r#"
let [a, b, ...rest] = [10, 20, 30, 40, 50]
print(a)
print(b)
print(len(rest))
print(rest[0])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "10");
    assert_eq!(lines[1], "20");
    assert_eq!(lines[2], "3");
    assert_eq!(lines[3], "30");
}

// ============================================================================
// For-Loop Destructuring
// ============================================================================

#[test]
fn test_for_loop_entries_iteration() {
    // entries() returns [{key, value}] maps; iterate and read key/value fields
    let code = r##"
import { entries } from "std/collections"
let data = map { "a": 1, "b": 2 }
for entry in entries(data) {
    let k = entry["key"]
    let v = entry["value"]
    print("#{k}=#{v}")
}
"##;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "For-loop entries iteration should work");
    // Map order is not guaranteed, so check both are present
    assert!(stdout.contains("a=1"));
    assert!(stdout.contains("b=2"));
}

#[test]
fn test_for_loop_map_destructuring() {
    let code = r#"
let users = [map { "name": "Alice" }, map { "name": "Bob" }]
for { name } in users {
    print(name)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "For-loop map destructuring should work");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "Alice");
    assert_eq!(lines[1], "Bob");
}

#[test]
fn test_for_loop_tuple_destructuring() {
    let code = r##"
let pairs = [[1, "one"], [2, "two"], [3, "three"]]
for [num, word] in pairs {
    print("#{num}: #{word}")
}
"##;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1: one");
    assert_eq!(lines[1], "2: two");
    assert_eq!(lines[2], "3: three");
}

// ============================================================================
// Destructuring in Function Parameters
// ============================================================================

#[test]
fn test_destructured_map_param() {
    let code = r#"
fn greet({ name, email }) {
    return name + " <" + email + ">"
}
print(greet(map { "name": "Alice", "email": "a@b.com" }))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Destructured map param should work");
    assert!(stdout.trim().contains("Alice <a@b.com>"));
}

#[test]
fn test_destructured_map_param_with_type() {
    let code = r#"
fn greet({ name, email }: Map) -> String {
    return name + " <" + email + ">"
}
print(greet(map { "name": "Bob", "email": "b@b.com" }))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Destructured map param with type should work");
    assert!(stdout.trim().contains("Bob <b@b.com>"));
}

#[test]
fn test_destructured_array_param() {
    let code = r#"
fn sum_first_two([a, b, ...rest]) {
    return a + b
}
print(sum_first_two([10, 20, 30]))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Destructured array param should work");
    assert!(stdout.trim().contains("30"));
}

#[test]
fn test_destructured_param_with_regular_params() {
    let code = r#"
fn process(id, { name }) {
    return str(id) + ": " + name
}
print(process(42, map { "name": "Alice" }))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Destructured param mixed with regular params should work"
    );
    assert!(stdout.trim().contains("42: Alice"));
}

// ============================================================================
// Higher-Order Functions: filter, transform
// ============================================================================

#[test]
fn test_filter_basic() {
    let code = r#"
fn is_even(x) {
    return x % 2 == 0
}

let nums = [1, 2, 3, 4, 5, 6]
let evens = filter(nums, is_even)
print(len(evens))
for n in evens {
    print(n)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "filter should work");
    assert!(stdout.contains("3"), "Should have 3 even numbers");
    assert!(stdout.contains("2"), "Should contain 2");
    assert!(stdout.contains("4"), "Should contain 4");
    assert!(stdout.contains("6"), "Should contain 6");
}

#[test]
fn test_filter_empty_result() {
    let code = r#"
fn is_negative(x) {
    return x < 0
}

let nums = [1, 2, 3]
let negatives = filter(nums, is_negative)
print(len(negatives))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "filter with no matches should work");
    assert!(stdout.contains("0"), "Should have 0 elements");
}

#[test]
fn test_filter_all_match() {
    let code = r#"
fn is_positive(x) {
    return x > 0
}

let nums = [1, 2, 3]
let positives = filter(nums, is_positive)
print(len(positives))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "filter with all matches should work");
    assert!(stdout.contains("3"), "Should have 3 elements");
}

#[test]
fn test_transform_basic() {
    let code = r#"
fn double(x) {
    return x * 2
}

let nums = [1, 2, 3]
let doubled = transform(nums, double)
for n in doubled {
    print(n)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "transform should work");
    assert!(stdout.contains("2"), "Should contain 2");
    assert!(stdout.contains("4"), "Should contain 4");
    assert!(stdout.contains("6"), "Should contain 6");
}

#[test]
fn test_transform_to_string() {
    let code = r#"
fn to_greeting(name) {
    return "Hello, " + name + "!"
}

let names = ["Alice", "Bob"]
let greetings = transform(names, to_greeting)
for g in greetings {
    print(g)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "transform with strings should work");
    assert!(
        stdout.contains("Hello, Alice!"),
        "Should contain Alice greeting"
    );
    assert!(
        stdout.contains("Hello, Bob!"),
        "Should contain Bob greeting"
    );
}

#[test]
fn test_transform_empty_array() {
    let code = r#"
fn double(x) {
    return x * 2
}

let nums = []
let doubled = transform(nums, double)
print(len(doubled))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "transform on empty array should work");
    assert!(stdout.contains("0"), "Should have 0 elements");
}

#[test]
fn test_filter_and_transform_chained() {
    let code = r#"
fn is_even(x) {
    return x % 2 == 0
}

fn double(x) {
    return x * 2
}

let nums = [1, 2, 3, 4, 5]
let evens = filter(nums, is_even)
let doubled = transform(evens, double)
for n in doubled {
    print(n)
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "filter then transform should work");
    assert!(stdout.contains("4"), "Should contain 4 (2*2)");
    assert!(stdout.contains("8"), "Should contain 8 (4*2)");
}

// ============================================================================
// Round with Decimals
// ============================================================================

#[test]
fn test_round_without_decimals() {
    let code = r#"
print(round(3.7))
print(round(3.2))
print(round(-2.5))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "round without decimals should work");
    assert!(stdout.contains("4"), "Should round 3.7 to 4");
    assert!(stdout.contains("3"), "Should round 3.2 to 3");
    assert!(
        stdout.contains("-2") || stdout.contains("-3"),
        "Should round -2.5"
    );
}

#[test]
fn test_round_with_decimals() {
    let code = r#"
print(round(3.14159, 2))
print(round(3.14159, 4))
print(round(2.5, 0))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "round with decimals should work");
    assert!(stdout.contains("3.14"), "Should round to 3.14");
    assert!(stdout.contains("3.1416"), "Should round to 3.1416");
}

#[test]
fn test_round_with_zero_decimals() {
    let code = r#"
let result = round(3.7, 0)
print(result)
// Verify it's a float by doing float math
let check = result + 0.5
print(check)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "round with 0 decimals should work");
    assert!(stdout.contains("4"), "Should round to 4");
    assert!(
        stdout.contains("4.5"),
        "Should be able to do float math (4 + 0.5 = 4.5)"
    );
}

// ============================================================================
// First/Last with Default
// ============================================================================

#[test]
fn test_first_without_default() {
    let code = r#"
import { first } from "std/collections"
let nums = [10, 20, 30]
let result = first(nums)
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "first without default should work");
    assert!(stdout.contains("10"), "Should display 10");
}

#[test]
fn test_first_with_default_value_exists() {
    let code = r#"
import { first } from "std/collections"
let nums = [10, 20, 30]
let result = first(nums, -1)
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "first with default should return value");
    assert!(stdout.contains("10"), "Should return 10 directly");
    assert!(!stdout.contains("Some"), "Should not return Option");
}

#[test]
fn test_first_with_default_empty_array() {
    let code = r#"
import { first } from "std/collections"
let nums = []
let result = first(nums, -1)
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "first with default on empty array should return default"
    );
    assert!(stdout.contains("-1"), "Should return default -1");
}

#[test]
fn test_last_without_default() {
    let code = r#"
import { last } from "std/collections"
let nums = [10, 20, 30]
let result = last(nums)
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "last without default should work");
    assert!(stdout.contains("30"), "Should display 30");
}

#[test]
fn test_last_with_default_value_exists() {
    let code = r#"
import { last } from "std/collections"
let nums = [10, 20, 30]
let result = last(nums, -1)
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "last with default should return value");
    assert!(stdout.contains("30"), "Should return 30 directly");
    assert!(!stdout.contains("Some"), "Should not return Option");
}

#[test]
fn test_last_with_default_empty_array() {
    let code = r#"
import { last } from "std/collections"
let nums = []
let result = last(nums, -1)
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "last with default on empty array should return default"
    );
    assert!(stdout.contains("-1"), "Should return default -1");
}

// ============================================================================
// Pipe Operator (|>) Tests
// ============================================================================

#[test]
fn test_pipe_basic_builtin() {
    let code = r#"
let x = 5 |> str
print(x)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "pipe with builtin should succeed");
    assert!(stdout.contains("5"), "Should convert 5 to string");
}

#[test]
fn test_pipe_with_args() {
    let code = r#"
import { split } from "std/string"
let parts = "a,b,c" |> split(",")
print(parts)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "pipe with extra args should succeed");
    assert!(
        stdout.contains("a") && stdout.contains("b") && stdout.contains("c"),
        "Should split into parts: {}",
        stdout
    );
}

#[test]
fn test_pipe_chained() {
    let code = r#"
import { trim, to_lower } from "std/string"
let result = "  Hello World  " |> trim |> to_lower
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "chained pipes should succeed");
    assert!(
        stdout.contains("hello world"),
        "Should trim and lowercase: {}",
        stdout
    );
}

#[test]
fn test_pipe_multi_arg_chain() {
    let code = r#"
import { split, join } from "std/string"
let result = "a,b,c" |> split(",") |> join("-")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "multi-arg chain should succeed");
    assert!(
        stdout.contains("a-b-c"),
        "Should split then rejoin: {}",
        stdout
    );
}

#[test]
fn test_pipe_user_defined_function() {
    let code = r#"
fn double(x) { return x * 2 }
let result = 5 |> double
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "pipe with user function should succeed");
    assert!(stdout.contains("10"), "Should double 5 to 10: {}", stdout);
}

#[test]
fn test_pipe_long_chain() {
    let code = r#"
import { split, join, trim, to_lower } from "std/string"
let result = "  Hello, World  " |> trim |> to_lower |> split(",") |> join(" and")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "long pipe chain should succeed");
    assert!(
        stdout.contains("hello") && stdout.contains("and"),
        "Should process through full chain: {}",
        stdout
    );
}

#[test]
fn test_pipe_with_len() {
    let code = r#"
let result = "hello" |> len
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "pipe with len should succeed");
    assert!(stdout.contains("5"), "Should get length 5: {}", stdout);
}

#[test]
fn test_pipe_error_invalid_rhs() {
    let code = r#"
let result = 5 |> 3
"#;
    let (_, _, exit_code) = run_ntnt_code(code);
    assert_ne!(
        exit_code, 0,
        "pipe with non-function RHS should produce a parse error"
    );
}

// ============================================================================
// Route Pattern Auto-Detection Tests
// ============================================================================

#[test]
fn test_route_auto_detect_single_param() {
    let code = r#"
import { json } from "std/http/server"
fn get_user(req) { return json(map { "ok": true }) }

// {id} should be auto-detected as a route parameter, not interpolated
get("/users/{id}", get_user)
print("registered")
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "route auto-detection should handle {{id}} without raw string.\nstderr: {}",
        stderr
    );
    assert!(
        stdout.contains("registered"),
        "Should register route successfully: {}",
        stdout
    );
}

#[test]
fn test_route_auto_detect_multiple_params() {
    let code = r#"
import { json } from "std/http/server"
fn handler(req) { return json(map { "ok": true }) }

// Multiple {param} placeholders in one route
post("/api/{category}/items/{id}", handler)
print("registered")
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "route auto-detection should handle multiple params.\nstderr: {}",
        stderr
    );
    assert!(stdout.contains("registered"));
}

#[test]
fn test_route_auto_detect_all_http_methods() {
    let code = r#"
import { json } from "std/http/server"
fn handler(req) { return json(map { "ok": true }) }

get("/items/{id}", handler)
post("/items/{id}", handler)
put("/items/{id}", handler)
delete("/items/{id}", handler)
patch("/items/{id}", handler)
print("all methods registered")
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "all HTTP methods should support auto-detection.\nstderr: {}",
        stderr
    );
    assert!(stdout.contains("all methods registered"));
}

#[test]
fn test_route_auto_detect_with_raw_string_still_works() {
    let code = r#"
import { json } from "std/http/server"
fn handler(req) { return json(map { "ok": true }) }

// Raw strings should still work (backward compatibility)
get(r"/users/{id}", handler)
print("raw string route registered")
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "raw string routes should still work");
    assert!(stdout.contains("raw string route registered"));
}

#[test]
fn test_route_auto_detect_plain_string_no_params() {
    let code = r#"
import { json } from "std/http/server"
fn handler(req) { return json(map { "ok": true }) }

// Plain strings without params should work as before
get("/", handler)
get("/about", handler)
print("plain routes registered")
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "plain string routes should work");
    assert!(stdout.contains("plain routes registered"));
}

#[test]
fn test_route_auto_detect_no_false_positive_outside_route() {
    // #{name} outside a route call should still be interpolation
    let code = r##"
let name = "world"
let greeting = "hello #{name}"
print(greeting)
"##;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "interpolation outside routes should work normally"
    );
    assert!(
        stdout.contains("hello world"),
        "String interpolation should still work outside route calls: {}",
        stdout
    );
}

// ============================================================================
// SQLite integration tests
// ============================================================================

#[test]
fn test_sqlite_connect_and_query() {
    let code = r#"
import { connect, query, execute, close } from "std/db/sqlite"

match connect(":memory:") {
    Ok(db) => {
        execute(db, "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)", [])
        execute(db, "INSERT INTO test (name) VALUES (?)", ["Alice"])
        execute(db, "INSERT INTO test (name) VALUES (?)", ["Bob"])
        match query(db, "SELECT * FROM test ORDER BY id", []) {
            Ok(rows) => {
                print(len(rows))
                print(rows[0]["name"])
                print(rows[1]["name"])
            },
            Err(e) => print("ERROR: " + e)
        }
        close(db)
    },
    Err(e) => print("CONNECT ERROR: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("2"), "Should have 2 rows: {}", stdout);
    assert!(stdout.contains("Alice"), "Should contain Alice: {}", stdout);
    assert!(stdout.contains("Bob"), "Should contain Bob: {}", stdout);
}

#[test]
fn test_sqlite_query_one() {
    let code = r#"
import { connect, query_one, execute, close } from "std/db/sqlite"

match connect(":memory:") {
    Ok(db) => {
        execute(db, "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)", [])
        execute(db, "INSERT INTO test (name) VALUES (?)", ["Alice"])

        match query_one(db, "SELECT * FROM test WHERE id = ?", [1]) {
            Ok(row) => print(row["name"]),
            Err(e) => print("ERROR: " + e)
        }

        match query_one(db, "SELECT * FROM test WHERE id = ?", [999]) {
            Ok(row) => print("missing:" + str(row)),
            Err(e) => print("ERROR: " + e)
        }

        close(db)
    },
    Err(e) => print("CONNECT ERROR: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("Alice"), "Should find Alice: {}", stdout);
    assert!(
        stdout.contains("missing:"),
        "Missing row should return value: {}",
        stdout
    );
}

#[test]
fn test_sqlite_transaction() {
    let code = r#"
import { connect, query, execute, close, begin, commit, rollback } from "std/db/sqlite"

match connect(":memory:") {
    Ok(db) => {
        execute(db, "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)", [])

        // Insert and rollback
        begin(db)
        execute(db, "INSERT INTO test (name) VALUES (?)", ["Rolled Back"])
        rollback(db)

        match query(db, "SELECT * FROM test", []) {
            Ok(rows) => print("after_rollback:" + str(len(rows))),
            Err(e) => print("ERROR: " + e)
        }

        // Insert and commit
        begin(db)
        execute(db, "INSERT INTO test (name) VALUES (?)", ["Committed"])
        commit(db)

        match query(db, "SELECT * FROM test", []) {
            Ok(rows) => print("after_commit:" + str(len(rows))),
            Err(e) => print("ERROR: " + e)
        }

        close(db)
    },
    Err(e) => print("CONNECT ERROR: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "stderr: {}", stderr);
    assert!(
        stdout.contains("after_rollback:0"),
        "Rollback should remove row: {}",
        stdout
    );
    assert!(
        stdout.contains("after_commit:1"),
        "Commit should keep row: {}",
        stdout
    );
}

#[test]
fn test_sqlite_parameterized_types() {
    let code = r#"
import { connect, query, execute, close } from "std/db/sqlite"

match connect(":memory:") {
    Ok(db) => {
        execute(db, "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT, score REAL, active INTEGER)", [])
        execute(db, "INSERT INTO test (name, score, active) VALUES (?, ?, ?)", ["Alice", 95.5, true])

        match query(db, "SELECT * FROM test", []) {
            Ok(rows) => {
                let row = rows[0]
                print(row["name"])
                print(row["score"])
            },
            Err(e) => print("ERROR: " + e)
        }

        close(db)
    },
    Err(e) => print("CONNECT ERROR: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("Alice"), "name should be Alice: {}", stdout);
    assert!(stdout.contains("95.5"), "score should be 95.5: {}", stdout);
}

// ============================================================================
// Error Message Tests (Phase 7.6)
// ============================================================================

#[test]
fn test_undefined_variable_suggestion() {
    let code = r#"
let users = [1, 2, 3]
print(usres)
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail with undefined variable");
    assert!(
        stderr.contains("E006"),
        "Should contain error code E006: {}",
        stderr
    );
    assert!(
        stderr.contains("usres"),
        "Should mention the misspelled name: {}",
        stderr
    );
    assert!(
        stderr.contains("users"),
        "Should suggest 'users': {}",
        stderr
    );
}

#[test]
fn test_undefined_function_suggestion() {
    let code = r#"
prnt("hello")
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail with undefined variable");
    assert!(
        stderr.contains("E006") || stderr.contains("E007"),
        "Should contain error code: {}",
        stderr
    );
    assert!(
        stderr.contains("prnt"),
        "Should mention the misspelled name: {}",
        stderr
    );
    assert!(
        stderr.contains("print"),
        "Should suggest 'print': {}",
        stderr
    );
}

#[test]
fn test_arity_mismatch_shows_function_name() {
    let code = r#"
fn add(a, b) {
    return a + b
}
print(add(1, 2, 3))
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail with arity mismatch");
    assert!(
        stderr.contains("E008"),
        "Should contain error code E008: {}",
        stderr
    );
    assert!(
        stderr.contains("add"),
        "Should mention function name 'add': {}",
        stderr
    );
    assert!(
        stderr.contains("expected 2"),
        "Should show expected count: {}",
        stderr
    );
    assert!(
        stderr.contains("got 3"),
        "Should show actual count: {}",
        stderr
    );
}

#[test]
fn test_parser_error_has_error_code() {
    let code = r#"
let x = 10
if x > 5 {
    print("hello"
}
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail with parser error");
    assert!(
        stderr.contains("E002"),
        "Should contain error code E002: {}",
        stderr
    );
}

#[test]
fn test_no_suggestion_for_distant_name() {
    let code = r#"
let users = [1, 2, 3]
print(completely_wrong_name)
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail with undefined variable");
    assert!(
        !stderr.contains("Did you mean"),
        "Should NOT suggest anything for distant names: {}",
        stderr
    );
}

// ===========================================================================
// Method-miss bridge hints (DD-063 Rec 4b)
// ===========================================================================

#[test]
fn test_unknown_method_gets_alias_suggestion_and_bridge_hint() {
    let code = r#"
let s = "hi"
print(s.length())
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0);
    assert!(stderr.contains("error[E007]"), "stderr: {}", stderr);
    assert!(stderr.contains("Did you mean 'len'"), "stderr: {}", stderr);
    assert!(
        stderr.contains("free functions") && stderr.contains("len(s)"),
        "missing bridge hint: {}",
        stderr
    );
}

#[test]
fn test_unknown_method_suggests_user_function() {
    let code = r#"
fn greet(u) {
    return "hello " + u
}
let u = "world"
print(u.greeet())
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0);
    assert!(
        stderr.contains("Did you mean 'greet'"),
        "user functions should be suggestion candidates: {}",
        stderr
    );
}

#[test]
fn test_size_alias_hints_len() {
    let code = r#"
let nums = [1, 2, 3]
print(nums.size())
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0);
    assert!(
        stderr.contains("Did you mean 'len'"),
        "alias table should map size->len: {}",
        stderr
    );
    assert!(
        stderr.contains("len(nums)"),
        "hint should show receiver: {}",
        stderr
    );
}

#[test]
fn test_ufcs_dispatch_still_works() {
    let code = r#"
let s = "hi"
let arr = [1, 2]
print(s.len())
print(len(arr.push(3)))
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "UFCS positive control failed: {}", stderr);
}

#[test]
fn test_module_method_miss_suggests_export() {
    let code = r#"
import "std/string" as strutil
print(strutil.trimm("  x  "))
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0);
    assert!(
        stderr.contains("has no function 'trimm'"),
        "module miss message changed: {}",
        stderr
    );
    assert!(
        stderr.contains("Did you mean 'trim'"),
        "module miss should suggest nearest export: {}",
        stderr
    );
}

// ===========================================================================
// ? operator tests
// ===========================================================================

#[test]
fn test_try_operator_unwraps_ok() {
    let code = r#"
fn get_value() {
    return Ok(42)
}

fn main() {
    let val = get_value()?
    print(val)
}

main()
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("42"), "Should print 42: stdout={}", stdout);
}

#[test]
fn test_try_operator_unwraps_some() {
    let code = r#"
fn find_item() {
    return Some(99)
}

fn main() {
    let val = find_item()?
    print(val)
}

main()
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("99"), "Should print 99: stdout={}", stdout);
}

#[test]
fn test_try_operator_early_returns_err() {
    let code = r#"
fn failing() {
    return Err("something went wrong")
}

fn main() {
    let val = failing()?
    print("should not reach here")
    return Ok("done")
}

let result = main()
print(result)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        !stdout.contains("should not reach here"),
        "Should have early-returned: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("error:"),
        "Should print the error value: stdout={}",
        stdout
    );
}

#[test]
fn test_try_operator_early_returns_none() {
    let code = r#"
fn find_nothing() {
    return None
}

fn main() {
    let val = find_nothing()?
    print("should not reach here")
    return Some("done")
}

let result = main()
print(result)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        !stdout.contains("should not reach here"),
        "Should have early-returned: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("none"),
        "Should print none: stdout={}",
        stdout
    );
}

#[test]
fn test_try_operator_passthrough_non_result() {
    let code = r#"
fn get_number() {
    return 42
}

fn main() {
    let val = get_number()?
    print(val)
}

main()
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Should succeed (passthrough): stderr={}",
        stderr
    );
    assert!(stdout.contains("42"), "Should print 42: stdout={}", stdout);
}

#[test]
fn test_try_operator_chained() {
    let code = r#"
fn step1() {
    return Ok(Ok(10))
}

fn main() {
    let inner = step1()?
    let val = inner?
    print(val)
}

main()
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("10"), "Should print 10: stdout={}", stdout);
}

// ===========================================================================
// otherwise keyword tests
// ===========================================================================

#[test]
fn test_otherwise_unwraps_ok() {
    let code = r#"
fn main() {
    let x = Ok(42) otherwise { return "fallback" }
    print(x)
}

main()
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("42"), "Should print 42: stdout={}", stdout);
}

#[test]
fn test_otherwise_unwraps_some() {
    let code = r#"
fn main() {
    let x = Some("hello") otherwise { return "fallback" }
    print(x)
}

main()
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("hello"),
        "Should print hello: stdout={}",
        stdout
    );
}

#[test]
fn test_otherwise_executes_on_err() {
    let code = r##"
fn main() {
    let x = Err("fail") otherwise {
        print("error handled: #{err}")
        return "default"
    }
    print("should not reach here")
}

let result = main()
print("result: #{result}")
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("error handled: fail"),
        "Should print error message with err bound: stdout={}",
        stdout
    );
    assert!(
        !stdout.contains("should not reach here"),
        "Should have diverged: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("result: default"),
        "Should return default: stdout={}",
        stdout
    );
}

#[test]
fn test_otherwise_executes_on_none() {
    let code = r#"
fn main() {
    let x = None otherwise {
        return "nothing found"
    }
    print("should not reach here")
}

let result = main()
print(result)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("nothing found"),
        "Should print nothing found: stdout={}",
        stdout
    );
    assert!(
        !stdout.contains("should not reach here"),
        "Should have diverged: stdout={}",
        stdout
    );
}

#[test]
fn test_return_otherwise_unwraps_ok() {
    let code = r#"
fn fetch() {
    return Ok(42) otherwise { 0 }
}

print(fetch())
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("42"), "Should print 42: stdout={}", stdout);
}

#[test]
fn test_return_otherwise_executes_on_err() {
    let code = r##"
fn fetch() {
    return Err("fail") otherwise {
        print("handled: #{err}")
        "fallback"
    }
}

print(fetch())
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("handled: fail"),
        "Should print bound err: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("fallback"),
        "Should return fallback value: stdout={}",
        stdout
    );
}

#[test]
fn test_return_otherwise_executes_on_none() {
    let code = r#"
fn fetch() {
    return None otherwise { "empty" }
}

print(fetch())
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("empty"),
        "Should return fallback value: stdout={}",
        stdout
    );
}

#[test]
fn test_return_otherwise_without_expression_has_targeted_parser_error() {
    let code = r#"
fn fetch() {
    return otherwise { 7 }
}
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_parse(code);
    assert_ne!(exit_code, 0, "Should fail to parse");
    assert!(
        stderr.contains("Expected return expression before 'otherwise'"),
        "Should surface the targeted parser error: stderr={}",
        stderr
    );
}

#[test]
fn test_return_otherwise_catches_runtime_error() {
    let code = r#"
fn fetch() {
    return 1 / 0 otherwise {
        print(err)
        7
    }
}

print(fetch())
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("Division by zero")
            || stdout.contains("division by zero")
            || stdout.contains("divide by zero"),
        "Should expose runtime error via err: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("7"),
        "Should return fallback value: stdout={}",
        stdout
    );
}

#[test]
fn test_module_level_map_literal_parses() {
    let code = r#"
let STATUS_LABELS = map { "active": "Active", "archived": "Archived" }

print(STATUS_LABELS["active"])
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("Active"),
        "Should print map value: stdout={}",
        stdout
    );
}

#[test]
fn test_semicolon_statement_separator_parses() {
    let code = r#"
fn f(x) { let a = 1; return a }
print(f(0))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("1"), "Should print 1: stdout={}", stdout);
}

#[test]
fn test_otherwise_err_is_bound() {
    let code = r##"
fn main() {
    let x = Err("db connection failed") otherwise {
        print("caught: #{err}")
        return -1
    }
}

main()
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("caught: db connection failed"),
        "Should have err bound to error value: stdout={}",
        stdout
    );
}

#[test]
fn test_otherwise_non_diverging_block_errors() {
    let code = r#"
fn main() {
    let x = Err("fail") otherwise {
        print("error")
    }
}

main()
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail: non-diverging otherwise");
    assert!(
        stderr.contains("otherwise block must diverge"),
        "Should say must diverge: stderr={}",
        stderr
    );
}

#[test]
fn test_otherwise_single_expression_form() {
    let code = r#"
fn main() {
    let x = Err("fail") otherwise return "handled"
    print("should not reach here")
}

let result = main()
print(result)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("handled"),
        "Should print handled: stdout={}",
        stdout
    );
    assert!(
        !stdout.contains("should not reach here"),
        "Should have diverged: stdout={}",
        stdout
    );
}

#[test]
fn test_otherwise_with_break_in_loop() {
    let code = r##"
let items = [Ok(1), Ok(2), Err("bad"), Ok(4)]
let mut sum = 0

for item in items {
    let val = item otherwise {
        print("breaking on error: #{err}")
        break
    }
    sum = sum + val
}

print("sum: #{sum}")
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("breaking on error: bad"),
        "Should print break message: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("sum: 3"),
        "Should sum first two values: stdout={}",
        stdout
    );
}

#[test]
fn test_otherwise_with_continue_in_loop() {
    let code = r##"
let items = [Ok(1), Err("skip"), Ok(3), Err("skip2"), Ok(5)]
let mut sum = 0

for item in items {
    let val = item otherwise {
        continue
    }
    sum = sum + val
}

print("sum: #{sum}")
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("sum: 9"),
        "Should sum Ok values (1+3+5=9): stdout={}",
        stdout
    );
}

#[test]
fn test_otherwise_passthrough_non_result() {
    let code = r#"
fn main() {
    let x = 42 otherwise { return "fallback" }
    print(x)
}

main()
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Should succeed (passthrough): stderr={}",
        stderr
    );
    assert!(stdout.contains("42"), "Should print 42: stdout={}", stdout);
}

// ============================================================================
// Anonymous Functions / Closures (Phase 7.3)
// ============================================================================

#[test]
fn test_closure_single_expression() {
    let code = r#"
let double = fn(x) { x * 2 }
print(double(5))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("10"),
        "double(5) should be 10: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_multi_statement() {
    let code = r#"
let process = fn(x) {
    let y = x + 10
    return y * 2
}
print(process(5))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("30"),
        "process(5) should be 30: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_no_params() {
    let code = r#"
let greet = fn() { "hello" }
print(greet())
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("hello"),
        "greet() should return hello: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_multiple_params() {
    let code = r#"
let add = fn(a, b) { a + b }
print(add(3, 4))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("7"),
        "add(3,4) should be 7: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_typed_params() {
    let code = r#"
let multiply = fn(a: Int, b: Int) -> Int { a * b }
print(multiply(6, 7))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("42"),
        "multiply(6,7) should be 42: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_capture() {
    let code = r#"
let n = 10
let add_n = fn(x) { x + n }
print(add_n(5))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("15"),
        "add_n(5) should be 15: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_nested() {
    let code = r#"
let make_adder = fn(x) {
    return fn(y) { x + y }
}
let add5 = make_adder(5)
print(add5(10))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("15"),
        "add5(10) should be 15: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_with_filter() {
    let code = r#"
let nums = [1, -2, 3, -4, 5]
let positives = filter(nums, fn(x) { x > 0 })
print(positives)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("1"), "Should contain 1: stdout={}", stdout);
    assert!(stdout.contains("3"), "Should contain 3: stdout={}", stdout);
    assert!(stdout.contains("5"), "Should contain 5: stdout={}", stdout);
    assert!(
        !stdout.contains("-2"),
        "Should not contain -2: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_with_transform() {
    let code = r#"
let nums = [1, 2, 3]
let doubled = transform(nums, fn(x) { x * 2 })
print(doubled)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("2"), "Should contain 2: stdout={}", stdout);
    assert!(stdout.contains("4"), "Should contain 4: stdout={}", stdout);
    assert!(stdout.contains("6"), "Should contain 6: stdout={}", stdout);
}

#[test]
fn test_closure_immediate_invocation() {
    let code = r#"
let result = fn(x) { x + 1 }(5)
print(result)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("6"),
        "fn(x){{x+1}}(5) should be 6: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_as_callback() {
    let code = r#"
fn run_callback(cb) {
    cb()
}
run_callback(fn() { print("callback executed") })
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("callback executed"),
        "Should print callback message: stdout={}",
        stdout
    );
}

#[test]
fn test_closure_stored_then_used() {
    let code = r#"
let is_positive = fn(x) { x > 0 }
let data = [-3, -1, 0, 2, 4]
let result = filter(data, is_positive)
print(result)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("2"), "Should contain 2: stdout={}", stdout);
    assert!(stdout.contains("4"), "Should contain 4: stdout={}", stdout);
}

// ============================================================================
// get_index — Safe Array Index Access
// ============================================================================

#[test]
fn test_get_index_returns_option() {
    let code = r#"
import { get_index } from "std/collections"
let arr = [10, 20, 30]
print(get_index(arr, 0))
print(get_index(arr, 2))
print(get_index(arr, 5))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("10"),
        "Index 0 should be 10: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("30"),
        "Index 2 should be 30: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("none"),
        "Index 5 should be none: stdout={}",
        stdout
    );
}

#[test]
fn test_get_index_with_default() {
    let code = r#"
import { get_index } from "std/collections"
let arr = [10, 20, 30]
print(get_index(arr, 1, 0))
print(get_index(arr, 10, 0))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("20"),
        "Index 1 with default should be 20: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("0"),
        "Index 10 with default should be 0: stdout={}",
        stdout
    );
}

#[test]
fn test_get_index_negative() {
    let code = r#"
import { get_index } from "std/collections"
let arr = [10, 20, 30]
print(get_index(arr, -1))
print(get_index(arr, -3))
print(get_index(arr, -5))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("30"), "-1 should be 30: stdout={}", stdout);
    assert!(stdout.contains("10"), "-3 should be 10: stdout={}", stdout);
    assert!(
        stdout.contains("none"),
        "-5 should be none: stdout={}",
        stdout
    );
}

#[test]
fn test_get_index_with_otherwise() {
    let code = r##"
import { get_index } from "std/collections"

fn extract(arr) {
    let a = get_index(arr, 0) otherwise return "empty"
    let b = get_index(arr, 1) otherwise return "only one: #{a}"
    return "#{a} and #{b}"
}

print(extract([]))
print(extract(["hello"]))
print(extract(["hello", "world"]))
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("empty"), "Empty array: stdout={}", stdout);
    assert!(
        stdout.contains("only one: hello"),
        "Single element: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("hello and world"),
        "Two elements: stdout={}",
        stdout
    );
}

#[test]
fn test_get_index_empty_array() {
    let code = r#"
import { get_index } from "std/collections"
print(get_index([], 0))
print(get_index([], 0, "default"))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("none"),
        "Empty array index 0 should be none: stdout={}",
        stdout
    );
    assert!(
        stdout.contains("default"),
        "Empty array with default: stdout={}",
        stdout
    );
}

// ============================================================================
// If-Expressions (Phase 7.14)
// ============================================================================

#[test]
fn test_if_expr_true_branch() {
    let code = r#"
let x = if true { 1 } else { 2 }
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("1"),
        "True branch should return 1: stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_false_branch() {
    let code = r#"
let x = if false { 1 } else { 2 }
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("2"),
        "False branch should return 2: stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_with_comparison() {
    let code = r#"
let x = if 5 > 3 { "yes" } else { "no" }
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("yes"),
        "5 > 3 should select 'yes': stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_else_if_chain() {
    let code = r#"
let x = if 0 > 0 { "positive" } else if 0 == 0 { "zero" } else { "negative" }
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("zero"),
        "0 == 0 should select 'zero': stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_in_function_call() {
    let code = r#"
print(if true { "a" } else { "b" })
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(stdout.contains("a"), "Should print 'a': stdout={}", stdout);
}

#[test]
fn test_if_expr_nested() {
    let code = r#"
let x = if true { if false { 1 } else { 2 } } else { 3 }
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("2"),
        "Nested if should return 2: stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_with_variables() {
    let code = r#"
let n = 10
let x = if n > 5 { n * 2 } else { n }
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("20"),
        "10 > 5 so n*2 = 20: stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_string_result() {
    let code = r#"
let s = if len("hi") > 0 { "non-empty" } else { "empty" }
print(s)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("non-empty"),
        "len('hi') > 0 should select 'non-empty': stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_block_with_let_in_branches() {
    let code = r#"
let x = if true {
    let a = 1
    a + 2
} else {
    let b = 10
    b - 5
}
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("3"),
        "Block branches should allow let bindings: stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_block_ending_in_statement_returns_unit() {
    let code = r#"
let x = if true {
    let a = 1
    let b = a + 1
} else {
    let c = 2
}
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("()"),
        "Block ending in statement should return Unit: stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_nested_blocks() {
    let code = r#"
let x = if true {
    let inner = if false {
        let a = 1
        a
    } else {
        let b = 2
        b
    }
    inner + 3
} else {
    0
}
print(x)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    assert!(
        stdout.contains("5"),
        "Nested block branches should evaluate correctly: stdout={}",
        stdout
    );
}

#[test]
fn test_if_expr_branch_scope_isolated() {
    let code = r#"
let x = if true {
    let a = 1
    a
} else {
    0
}
print(a)
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail with undefined variable");
    assert!(
        stderr.contains("E006"),
        "Should contain error code E006: {}",
        stderr
    );
    assert!(
        stderr.contains("a"),
        "Should mention undefined variable: {}",
        stderr
    );
}

// ============================================================================
// None/Option Comparison Safety
// ============================================================================

#[test]
fn test_none_equality_with_none() {
    let code = r#"
print(None == None)
print(None != None)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "None == None should work: stderr={}", stderr);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true", "None == None should be true");
    assert_eq!(lines[1], "false", "None != None should be false");
}

#[test]
fn test_none_equality_cross_type() {
    let code = r#"
print(42 == None)
print(42 != None)
print("hello" == None)
print(true != None)
print(3.14 == None)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Cross-type None comparison should work: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "false", "42 == None should be false");
    assert_eq!(lines[1], "true", "42 != None should be true");
    assert_eq!(lines[2], "false", "\"hello\" == None should be false");
    assert_eq!(lines[3], "true", "true != None should be true");
    assert_eq!(lines[4], "false", "3.14 == None should be false");
}

#[test]
fn test_some_equality() {
    let code = r#"
print(Some(1) == Some(1))
print(Some(1) == Some(2))
print(Some(1) == None)
print(Some(1) != None)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Some equality should work: stderr={}", stderr);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true", "Some(1) == Some(1) should be true");
    assert_eq!(lines[1], "false", "Some(1) == Some(2) should be false");
    assert_eq!(lines[2], "false", "Some(1) == None should be false");
    assert_eq!(lines[3], "true", "Some(1) != None should be true");
}

#[test]
fn test_result_equality() {
    let code = r#"
print(Ok("x") == Ok("x"))
print(Ok("x") == Ok("y"))
print(Ok(1) == Err("fail"))
print(Err("a") == Err("a"))
print(Err("a") != Err("b"))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Result equality should work: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true", "Ok(\"x\") == Ok(\"x\") should be true");
    assert_eq!(lines[1], "false", "Ok(\"x\") == Ok(\"y\") should be false");
    assert_eq!(lines[2], "false", "Ok(1) == Err(\"fail\") should be false");
    assert_eq!(lines[3], "true", "Err(\"a\") == Err(\"a\") should be true");
    assert_eq!(lines[4], "true", "Err(\"a\") != Err(\"b\") should be true");
}

#[test]
fn test_none_comparison_in_loop() {
    // Simulates the snowgauge pattern: checking array values against None
    let code = r#"
let temps = [Some(32.5), None, Some(28.0), None]
let mut last_valid = None
for i in 0..len(temps) {
    if temps[i] != None {
        last_valid = temps[i]
    }
}
print(last_valid)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "None comparison in loop should work: stderr={}",
        stderr
    );
    assert!(
        stdout.contains("28"),
        "Last valid temp should be 28.0: stdout={}",
        stdout
    );
}

#[test]
fn test_null_coalesce_with_option() {
    let code = r#"
let a = Some(42) ?? 0
let b = None ?? 99
print(a)
print(b)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Null coalesce should work: stderr={}", stderr);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "42", "Some(42) ?? 0 should be 42");
    assert_eq!(lines[1], "99", "None ?? 99 should be 99");
}

// ============================================================================
// JSON Option Serialization
// ============================================================================

#[test]
fn test_json_stringify_none() {
    let code = r#"
import { stringify } from "std/json"
print(stringify(None))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "stringify(None) should work: stderr={}",
        stderr
    );
    assert_eq!(stdout.trim(), "null", "None should serialize to null");
}

#[test]
fn test_json_stringify_some() {
    let code = r#"
import { stringify } from "std/json"
print(stringify(Some(42)))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "stringify(Some(42)) should work: stderr={}",
        stderr
    );
    assert_eq!(stdout.trim(), "42", "Some(42) should serialize to 42");
}

#[test]
fn test_json_stringify_option_array() {
    let code = r#"
import { stringify } from "std/json"
let arr = [Some(1), None, Some(3)]
print(stringify(arr))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "stringify option array should work: stderr={}",
        stderr
    );
    assert_eq!(
        stdout.trim(),
        "[1,null,3]",
        "Mixed Option array should serialize correctly"
    );
}

// ── Feature 7.16: None/null JSON Serialization ──

#[test]
fn test_parse_json_null_is_none() {
    let code = r##"
import { parse_json } from "std/json"
let result = parse_json("null")
match result {
    Ok(val) => {
        match val {
            None => print("GOT_NONE"),
            _ => print("NOT_NONE")
        }
    },
    Err(e) => print("ERROR: #{e}")
}
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "parse_json null should work: stderr={}",
        stderr
    );
    assert_eq!(
        stdout.trim(),
        "GOT_NONE",
        "parse_json(\"null\") should return None"
    );
}

#[test]
fn test_parse_json_object_with_null() {
    let code = r##"
import { parse_json, stringify } from "std/json"
// Build a JSON string with null value via stringify, then re-parse
let json_str = stringify(map { "key": None, "val": 42 })
let result = parse_json(json_str)
match result {
    Ok(data) => {
        match data["key"] {
            None => print("KEY_IS_NONE"),
            _ => print("KEY_NOT_NONE")
        }
    },
    Err(e) => print("ERROR: #{e}")
}
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "parse_json object with null should work: stderr={}",
        stderr
    );
    assert_eq!(
        stdout.trim(),
        "KEY_IS_NONE",
        "null value in JSON object should be None"
    );
}

#[test]
fn test_json_null_roundtrip() {
    let code = r##"
import { parse_json, stringify } from "std/json"
let original = map { "x": None, "y": 42 }
let json_str = stringify(original)
let parsed = parse_json(json_str)
match parsed {
    Ok(data) => {
        match data["x"] {
            None => print("ROUNDTRIP_OK"),
            _ => print("ROUNDTRIP_FAIL")
        }
    },
    Err(e) => print("ERROR: #{e}")
}
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "JSON null roundtrip should work: stderr={}",
        stderr
    );
    assert_eq!(
        stdout.trim(),
        "ROUNDTRIP_OK",
        "None should round-trip through JSON"
    );
}

// ── Feature 7.9: Default Parameter Values ──

#[test]
fn test_default_param_basic() {
    let code = r##"
fn greet(name = "World") {
    return "Hello, #{name}!"
}
print(greet())
print(greet("Alice"))
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "default param should work: stderr={}", stderr);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "Hello, World!");
    assert_eq!(lines[1], "Hello, Alice!");
}

#[test]
fn test_default_param_multiple() {
    let code = r##"
fn paginate(items, page = 1, per_page = 25) {
    return "items=#{items} page=#{page} per_page=#{per_page}"
}
print(paginate("users"))
print(paginate("users", 2))
print(paginate("users", 3, 10))
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "multiple default params should work: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "items=users page=1 per_page=25");
    assert_eq!(lines[1], "items=users page=2 per_page=25");
    assert_eq!(lines[2], "items=users page=3 per_page=10");
}

#[test]
fn test_default_param_prior_param_reference() {
    let code = r##"
fn foo(a = 1, b = a + 1) {
    return "#{a},#{b}"
}
print(foo())
print(foo(10))
print(foo(10, 20))
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "default referencing prior param should work: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1,2");
    assert_eq!(lines[1], "10,11");
    assert_eq!(lines[2], "10,20");
}

#[test]
fn test_default_param_ordering_error() {
    let code = r#"
fn bad(a = 1, b) {
    return a + b
}
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "required param after default should fail");
    assert!(
        stderr.contains("cannot follow a parameter with a default value"),
        "Should report ordering error: stderr={}",
        stderr
    );
}

#[test]
fn test_default_param_too_many_args() {
    let code = r##"
fn greet(name = "World") {
    return "Hello, #{name}!"
}
greet("a", "b")
"##;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "too many args should fail");
    assert!(
        stderr.contains("expected") && stderr.contains("got"),
        "Should report arity error: stderr={}",
        stderr
    );
}

#[test]
fn test_default_param_with_contract() {
    let code = r#"
fn divide(a, b = 1)
    requires b != 0
{
    return a / b
}
print(divide(10))
print(divide(10, 2))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "default param with contract should work: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "10");
    assert_eq!(lines[1], "5");
}

#[test]
fn test_default_param_lambda() {
    let code = r#"
let f = fn(x = 5) { x * 2 }
print(f())
print(f(10))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "lambda default param should work: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "10");
    assert_eq!(lines[1], "20");
}

#[test]
fn test_default_param_with_type_annotation() {
    let code = r#"
fn add(a: Int, b: Int = 10) -> Int {
    return a + b
}
print(add(5))
print(add(5, 20))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "typed default param should work: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "15");
    assert_eq!(lines[1], "25");
}

// ===== Deep Mutation Tests =====

#[test]
fn test_deep_mutation_array_index() {
    let code = r#"
let mut arr = [1, 2, 3]
arr[0] = 10
print(arr[0])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "10");
}

#[test]
fn test_deep_mutation_map_key() {
    let code = r#"
let mut m = map { "a": 1 }
m["a"] = 2
print(m["a"])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "2");
}

#[test]
fn test_deep_mutation_nested_array_of_maps() {
    let code = r#"
let mut users = [map { "name": "Alice", "role": "user" }]
users[0]["role"] = "admin"
print(users[0]["role"])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "admin");
}

#[test]
fn test_deep_mutation_nested_map_of_arrays() {
    let code = r#"
let mut data = map { "items": [1, 2, 3] }
data["items"][1] = 20
print(data["items"][1])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "20");
}

#[test]
fn test_deep_mutation_triple_nesting() {
    let code = r#"
let mut deep = map { "a": map { "b": [10, 20] } }
deep["a"]["b"][0] = 99
print(deep["a"]["b"][0])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "99");
}

#[test]
fn test_deep_mutation_immutable_fails() {
    let code = r#"
let users = [map { "name": "Alice" }]
users[0]["name"] = "Bob"
"#;
    let (_stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail: immutable variable");
}

#[test]
fn test_deep_mutation_out_of_bounds() {
    let code = r#"
let mut arr = [1, 2]
arr[5] = 10
"#;
    let (_stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "Should fail: index out of bounds");
}

#[test]
fn test_deep_mutation_new_map_key() {
    let code = r#"
let mut m = map { "a": 1 }
m["b"] = 2
print(m["b"])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "2");
}

#[test]
fn test_crypto_base64_roundtrip() {
    let code = r#"
import { base64_encode, base64_decode } from "std/crypto"

let encoded = base64_encode("Hello NTNT!")
print(encoded)
let decoded = base64_decode(encoded)
match decoded {
    Ok(val) => print(val)
    Err(e) => print("ERROR: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "base64 roundtrip failed: stderr={}", stderr);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "SGVsbG8gTlROVCE=");
    assert_eq!(lines[1], "Hello NTNT!");
}

#[test]
fn test_crypto_base64url_roundtrip() {
    let code = r#"
import { base64url_encode, base64url_decode } from "std/crypto"

let encoded = base64url_encode("Hello NTNT!")
print(encoded)
let decoded = base64url_decode(encoded)
match decoded {
    Ok(val) => print(val)
    Err(e) => print("ERROR: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "base64url roundtrip failed: stderr={}",
        stderr
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "SGVsbG8gTlROVCE");
    assert_eq!(lines[1], "Hello NTNT!");
}

#[test]
fn test_crypto_aes_roundtrip() {
    let code = r#"
import { aes_generate_key, aes_encrypt, aes_decrypt } from "std/crypto"

let key = aes_generate_key()
let encrypted = aes_encrypt("secret message", key)
match encrypted {
    Ok(ct) => {
        let decrypted = aes_decrypt(ct, key)
        match decrypted {
            Ok(pt) => print(pt)
            Err(e) => print("DECRYPT ERROR: " + e)
        }
    }
    Err(e) => print("ENCRYPT ERROR: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "aes roundtrip failed: stderr={}", stderr);
    assert_eq!(stdout.trim(), "secret message");
}

#[test]
fn oauth_validate_requires_trusted_configuration() {
    let (out, err, status) = run_ntnt_code(
        r#"
import { oauth_validate } from "std/auth"
print(match oauth_validate("", map { "issuer": "urn:issuer", "audience": "service" }) {
    Ok(_) => "unexpected success"
    Err(reason) => reason
})
"#,
    );
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("public_key"), "{out}");
}

#[test]
fn oauth_validate_checks_the_signature_type_and_recipient_before_returning_claims() {
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use serde_json::json;

    let issuer = rcgen::KeyPair::generate().unwrap();
    let signing = EncodingKey::from_ec_der(&issuer.serialize_der());
    let public = issuer.public_key_pem();
    let other_public = rcgen::KeyPair::generate().unwrap().public_key_pem();
    let claims = json!({"iss":"urn:test:issuer", "aud":["orders","stock"], "exp":i64::MAX, "sub":"fixture-user"});
    let mut header = Header::new(Algorithm::ES256);
    header.typ = Some("at+jwt".to_owned());
    let sign = |h: &Header, c: &serde_json::Value| encode(h, c, &signing).unwrap();
    let valid = sign(&header, &claims);
    // All tokens are routine issuer-signed synthetic fixtures. Change just one
    // trust input or claim at a time; no external issuer or network is involved.
    let mut script = String::from(
        r#"
import { oauth_validate } from "std/auth"
fn check(token, pem, issuer, audience, algorithm) {
    let options = map { "public_key": pem, "issuer": issuer, "audience": audience, "algorithm": algorithm }
    return match oauth_validate(token, options) {
        Ok(claims) => claims.sub
        Err(_) => "rejected"
    }
}
"#,
    );
    let mut expected = Vec::new();
    let mut case = |token: &str, pem: &str, iss: &str, aud: &str, alg: &str, outcome| {
        script.push_str(&format!(
            "print(check({}, {}, {}, {}, {}))\n",
            json!(token),
            json!(pem),
            json!(iss),
            json!(aud),
            json!(alg)
        ));
        expected.push(outcome);
    };
    case(
        &valid,
        &public,
        "urn:test:issuer",
        "orders",
        "ES256",
        "fixture-user",
    );
    case(
        &format!("Bearer {valid}"),
        &public,
        "urn:test:issuer",
        "stock",
        "ES256",
        "fixture-user",
    );
    case(
        &valid,
        &other_public,
        "urn:test:issuer",
        "orders",
        "ES256",
        "rejected",
    );
    case(
        &valid,
        &public,
        "urn:test:other",
        "orders",
        "ES256",
        "rejected",
    );
    case(
        &valid,
        &public,
        "urn:test:issuer",
        "other",
        "ES256",
        "rejected",
    );
    case(
        &valid,
        &public,
        "urn:test:issuer",
        "orders",
        "ES384",
        "rejected",
    );
    case(
        &valid,
        &public,
        "urn:test:issuer",
        "orders",
        "HS256",
        "rejected",
    );
    let mut not_access = header.clone();
    not_access.typ = Some("JWT".to_owned());
    case(
        &sign(&not_access, &claims),
        &public,
        "urn:test:issuer",
        "orders",
        "ES256",
        "rejected",
    );
    for (field, value) in [
        ("exp", json!(1)),
        ("exp", json!(null)),
        ("nbf", json!(i64::MAX)),
        ("iss", json!(["urn:test:issuer"])),
    ] {
        let mut different = claims.clone();
        different[field] = value;
        case(
            &sign(&header, &different),
            &public,
            "urn:test:issuer",
            "orders",
            "ES256",
            "rejected",
        );
    }
    let (out, err, status) = run_ntnt_code(&script);
    assert_eq!(status, 0, "{err}");
    assert_eq!(out.trim().lines().collect::<Vec<_>>(), expected);
}

#[test]
fn test_auth_jwt_backend_roundtrip_rejects_wrong_secret_and_expiration() {
    let code = r#"
import { jwt_sign, jwt_verify } from "std/auth"

let secret = "test-only-jwt-signing-secret"
let token = unwrap(jwt_sign(map { "sub": "user-1", "exp": 4102444800 }, secret))
let claims = unwrap(jwt_verify(token, secret))
print(claims.sub)
print(match jwt_verify(token, "wrong-secret") {
    Ok(_) => false
    Err(_) => true
})
let expired = unwrap(jwt_sign(map { "sub": "user-1", "exp": 1 }, secret))
print(match jwt_verify(expired, secret) {
    Ok(_) => false
    Err(_) => true
})
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "JWT backend failed: stderr={}", stderr);
    assert_eq!(stdout.trim(), "user-1\ntrue\ntrue");
}

#[test]
fn test_crypto_argon2_hash_verify() {
    let code = r#"
import { argon2_hash, argon2_verify } from "std/crypto"

let hash = argon2_hash("mypassword")
print(argon2_verify("mypassword", hash))
print(argon2_verify("wrongpassword", hash))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "argon2 failed: stderr={}", stderr);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true");
    assert_eq!(lines[1], "false");
}

#[test]
fn test_crypto_password_helpers_import_from_std_crypto() {
    let code = r#"
import { hash_password, verify_password } from "std/crypto"

let hash = hash_password("secret123")
match hash {
    Ok(h) => {
        print("HASHED")
        print(verify_password("secret123", h))
    }
    Err(e) => print(e)
}
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Should succeed: stderr={}", stderr);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "HASHED");
    assert_eq!(lines[1], "true");
}

#[test]
fn test_crypto_password_helpers_removed_from_std_auth() {
    let code = r#"
import { hash_password, verify_password } from "std/auth"
print(hash_password("secret123"))
print(verify_password("secret123", "fake"))
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(
        exit_code, 0,
        "Import should fail once std/auth aliases are removed"
    );
    assert!(
        stderr.contains("'hash_password' is not exported from 'std/auth'")
            || stderr.contains("'verify_password' is not exported from 'std/auth'"),
        "Should mention missing std/auth exports: stderr={}",
        stderr
    );
}

#[test]
fn test_collections_includes_strings() {
    let code = r#"
import { includes } from "std/collections"
let colors = ["red", "green", "blue"]
print(includes(colors, "green"))
print(includes(colors, "purple"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "includes() should work with strings");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true");
    assert_eq!(lines[1], "false");
}

#[test]
fn test_collections_includes_ints() {
    let code = r#"
import { includes } from "std/collections"
let nums = [1, 2, 3]
print(includes(nums, 2))
print(includes(nums, 99))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "includes() should work with ints");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true");
    assert_eq!(lines[1], "false");
}

#[test]
fn test_collections_includes_empty_array() {
    let code = r#"
import { includes } from "std/collections"
print(includes([], "anything"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "includes() should work with empty array");
    assert_eq!(stdout.trim(), "false");
}

#[test]
fn test_collections_includes_nested() {
    let code = r#"
import { includes } from "std/collections"
let nested = [[1, 2], [3, 4]]
print(includes(nested, [1, 2]))
print(includes(nested, [5, 6]))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "includes() should work with nested arrays");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true");
    assert_eq!(lines[1], "false");
}

#[test]
fn test_collections_includes_bools() {
    let code = r#"
import { includes } from "std/collections"
let flags = [true, false]
print(includes(flags, true))
print(includes(flags, false))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "includes() should work with bools");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true", "true is in [true, false]");
    assert_eq!(lines[1], "true", "false is in [true, false]");
}

#[test]
fn test_collections_sort_ints_and_immutability() {
    let code = r#"
import { sort } from "std/collections"
let nums = [3, 1, 2]
let sorted = sort(nums)
print(sorted[0])
print(sorted[2])
print(nums[0])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "sort() should sort ints without mutating input"
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(lines[1], "3");
    assert_eq!(lines[2], "3");
}

#[test]
fn test_collections_sort_mixed_types() {
    let code = r#"
import { sort } from "std/collections"
let mixed = [2, "10", 1]
let sorted = sort(mixed)
print(sorted[0])
print(sorted[1])
print(sorted[2])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "sort() should sort mixed types lexicographically"
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(lines[1], "10");
    assert_eq!(lines[2], "2");
}

#[test]
fn test_collections_sort_by_comparator() {
    let code = r#"
import { sort_by } from "std/collections"
let nums = [3, 1, 2]
let sorted = sort_by(nums, fn(a, b) { a - b })
print(sorted[0])
print(sorted[2])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "sort_by() should use comparator");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(lines[1], "3");
}

#[test]
fn test_sort_by_indirect_works() {
    let code = r#"
import { sort_by } from "std/collections"
let sorter = sort_by
let sorted = sorter([3,1,2], fn(a, b) { a - b })
print(sorted[0])
print(sorted[2])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "indirect sort_by should work");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(lines[1], "3");
}

#[test]
fn test_collections_sort_floats() {
    let code = r#"
import { sort } from "std/collections"
let nums = [3.2, 1.5, 2.1]
let sorted = sort(nums)
print(sorted[0])
print(sorted[2])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "sort() should sort floats");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1.5");
    assert_eq!(lines[1], "3.2");
}

#[test]
fn test_collections_sort_empty() {
    let code = r#"
import { sort } from "std/collections"
let sorted = sort([])
print(len(sorted))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "sort() should handle empty arrays");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "0");
}

#[test]
fn test_collections_sort_by_comparator_error() {
    let code = r#"
import { sort_by } from "std/collections"
let nums = [3, 1, 2]
sort_by(nums, fn(a, b) { "nope" })
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "sort_by() should fail on non-int comparator");
    assert!(
        stderr.contains("sort_by") || stderr.contains("comparator"),
        "error should mention sort_by comparator, got: {}",
        stderr
    );
}

#[test]
fn test_kv_get_int_invalid_handle() {
    let code = r#"
import { get_int } from "std/kv"
get_int(123, "k")
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "get_int() should fail on non-handle");
    assert!(
        stderr.contains("KV store handle") || stderr.contains("Expected a KV store handle"),
        "error should mention KV handle, got: {}",
        stderr
    );
}

#[test]
fn test_kv_counter_helpers_return_err_result_on_non_integer_value() {
    let code = r#"
import { open, set, incr } from "std/kv"
let kv = unwrap(open(":memory:"))
unwrap(set(kv, "counter", "not-an-int"))
let recovered = incr(kv, "counter") ?? 99
print(recovered)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "incr() domain failures should be recoverable Result::Err\nstdout:\n{}\nstderr:\n{}",
        stdout, stderr
    );
    assert!(
        stdout.contains("99"),
        "?? should recover from non-integer counter errors"
    );
}

#[test]
fn test_prelude_import_shadowing() {
    let code = r#"
import { split } from "std/string"
let parts = split("a,b", ",")
print(parts[0])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "explicit import should work even with prelude bindings"
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "a");
}

#[test]
fn test_prelude_functions_available_without_imports() {
    let code = r#"
let parts = split(" a,b ", ",")
print(trim(parts[0]))

let parsed = parse_json("{\"a\": 1}")
match parsed {
    Ok(v) => print(v["a"])
    Err(_) => print("parse_error")
}

let m = map { "x": 1, "y": 2 }
let ks = keys(m)
print(len(ks))

let sorted = sort([3, 1, 2])
print(sorted[0])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "prelude functions should be available");
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "a");
    assert_eq!(lines[1], "1");
    assert_eq!(lines[2], "2");
    assert_eq!(lines[3], "1");
}

#[test]
fn test_sort_by_works_via_hof_interception() {
    // sort_by is NOT in the prelude, but the interpreter's HOF special-case
    // intercepts direct calls by name. This test verifies that works.
    let code = r#"
let nums = [3, 1, 2]
let sorted = sort_by(nums, fn(a, b) { a - b })
print(sorted[0])
print(sorted[2])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "sort_by should work via HOF interception even without import"
    );
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(lines[1], "3");
}

// =============================================================================
// Raw string smart delimiter tests (fixes #1.3, #1.4)
// =============================================================================

#[test]
fn test_raw_string_with_href_hash() {
    // Issue 1.4: r#"..."# should handle href="#" without premature termination
    let code = r##"
let html = r#"<a href="#">Link</a>"#
print(html)
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "r#\"...\"# with href=\"#\" should parse. stderr: {}",
        stderr
    );
    assert_eq!(stdout.trim(), r##"<a href="#">Link</a>"##);
}

#[test]
fn test_raw_string_with_hex_colors() {
    // Issue 1.4: r#"..."# should handle CSS hex colors
    let code = r##"
let css = r#"<div style="color: #fff; background: #333">"#
print(css)
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "r#\"...\"# with hex colors should parse. stderr: {}",
        stderr
    );
    assert!(stdout.contains("#fff"));
    assert!(stdout.contains("#333"));
}

#[test]
fn test_raw_string_with_svg_paths() {
    // Issue 1.3: SVG paths with decimals in raw strings
    let code = r##"
let svg = r#"<path d="M10.5 20.3 L30.7 40.1"/>"#
print(svg)
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "SVG paths in raw strings should work. stderr: {}",
        stderr
    );
    assert!(stdout.contains("M10.5 20.3"));
}

#[test]
fn test_raw_string_multi_hash_still_works() {
    // r##"..."## should continue to work
    let code = r###"
let s = r##"contains "# and more"##
print(s)
"###;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "r##\"...\"## should work. stderr: {}", stderr);
    assert!(stdout.contains(r##"contains "# and more"##));
}

#[test]
fn test_raw_string_multiple_hash_sequences() {
    // Multiple "# sequences in one r#"..."# string
    let code = r##"
let html = r#"<a href="#">one</a> <a href="#">two</a>"#
print(html)
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Multiple href=\"#\" in one raw string. stderr: {}",
        stderr
    );
    assert!(stdout.contains(r##"<a href="#">one</a>"##));
    assert!(stdout.contains(r##"<a href="#">two</a>"##));
}

#[test]
fn test_raw_string_normal_close_still_works() {
    // Regular r#"..."# without problematic content
    let code = r##"
let s = r#"just a normal string"#
print(s)
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(
        exit_code, 0,
        "Normal raw string should still close properly. stderr: {}",
        stderr
    );
    assert_eq!(stdout.trim(), "just a normal string");
}

// === DX Improvements: len(map), typeof(), defensive get_or/has_key ===

#[test]
fn test_len_on_map() {
    let code = r#"
let m = map { "a": 1, "b": 2, "c": 3 }
print(len(m))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "3");
}

#[test]
fn test_len_on_empty_map() {
    let code = r#"
let m = map {}
print(len(m))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "0");
}

#[test]
fn test_typeof_builtin() {
    let code = r#"
print(typeof(42))
print(typeof("hello"))
print(typeof(true))
print(typeof([1, 2]))
print(typeof(map { "a": 1 }))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "Int");
    assert_eq!(lines[1], "String");
    assert_eq!(lines[2], "Bool");
    assert_eq!(lines[3], "Array");
    assert_eq!(lines[4], "Map");
}

#[test]
fn test_typeof_for_defensive_checks() {
    // Real-world pattern: check type before accessing map fields
    let code = r#"
let x = "not a map"
if typeof(x) == "Map" {
    print("is map")
} else {
    print("not map")
}
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "not map");
}

#[test]
fn test_get_or_on_non_map_returns_default() {
    let code = r#"
import { get_or } from "std/collections"
let x = "not a map"
let result = get_or(x, "key", "default_value")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "default_value");
}

#[test]
fn test_has_key_on_non_map_returns_false() {
    let code = r#"
import { has_key } from "std/collections"
let x = 42
print(has_key(x, "key"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "false");
}

#[test]
fn test_get_or_on_int_returns_default() {
    // get_or on a non-map value should return the default, not crash
    let code = r#"
import { get_or } from "std/collections"
let x = 123
let result = get_or(x, "key", "fallback")
print(result)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "fallback");
}

#[test]
fn test_json_arity_error_too_many_args() {
    // json() accepts 1-3 args; 4 should error
    let code = r#"
import { json } from "std/http/server"
let r = json(map { "a": 1 }, 200, map {}, "extra")
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0);
    assert!(
        stderr.contains("1-3") || stderr.contains("arity") || stderr.contains("argument"),
        "Should report arity error for json() (accepts 1-3 args), got: {}",
        stderr
    );
}

#[test]
fn test_json_accepts_map_directly() {
    // json() should accept a map without stringify()
    let code = r#"
import { json } from "std/http/server"
let r = json(map { "name": "test", "count": 42 })
print(r["body"])
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(
        stdout.contains("\"name\":\"test\"") || stdout.contains("\"name\": \"test\""),
        "json() should serialize map directly, got: {}",
        stdout
    );
}

// === Syntax Consistency: renamed/deprecated functions ===

#[test]
fn test_collections_includes_replaces_has_value() {
    let code = r#"
import { includes } from "std/collections"
let fruits = ["apple", "banana", "cherry"]
print(includes(fruits, "banana"))
print(includes(fruits, "grape"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(lines[0], "true");
    assert_eq!(lines[1], "false");
}

#[test]
fn test_has_value_deprecated_still_works() {
    let code = r#"
import { has_value } from "std/collections"
print(has_value([1, 2, 3], 2))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "true");
    assert!(
        stderr.contains("DEPRECATED"),
        "Should show deprecation warning, got: {}",
        stderr
    );
}

#[test]
fn test_join_path_renamed() {
    let code = r#"
import { join_path } from "std/path"
print(join_path(["src", "lib", "main.tnt"]))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    // On Windows, join_path uses backslashes; on Unix, forward slashes
    let expected = std::path::PathBuf::from("src").join("lib").join("main.tnt");
    assert_eq!(stdout.trim(), expected.to_str().unwrap());
}

#[test]
fn test_join_url_renamed() {
    let code = r#"
import { join_url } from "std/url"
print(join_url("https://example.com", "/api/v1"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "https://example.com/api/v1");
}

#[test]
fn test_to_lower_deprecated_shows_warning() {
    let code = r#"
import { to_lower } from "std/string"
print(to_lower("HELLO"))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "hello");
    assert!(
        stderr.contains("DEPRECATED"),
        "Should show deprecation warning for to_lower"
    );
}

#[test]
fn test_trim_left_deprecated_shows_warning() {
    let code = r#"
import { trim_left } from "std/string"
print(trim_left("  hello"))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "hello");
    assert!(
        stderr.contains("DEPRECATED"),
        "Should show deprecation warning for trim_left"
    );
}

#[test]
fn test_template_partial_basic() {
    // Create a temp directory with views/partials/
    let temp_dir = std::env::temp_dir().join(format!("ntnt_partial_test_{}", std::process::id()));
    let partials_dir = temp_dir.join("views/partials");
    fs::create_dir_all(&partials_dir).expect("create partials dir");

    // Write a partial
    fs::write(
        partials_dir.join("header.html"),
        r#"<header><h1>{{title}}</h1></header>"#,
    )
    .expect("write partial");

    // Write the main script
    let main_tnt = temp_dir.join("app.tnt");
    fs::write(
        &main_tnt,
        r#"
let title = "Hello World"
let result = """<html>{{> header}}<body>content</body></html>"""
print(result)
"#,
    )
    .expect("write main tnt");

    let exe = std::env::consts::EXE_SUFFIX;
    let debug_path = format!("./target/debug/ntnt{}", exe);
    let release_path = format!("./target/release/ntnt{}", exe);
    let binary = if std::path::Path::new(&debug_path).exists() {
        debug_path
    } else if std::path::Path::new(&release_path).exists() {
        release_path
    } else {
        panic!(
            "ntnt binary not found in either debug or release target directories. Run `cargo build` first."
        )
    };

    let output = Command::new(binary)
        .args(["run", main_tnt.to_str().unwrap()])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("Failed to execute ntnt");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    // Cleanup
    fs::remove_dir_all(&temp_dir).ok();

    assert_eq!(
        exit_code,
        0,
        "Partial test should succeed. stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("<header><h1>Hello World</h1></header>"),
        "Partial should render with parent scope data. Got: {}",
        stdout
    );
}

#[test]
fn test_template_partial_with_data() {
    let temp_dir =
        std::env::temp_dir().join(format!("ntnt_partial_data_test_{}", std::process::id()));
    let partials_dir = temp_dir.join("views/partials");
    fs::create_dir_all(&partials_dir).expect("create partials dir");

    // Write a partial that uses its own data
    fs::write(
        partials_dir.join("card.html"),
        r#"<div class="card"><h2>{{name}}</h2><p>{{desc}}</p></div>"#,
    )
    .expect("write partial");

    let main_tnt = temp_dir.join("app.tnt");
    fs::write(
        &main_tnt,
        r#"
let result = """{{> card map { "name": "Test Card", "desc": "A description" }}}"""
print(result)
"#,
    )
    .expect("write main tnt");

    let exe = std::env::consts::EXE_SUFFIX;
    let debug_path = format!("./target/debug/ntnt{}", exe);
    let release_path = format!("./target/release/ntnt{}", exe);
    let binary = if std::path::Path::new(&debug_path).exists() {
        debug_path
    } else if std::path::Path::new(&release_path).exists() {
        release_path
    } else {
        panic!(
            "ntnt binary not found in either debug or release target directories. Run `cargo build` first."
        )
    };

    let output = Command::new(binary)
        .args(["run", main_tnt.to_str().unwrap()])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("Failed to execute ntnt");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    fs::remove_dir_all(&temp_dir).ok();

    assert_eq!(
        exit_code,
        0,
        "Partial with data should succeed. stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains(r#"<div class="card"><h2>Test Card</h2><p>A description</p></div>"#),
        "Partial should render with provided data. Got: {}",
        stdout
    );
}

// ===== Recursion Depth Limit Tests =====

// Recursion depth tests live in src/interpreter.rs (unit tests) — they run
// in-process with a configurable limit via eval_with_recursion_limit(), so
// they work reliably on all platforms without subprocess stack size issues.

// ===== Additional Deep Mutation Tests =====

#[test]
fn test_deep_mutation_four_level_nesting() {
    let code = r#"
let mut data = map { "a": map { "b": map { "c": [10, 20, 30] } } }
data["a"]["b"]["c"][2] = 99
print(data["a"]["b"]["c"][2])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "99");
}

#[test]
fn test_deep_mutation_map_of_map_of_map() {
    let code = r#"
let mut cfg = map { "db": map { "primary": map { "host": "old" } } }
cfg["db"]["primary"]["host"] = "new-host"
print(cfg["db"]["primary"]["host"])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "new-host");
}

#[test]
fn test_deep_mutation_array_of_arrays() {
    let code = r#"
let mut grid = [[1, 2], [3, 4]]
grid[1][0] = 99
print(grid[1][0])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "99");
}

// ===== Additional Nested Template If Tests =====

#[test]
fn test_template_nested_if_inside_for_loop() {
    let code = r#"
let items = [map { "name": "A", "active": true }, map { "name": "B", "active": false }]
let out = """{{#for item in items}}{{#if item.active}}[{{item.name}}]{{/if}}{{/for}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Nested if inside for should work");
    assert_eq!(stdout.trim(), "[A]");
}

#[test]
fn test_template_nested_if_outer_false() {
    let code = r#"
let outer = false
let inner = true
let out = """{{#if outer}}{{#if inner}}yes{{/if}}{{#else}}no{{/if}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Outer false should skip to else");
    assert_eq!(stdout.trim(), "no");
}

#[test]
fn test_template_nested_if_with_elif() {
    let code = r#"
let a = false
let b = true
let c = true
let out = """{{#if a}}first{{#elif b}}{{#if c}}second-deep{{/if}}{{#else}}third{{/if}}"""
print(out)
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Nested if inside elif should work");
    assert_eq!(stdout.trim(), "second-deep");
}

// ============================================================================
// Type System Feature Tests (DD-009, Phase 7.2)
// ============================================================================

#[test]
fn test_type_alias_basic() {
    let code = r#"
type UserId = Int

fn get_user(id: UserId) -> String {
    return "user_" + str(id)
}
print(get_user(42))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Type alias should work");
    assert_eq!(stdout.trim(), "user_42");
}

#[test]
fn test_type_alias_function_type() {
    let code = r#"
type Mapper = (Int) -> Int

fn apply(f: Mapper, x: Int) -> Int {
    return f(x)
}

let double = fn(x: Int) -> Int { return x * 2 }
print(apply(double, 21))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Function type alias should work");
    assert_eq!(stdout.trim(), "42");
}

#[test]
fn test_optional_type_annotation() {
    let code = r#"
fn greet(name: String?) -> String {
    return name ?? "world"
}
print(greet("test"))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "Optional type annotation should work");
    assert_eq!(stdout.trim(), "test");
}

#[test]
fn test_array_type_literal_syntax() {
    let code = r#"
fn sum(nums: [Int]) -> Int {
    let mut total = 0
    for n in nums {
        total = total + n
    }
    return total
}
print(sum([1, 2, 3, 4, 5]))
"#;
    let (stdout, _, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "[Int] array type syntax should work");
    assert_eq!(stdout.trim(), "15");
}

#[test]
fn test_rich_error_binary_op_mismatch() {
    let code = r#"
let result = "hello" - 42
"#;
    let (_, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0, "String - Int should error");
    assert!(
        stderr.contains("Cannot apply") || stderr.contains("String") || stderr.contains("Int"),
        "Error should mention types involved, got: {}",
        stderr
    );
}

// =============================================================================
// Result/Option auto-unwrap on indexing (DD-040 Issue 1)
// =============================================================================

#[test]
fn test_result_ok_bracket_index_warn_mode() {
    // In warn mode (default), indexing Result(Ok(map)) should auto-unwrap
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let result = Ok(map { "name": "Alice", "age": 30 })
print(result["name"])
"##,
        &[("NTNT_TYPE_MODE", "warn")],
    );
    assert_eq!(
        stdout.trim(),
        "Alice",
        "Should auto-unwrap Ok and index into inner map"
    );
    assert!(
        stderr.contains("auto-unwrapping") || stderr.contains("unwrap"),
        "Should emit warning about auto-unwrapping, got stderr: {}",
        stderr
    );
}

#[test]
fn test_result_ok_field_access_warn_mode() {
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let result = Ok(map { "name": "Bob" })
print(result.name)
"##,
        &[("NTNT_TYPE_MODE", "warn")],
    );
    assert_eq!(
        stdout.trim(),
        "Bob",
        "Should auto-unwrap Ok and access field"
    );
    assert!(
        stderr.contains("auto-unwrapping") || stderr.contains("unwrap"),
        "Should emit warning about auto-unwrapping, got stderr: {}",
        stderr
    );
}

#[test]
fn test_result_err_bracket_index_warn_mode() {
    // In warn mode, indexing Result(Err) should return None with warning
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let result = Err("connection failed")
let val = result["key"] ?? "fallback"
print(val)
"##,
        &[("NTNT_TYPE_MODE", "warn")],
    );
    assert_eq!(
        stdout.trim(),
        "fallback",
        "Err indexing should return None, falling back"
    );
    assert!(
        stderr.contains("Result(Err") || stderr.contains("forget to check"),
        "Should warn about indexing Err, got stderr: {}",
        stderr
    );
}

#[test]
fn test_result_err_field_access_warn_mode() {
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let result = Err("timeout")
let val = result.name ?? "default"
print(val)
"##,
        &[("NTNT_TYPE_MODE", "warn")],
    );
    assert_eq!(
        stdout.trim(),
        "default",
        "Err field access should return None"
    );
    assert!(
        stderr.contains("Result(Err") || stderr.contains("forget to check"),
        "Should warn about field access on Err, got stderr: {}",
        stderr
    );
}

#[test]
fn test_option_some_bracket_index_warn_mode() {
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let opt = Some(map { "x": 42 })
print(opt["x"])
"##,
        &[("NTNT_TYPE_MODE", "warn")],
    );
    assert_eq!(
        stdout.trim(),
        "42",
        "Should auto-unwrap Some and index into inner map"
    );
    assert!(
        stderr.contains("auto-unwrapping") || stderr.contains("unwrap"),
        "Should emit warning about auto-unwrapping Option, got stderr: {}",
        stderr
    );
}

#[test]
fn test_option_none_bracket_index_warn_mode() {
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let opt = None
let val = opt["key"] ?? "nothing"
print(val)
"##,
        &[("NTNT_TYPE_MODE", "warn")],
    );
    assert_eq!(stdout.trim(), "nothing", "None indexing should return None");
    assert!(
        stderr.contains("Option(None") || stderr.contains("forget to check"),
        "Should warn about indexing None, got stderr: {}",
        stderr
    );
}

#[test]
fn test_result_ok_array_index_warn_mode() {
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let result = Ok([10, 20, 30])
print(result[1])
"##,
        &[("NTNT_TYPE_MODE", "warn")],
    );
    assert_eq!(
        stdout.trim(),
        "20",
        "Should auto-unwrap Ok and index into inner array"
    );
    assert!(
        stderr.contains("auto-unwrapping") || stderr.contains("unwrap"),
        "Should emit warning, got stderr: {}",
        stderr
    );
}

#[test]
fn test_result_ok_strict_mode_errors() {
    // In strict mode, indexing Result should be a hard error
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(
        r##"
let result = Ok(map { "key": "val" })
print(result["key"])
"##,
        &[("NTNT_TYPE_MODE", "strict")],
    );
    // Should error, not produce output
    assert_ne!(
        exit_code, 0,
        "Strict mode should exit non-zero on Result indexing"
    );
    assert!(
        stdout.trim().is_empty(),
        "Strict mode should not produce output, got: {}",
        stdout
    );
    assert!(
        stderr.contains("unwrap")
            || stderr.contains("RuntimeError")
            || stderr.contains("did you forget"),
        "Strict mode should error on Result indexing, got stderr: {}",
        stderr
    );
}

#[test]
fn test_result_ok_forgiving_mode_silent() {
    // In forgiving mode, should auto-unwrap silently (no warning)
    let (stdout, stderr, _exit) = run_ntnt_code_with_env(
        r##"
let result = Ok(map { "name": "Silent" })
print(result["name"])
"##,
        &[("NTNT_TYPE_MODE", "forgiving")],
    );
    assert_eq!(
        stdout.trim(),
        "Silent",
        "Should auto-unwrap silently in forgiving mode"
    );
    // Forgiving mode should NOT emit warnings
    assert!(
        !stderr.contains("auto-unwrapping"),
        "Forgiving mode should not warn, got stderr: {}",
        stderr
    );
}

// ═══════════════════════════════════════════
// std/fs :: file_stat
// ═══════════════════════════════════════════

#[test]
fn test_file_stat_returns_metadata() {
    // Use forward slashes on all platforms — ntnt lexer treats backslashes as escapes
    let test_path = std::env::temp_dir()
        .join("ntnt_stat_test.txt")
        .to_string_lossy()
        .replace('\\', "/");
    let code = format!(
        r##"
import {{ write_file, file_stat }} from "std/fs"

let w = write_file("{path}", "hello world")
if is_err(w) {{ print("WRITE_FAILED") }}
let result = file_stat("{path}")
if is_err(result) {{ print("STAT_FAILED") }}
let info = unwrap(result)
print(info["size"])
print(info["is_file"])
print(info["is_dir"])
print(info["modified"] > 0)
"##,
        path = test_path
    );
    let (stdout, stderr, exit) = run_ntnt_code(&code);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(
        exit, 0,
        "file_stat should succeed — stdout: {:?}, stderr: {}",
        lines, stderr
    );
    assert!(
        lines.is_empty() || (lines[0] != "WRITE_FAILED" && lines[0] != "STAT_FAILED"),
        "setup failed: {:?}",
        lines
    );
    assert!(
        lines.len() >= 4,
        "expected 4 output lines, got {}: {:?}",
        lines.len(),
        lines
    );
    assert!(
        lines[0]
            .parse::<u64>()
            .expect("size should be a valid integer")
            >= 11,
        "size should be at least 11 bytes, got {}",
        lines[0]
    );
    assert_eq!(lines[1], "true", "is_file should be true");
    assert_eq!(lines[2], "false", "is_dir should be false");
    assert_eq!(lines[3], "true", "modified should be a positive timestamp");
    // cleanup — convert back to platform path for fs::remove_file
    let _ = std::fs::remove_file(test_path.replace('/', std::path::MAIN_SEPARATOR_STR));
}

#[test]
fn test_file_stat_on_directory() {
    let temp_dir = std::env::temp_dir().to_string_lossy().replace('\\', "/");
    let code = format!(
        r##"
import {{ file_stat }} from "std/fs"

let result = file_stat("{path}")
if is_err(result) {{ print("STAT_FAILED") }}
let info = unwrap(result)
print(info["is_file"])
print(info["is_dir"])
"##,
        path = temp_dir
    );
    let (stdout, stderr, exit) = run_ntnt_code(&code);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert_eq!(
        exit, 0,
        "file_stat on directory should succeed — stdout: {:?}, stderr: {}",
        lines, stderr
    );
    assert!(
        lines.is_empty() || lines[0] != "STAT_FAILED",
        "file_stat on directory failed — stdout: {:?}",
        lines
    );
    assert!(
        lines.len() >= 2,
        "expected 2 output lines, got {}: {:?}",
        lines.len(),
        lines
    );
    assert_eq!(lines[0], "false", "is_file should be false for directory");
    assert_eq!(lines[1], "true", "is_dir should be true for directory");
}

#[test]
fn test_file_stat_nonexistent() {
    // Use process ID to avoid collisions with parallel test runs or leftover files
    let missing_path = std::env::temp_dir()
        .join(format!(
            "ntnt_nonexistent_{}_{}.txt",
            std::process::id(),
            "file_stat_test"
        ))
        .to_string_lossy()
        .replace('\\', "/");
    let code = format!(
        r##"
import {{ file_stat }} from "std/fs"

let result = file_stat("{path}")
print(is_err(result))
"##,
        path = missing_path
    );
    let (stdout, _stderr, exit) = run_ntnt_code(&code);
    assert_eq!(exit, 0);
    assert_eq!(
        stdout.trim(),
        "true",
        "file_stat on missing file should return Err"
    );
}

#[test]
fn test_libs_basic() {
    let temp_dir = unique_test_dir("libs_basic");
    let lib_dir = temp_dir.join("lib");
    fs::create_dir_all(&lib_dir).expect("create lib dir");

    write_test_file(
        &lib_dir.join("math.tnt"),
        r#"
fn add(a, b) {
  return a + b
}
"#,
    );

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
libs("lib/")
print(add(1, 2))
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(stdout.contains("3"), "expected 3, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_libs_recursive() {
    let temp_dir = unique_test_dir("libs_recursive");
    let lib_dir = temp_dir.join("lib/subdir");
    fs::create_dir_all(&lib_dir).expect("create lib subdir");

    write_test_file(
        &lib_dir.join("extra.tnt"),
        r#"
fn extra() {
  return 7
}
"#,
    );

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
libs("lib/")
print(extra())
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(stdout.contains("7"), "expected 7, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_libs_collision_warning() {
    let temp_dir = unique_test_dir("libs_collision");
    let lib_dir = temp_dir.join("lib");
    fs::create_dir_all(&lib_dir).expect("create lib dir");

    write_test_file(
        &lib_dir.join("a.tnt"),
        r#"
fn collide() {
  return "a"
}
"#,
    );
    write_test_file(
        &lib_dir.join("b.tnt"),
        r#"
fn collide() {
  return "b"
}
"#,
    );

    let app_path = temp_dir.join("app.tnt");
    write_test_file(&app_path, r#"libs("lib/")"#);

    let (_stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(
        stderr.contains("[warn]") && stderr.contains("overwrites") && stderr.contains("libs:"),
        "expected libs collision warning, got: {}",
        stderr
    );

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_libs_missing_directory() {
    let temp_dir = unique_test_dir("libs_missing");
    fs::create_dir_all(&temp_dir).expect("create temp dir");

    let app_path = temp_dir.join("app.tnt");
    write_test_file(&app_path, r#"libs("missing/")"#);

    let (_stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_ne!(exit, 0, "expected error for missing directory");
    assert!(
        stderr.contains("Libs directory does not exist"),
        "unexpected stderr: {}",
        stderr
    );

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_libs_empty_directory() {
    let temp_dir = unique_test_dir("libs_empty");
    let lib_dir = temp_dir.join("lib");
    fs::create_dir_all(&lib_dir).expect("create lib dir");

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
libs("lib/")
print("ok")
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ok"), "expected ok, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_libs_with_explicit_import() {
    let temp_dir = unique_test_dir("libs_with_import");
    let lib_dir = temp_dir.join("lib");
    fs::create_dir_all(&lib_dir).expect("create lib dir");

    write_test_file(
        &lib_dir.join("foo.tnt"),
        r#"
print("loaded")
fn foo() {
  return 1
}
"#,
    );

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
libs("lib/")
import { foo } from "./lib/foo.tnt"
print(foo())
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert_eq!(stdout.matches("loaded").count(), 1, "stdout: {}", stdout);
    assert!(stdout.contains("1"), "expected 1, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_import_namespace() {
    let temp_dir = unique_test_dir("import_namespace");
    let lib_dir = temp_dir.join("lib");
    fs::create_dir_all(&lib_dir).expect("create lib dir");

    write_test_file(
        &lib_dir.join("config.tnt"),
        r#"
let FIELD = "ok"
"#,
    );

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
import config from "./lib/config.tnt"
print(config.FIELD)
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ok"), "expected ok, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_import_namespace_stdlib() {
    let temp_dir = unique_test_dir("import_namespace_stdlib");
    fs::create_dir_all(&temp_dir).expect("create temp dir");

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
import collections from "std/collections"
let m = map { "a": 1 }
print(collections.has_key(m, "a"))
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(stdout.contains("true"), "expected true, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_import_as_still_works() {
    let temp_dir = unique_test_dir("import_as");
    let lib_dir = temp_dir.join("lib");
    fs::create_dir_all(&lib_dir).expect("create lib dir");

    write_test_file(
        &lib_dir.join("config.tnt"),
        r#"
let FIELD = "ok"
"#,
    );

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
import "./lib/config.tnt" as config
print(config.FIELD)
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ok"), "expected ok, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

#[test]
fn test_import_wildcard() {
    let temp_dir = unique_test_dir("import_wildcard");
    let lib_dir = temp_dir.join("lib");
    fs::create_dir_all(&lib_dir).expect("create lib dir");

    write_test_file(
        &lib_dir.join("utils.tnt"),
        r#"
let MAGIC = 42
fn double(x) {
  return x * 2
}
"#,
    );

    let app_path = temp_dir.join("app.tnt");
    write_test_file(
        &app_path,
        r#"
import * from "./lib/utils.tnt"
print(MAGIC)
print(double(5))
"#,
    );

    let (stdout, stderr, exit) = run_ntnt_file(&app_path, &[]);
    assert_eq!(exit, 0, "stderr: {}", stderr);
    assert!(stdout.contains("42"), "expected 42, got: {}", stdout);
    assert!(stdout.contains("10"), "expected 10, got: {}", stdout);

    fs::remove_dir_all(&temp_dir).ok();
}

// DD-048 edge case tests (from Codex review)

#[test]
fn test_if_expr_nested_if_as_branch_value() {
    let code = r#"
let x = if true { if false { 1 } else { 2 } } else { 0 }
print(x)
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(
        stdout.trim(),
        "2",
        "Nested if-expression should return inner result"
    );
}

#[test]
fn test_if_expr_else_if_chain_with_blocks() {
    let code = r#"
let x = if false {
    let a = 1
    a
} else if false {
    let b = 2
    b
} else {
    let c = 3
    c
}
print(x)
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "3", "Else-if chain with block branches");
}

#[test]
fn test_if_expr_map_literal_in_branch() {
    let code = r#"
let x = if true { map { "k": 1 } } else { map { "k": 2 } }
print(x["k"])
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "1", "Map literal in if-expression branch");
}

#[test]
fn test_if_expr_empty_branch_returns_unit() {
    let code = r#"
let x = if false { 42 } else { }
print(x)
"#;
    let (stdout, _stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.trim(), "()", "Empty branch should return Unit");
}

// ===========================================================================
// Index out-of-bounds loudness (DD-063 Rec 3, PR-5)
// ===========================================================================

#[test]
fn test_array_oob_warns_in_default_mode() {
    let code = r#"
let arr = [1, 2]
print(arr[10])
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("none"), "stdout: {stdout}");
    assert!(
        stderr.contains("[WARN]") && stderr.contains("out of bounds"),
        "warn mode should warn on OOB: {stderr}"
    );
}

#[test]
fn test_array_oob_errors_in_strict_mode() {
    let code = r#"
let arr = [1, 2]
print(arr[10])
"#;
    let (_stdout, stderr, exit_code) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_ne!(exit_code, 0);
    assert!(
        stderr.contains("error[E010]") && stderr.contains("Index out of bounds"),
        "strict mode should error: {stderr}"
    );
}

#[test]
fn test_array_oob_silent_in_forgiving_mode() {
    let code = r#"
let arr = [1, 2]
print(arr[10])
"#;
    let (stdout, stderr, exit_code) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "forgiving")]);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("none"));
    assert!(
        !stderr.contains("out of bounds"),
        "forgiving mode must stay silent: {stderr}"
    );
}

#[test]
fn test_oob_suppressed_by_null_coalesce_in_warn_and_strict() {
    let code = r#"
let arr = [1, 2]
print(arr[10] ?? 0)
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("0"), "stdout: {stdout}");
    assert!(
        !stderr.contains("out of bounds"),
        "?? must suppress the warn: {stderr}"
    );

    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_eq!(exit_code, 0, "?? must suppress the strict error: {stderr}");
    assert!(stdout.contains("0"));
}

#[test]
fn test_oob_suppressed_by_otherwise() {
    let code = r#"
fn pick(arr) {
    let x = arr[10] otherwise { return 0 }
    return x
}
print(pick([1, 2]))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert!(stdout.contains("0"), "stdout: {stdout}");
    assert!(
        !stderr.contains("out of bounds"),
        "otherwise must suppress the warn: {stderr}"
    );
}

#[test]
fn test_map_missing_key_stays_silent_in_all_modes() {
    let code = r#"
let m = map { "a": 1 }
print(m["missing"])
"#;
    for mode in ["warn", "strict", "forgiving"] {
        let (stdout, stderr, exit_code) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", mode)]);
        assert_eq!(exit_code, 0, "mode {mode}: {stderr}");
        assert!(stdout.contains("none"), "mode {mode}: {stdout}");
        assert!(
            !stderr.contains("out of bounds") && !stderr.contains("[WARN]"),
            "map missing key must stay silent in {mode} mode: {stderr}"
        );
    }
}

#[test]
fn test_string_and_negative_oob_warn() {
    let code = r#"
let s = "hi"
print(s[99])
let arr = [1, 2]
print(arr[-99])
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(stdout.matches("none").count(), 2, "stdout: {stdout}");
    assert!(
        stderr.contains("String index 99") && stderr.contains("Array index -99"),
        "both OOB kinds should warn: {stderr}"
    );
}

#[test]
fn test_oob_warn_is_deduped_in_loops() {
    let code = r#"
let arr = [1, 2]
for i in 0..5 {
    print(arr[10])
}
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(
        stderr.matches("out of bounds").count(),
        1,
        "identical OOB should warn once: {stderr}"
    );
}

#[test]
fn test_in_bounds_access_no_warning_strict() {
    let code = r#"
let arr = [1, 2, 3]
print(arr[0])
print(arr[-1])
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("1") && stdout.contains("3"));
    assert!(!stderr.contains("out of bounds"));
}

#[test]
fn test_oob_suppressed_by_otherwise_in_strict_mode() {
    let code = r#"
fn pick(arr) {
    let x = arr[10] otherwise { return 0 }
    return x
}
print(pick([1, 2]))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_eq!(
        exit_code, 0,
        "otherwise must suppress strict E010: {stderr}"
    );
    assert!(stdout.contains("0"), "stdout: {stdout}");
    assert!(!stderr.contains("E010"), "stderr: {stderr}");
}

#[test]
fn test_oob_suppressed_by_try_operator() {
    // arr[99]? unwraps None into an early return of None
    let code = r#"
fn pick(arr) {
    let x = arr[99]?
    return Some(x)
}
print(pick([1, 2]))
"#;
    for mode in ["warn", "strict"] {
        let (stdout, stderr, exit_code) = run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", mode)]);
        assert_eq!(exit_code, 0, "? must suppress OOB in {mode} mode: {stderr}");
        assert!(stdout.contains("none"), "mode {mode}: {stdout}");
        assert!(
            !stderr.contains("out of bounds") && !stderr.contains("E010"),
            "mode {mode}: {stderr}"
        );
    }
}

#[test]
fn test_nested_index_oob_keeps_clear_diagnostic_under_guard() {
    // The guard covers the OUTER index only: the inner brr[99] OOB gets its
    // own diagnostic instead of silently becoming a None-index mismatch
    let code = r#"
let arr = [1, 2]
let brr = [1]
print(arr[brr[99]] ?? 0)
"#;
    let (_stdout, stderr, exit_code) =
        run_ntnt_code_with_env(code, &[("NTNT_TYPE_MODE", "strict")]);
    assert_ne!(exit_code, 0);
    assert!(
        stderr.contains("Index out of bounds: index 99, length 1"),
        "inner OOB should surface its own E010: {stderr}"
    );
}

#[test]
fn test_oob_warns_per_call_site() {
    // Same OOB signature on different lines: dedup is per statement line
    let code = r#"
let a = [1, 2]
let b = [3, 4]
print(a[10])
print(b[10])
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0);
    assert_eq!(
        stderr.matches("out of bounds").count(),
        2,
        "distinct call sites should each warn: {stderr}"
    );
}

// ===========================================================================
// std quick wins: from_now/time_ago and paginate (DD-058 item 5)
// ===========================================================================

#[test]
fn test_from_now_and_time_ago() {
    let code = r#"
import { from_now, time_ago, now } from "std/time"

print(from_now(now() - 7200))
print(from_now(now() + 172800))
print(from_now(now()))
print(time_ago(now() - 60))
print(from_now(now() - 400 * 86400))
"#;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("2 hours ago"), "{stdout}");
    assert!(stdout.contains("in 2 days"), "{stdout}");
    assert!(stdout.contains("just now"), "{stdout}");
    assert!(stdout.contains("1 minute ago"), "singular unit: {stdout}");
    assert!(stdout.contains("1 year ago"), "{stdout}");
}

#[test]
fn test_paginate_math_and_clamping() {
    let code = r##"
import { paginate } from "std/collections"

let p = paginate(45, 3, 10)
print("#{p["offset"]} #{p["limit"]} #{p["total_pages"]} #{p["has_next"]} #{p["has_prev"]}")
let clamped = paginate(45, 99, 10)
print("#{clamped["page"]} #{clamped["offset"]} #{clamped["has_next"]}")
let low = paginate(45, 0, 10)
print("#{low["page"]} #{low["offset"]} #{low["has_prev"]}")
let empty = paginate(0, 1, 10)
print("empty:#{empty["total_pages"]} #{empty["offset"]}")
"##;
    let (stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("20 10 5 true true"), "{stdout}");
    assert!(stdout.contains("5 40 false"), "high page clamps: {stdout}");
    assert!(stdout.contains("1 0 false"), "low page clamps: {stdout}");
    assert!(
        stdout.contains("empty:1 0"),
        "empty list is page 1 of 1 (labeled so the low-clamp line can't satisfy it): {stdout}"
    );
}

#[test]
fn test_paginate_rejects_bad_per_page() {
    let code = r#"
import { paginate } from "std/collections"
let p = paginate(45, 1, 0)
print(p)
"#;
    let (_stdout, stderr, exit_code) = run_ntnt_code(code);
    assert_ne!(exit_code, 0);
    assert!(stderr.contains("per_page must be at least 1"), "{stderr}");
}

#[test]
fn test_template_from_imported_module_resolves_from_entry_directory() {
    // #247: calling an imported function must not move relative template
    // paths to that module's directory.
    let project = unique_test_dir("template_import_base");
    fs::create_dir_all(project.join("views")).unwrap();
    fs::create_dir_all(project.join("lib")).unwrap();
    write_test_file(&project.join("views/hi.html"), "hello {{name}}");
    write_test_file(
        &project.join("lib/r.tnt"),
        "export fn render() -> String {\n    return template(\"views/hi.html\", map { \"name\": \"x\" })\n}",
    );
    let main = project.join("main.tnt");
    write_test_file(
        &main,
        "import { render } from \"./lib/r.tnt\"\nprint(render())",
    );

    let (stdout, stderr, exit_code) = run_ntnt_file(&main, &[]);
    assert_eq!(
        exit_code, 0,
        "template from imported module failed: {stderr}"
    );
    assert!(
        stdout.contains("hello x"),
        "unexpected output: {stdout}{stderr}"
    );
    fs::remove_dir_all(project).ok();
}
