//! Integration tests for std/email (DD-058 item 2)
//!
//! Delivery tests force log mode. The SMTP override test only configures.

use std::fs;
use std::process::Command;

#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;

fn run(code: &str, env_vars: &[(&str, &str)]) -> (String, String, i32) {
    let dir = tempfile::tempdir().expect("create email fixture");
    fs::write(dir.path().join("mail.tnt"), code).expect("write email fixture");
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(dir.path())
        .args(["run", "mail.tnt"])
        .env("NTNT_EMAIL_MODE", "log")
        .envs(env_vars.iter().copied())
        .bounded_output();

    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

#[test]
fn empty_addresses_and_malformed_blind_copies_stop_only_the_bad_items() {
    let code = r#"
import { configure_email, send_email_batch } from "std/email"
configure_email(map { "transport": "log", "from": "default@example.com" })
let blind = get_env("TEST_BAD_BCC")
let results = unwrap(send_email_batch([
    map { "to": "a@example.com", "subject": "sender", "text": "t", "from": Some("") },
    map { "to": "a@example.com", "subject": "reply", "text": "t", "reply_to": Ok("") },
    map { "to": "a@example.com", "subject": "blind", "text": "t", "bcc": blind },
    map { "to": "a@example.com", "subject": "list", "text": "t", "bcc": [blind] },
    map { "to": "a@example.com", "subject": "control", "text": "t", "from": None, "reply_to": None }
]))
for item in results { match item { Ok(r) => print(r["transport"]), Err(e) => print(e) } }
"#;
    let (out, log, status) = run(
        code,
        &[
            ("NTNT_EMAIL_MODE", "log"),
            ("TEST_BAD_BCC", "blind1@example.com, blind2@example.com"),
        ],
    );
    assert_eq!(status, 0);
    assert!(
        !["blind1", "blind2"]
            .iter()
            .any(|addr| out.contains(addr) || log.contains(addr)),
        "Bcc input was echoed"
    );
    let lines: Vec<_> = out.lines().collect();
    assert_eq!(lines.len(), 5);
    for (line, name) in lines.iter().zip(["from", "reply_to", "bcc", "bcc[0]"]) {
        assert!(line.contains(name), "expected {name} failure");
    }
    assert_eq!(lines[4], "log");
    assert_eq!(log.matches("[EMAIL:log]").count(), 1);
    assert!(log.contains("control"));
}

#[test]
fn forced_smtp_requires_a_host_before_installing_the_config() {
    let code = r#"import { configure_email } from "std/email"
configure_email(map { "transport": Some("log"), "from": "sender@example.com" })
print("configured")"#;
    let (out, log, status) = run(code, &[("NTNT_EMAIL_MODE", "smtp")]);
    assert_ne!(status, 0);
    assert!(!out.contains("configured") && log.contains("host"));
    assert_eq!(run(code, &[("NTNT_EMAIL_MODE", "log")]).2, 0);
}

#[test]
fn email_does_not_install_incomplete_smtp_settings() {
    let source = r#"import { configure_email } from "std/email"
print(is_err(try { configure_email(map { "from": "sender@example.com" }) }))
print(is_err(try { configure_email(map { "from": "sender@example.com", "host": "smtp.invalid", "username": Some("user"), "password": None }) }))"#;
    let (out, err, status) = run(source, &[]);
    assert_eq!(status, 0, "{err}");
    assert_eq!(out.lines().collect::<Vec<_>>(), ["true", "true"]);
}

#[test]
fn invalid_default_sender_preserves_the_working_configuration() {
    let code = r#"import { configure_email, send_email } from "std/email"
configure_email(map { "transport": "log", "from": "sender@example.com" })
let changed = try { configure_email(map { "transport": Some("log"), "from": Some("invalid-sender") }) }
print(is_err(changed))
let sent = send_email(map { "to": "user@example.com", "subject": "after-rejection", "text": "test" })
print(is_ok(sent))"#;
    let (out, log, status) = run(code, &[]);
    assert_eq!(status, 0, "{log}");
    assert_eq!(out.lines().collect::<Vec<_>>(), ["true", "true"]);
    assert_eq!(log.matches("[EMAIL:log]").count(), 1);
    assert!(log.contains("after-rejection"));
}

#[test]
fn a_bad_override_fails_only_its_message_before_log_delivery() {
    let code = r#"
import { configure_email, send_email_batch } from "std/email"
configure_email(map { "transport": "log", "from": "dev@example.com" })
let batch = unwrap(send_email_batch([
    map { "to": "skip@example.com", "subject": "Wrong sender", "text": "x", "from": Err("private detail") },
    map { "to": "skip@example.com", "subject": "Incomplete", "text": "x", "html": Some(3) },
    map { "to": [Some("user@example.com")], "subject": Ok("Welcome"), "text": "ok", "bcc": Some("hidden@example.com") }
]))
for item in batch { match item { Ok(r) => print(r["transport"]), Err(e) => print(e) } }
"#;
    let (out, log, status) = run(code, &[("NTNT_EMAIL_MODE", "log")]);
    assert_eq!(status, 0, "{log}");
    let lines: Vec<_> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(
        lines[0].contains("from") && lines[0].contains("Err"),
        "{out}"
    );
    assert!(
        lines[1].contains("html") && lines[1].contains("Int"),
        "{out}"
    );
    assert_eq!(lines[2], "log");
    assert_eq!(log.matches("[EMAIL:log]").count(), 1, "{log}");
    assert!(
        log.contains("user@example.com") && log.contains("Welcome"),
        "{log}"
    );
    assert!(!log.contains("hidden@example.com") && !log.contains("skip@example.com"));
    assert!(!out.contains("private detail") && !log.contains("private detail"));
}

#[test]
fn send_email_with_log_transport() {
    let code = r#"
import { configure_email, send_email } from "std/email"

configure_email(map { "transport": "log", "from": "dev@localhost" })

match send_email(map { "to": "user@example.com", "subject": "Welcome!", "text": "Hello!" }) {
    Ok(result) => {
        print("sent via " + result["transport"])
        print(len(result["message_id"]) > 0)
    },
    Err(e) => print("unexpected err: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run(code, &[]);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("sent via log"), "{stdout}");
    assert!(stdout.contains("true"), "message id present: {stdout}");
    assert!(
        stderr.contains("[EMAIL:log]") && stderr.contains("user@example.com"),
        "log transport should print the email: {stderr}"
    );
}

#[test]
fn send_email_requires_configuration() {
    let code = r#"
import { send_email } from "std/email"

let r = send_email(map { "to": "a@b.co", "subject": "Hi", "text": "x" })
    otherwise { print("caught: #{err}") return }
print("unexpected: " + str(r))
"#;
    let (stdout, _stderr, exit_code) = run(code, &[]);
    assert_eq!(exit_code, 0);
    assert!(
        stdout.contains("configure_email() has not been called"),
        "{stdout}"
    );
}

#[test]
fn bad_options_are_err_values_not_crashes() {
    let code = r#"
import { configure_email, send_email } from "std/email"

configure_email(map { "transport": "log", "from": "dev@localhost" })

match send_email(map { "to": "not an address", "subject": "Hi", "text": "x" }) {
    Ok(_) => print("unexpected ok"),
    Err(e) => print("err: " + e)
}
match send_email(map { "to": "a@b.co", "subject": "Hi" }) {
    Ok(_) => print("unexpected ok"),
    Err(e) => print("err: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run(code, &[]);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Invalid email address"), "{stdout}");
    assert!(
        stdout.contains("\"text\" and/or \"html\""),
        "missing body message: {stdout}"
    );
}

#[test]
fn batch_reports_per_email_results() {
    let code = r#"
import { configure_email, send_email_batch } from "std/email"

configure_email(map { "transport": "log", "from": "dev@localhost" })

match send_email_batch([
    map { "to": "a@b.co", "subject": "One", "text": "x" },
    map { "to": "broken", "subject": "Two", "text": "x" },
    map { "to": "c@d.co", "subject": "Three", "text": "x" }
]) {
    Ok(results) => {
        print("count: " + str(len(results)))
        match results[0] { Ok(_) => print("0 ok"), Err(_) => print("0 err") }
        match results[1] { Ok(_) => print("1 ok"), Err(_) => print("1 err") }
        match results[2] { Ok(_) => print("2 ok"), Err(_) => print("2 err") }
    },
    Err(e) => print("unexpected: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run(code, &[]);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("count: 3"), "{stdout}");
    assert!(stdout.contains("0 ok"), "{stdout}");
    assert!(
        stdout.contains("1 err"),
        "one bad email doesn't stop the rest: {stdout}"
    );
    assert!(stdout.contains("2 ok"), "{stdout}");
}

#[test]
fn batch_records_non_map_entries_as_per_email_errors() {
    let code = r#"
import { configure_email, send_email_batch } from "std/email"

configure_email(map { "transport": "log", "from": "dev@localhost" })

match send_email_batch([
    map { "to": "a@b.co", "subject": "One", "text": "x" },
    "not a map",
    map { "to": "c@d.co", "subject": "Three", "text": "x" }
]) {
    Ok(results) => {
        print("count: " + str(len(results)))
        match results[1] { Ok(_) => print("1 ok"), Err(e) => print("1 err: " + e) }
        match results[2] { Ok(_) => print("2 ok"), Err(_) => print("2 err") }
    },
    Err(e) => print("unexpected hard failure: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run(code, &[]);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("count: 3"), "{stdout}");
    assert!(
        stdout.contains("1 err") && stdout.contains("requires a map"),
        "non-map entry is a per-email Err: {stdout}"
    );
    assert!(stdout.contains("2 ok"), "later emails still send: {stdout}");
}

#[test]
fn env_var_forces_log_mode_over_smtp_config() {
    // SMTP config pointing nowhere, but NTNT_EMAIL_MODE=log short-circuits
    // before any connection attempt
    let code = r#"
import { configure_email, send_email } from "std/email"

configure_email(map { "host": "smtp.invalid.example", "from": "a@b.co" })

match send_email(map { "to": "user@example.com", "subject": "Hi", "text": "x" }) {
    Ok(result) => print("via " + result["transport"]),
    Err(e) => print("unexpected err: " + e)
}
"#;
    let (stdout, stderr, exit_code) = run(code, &[("NTNT_EMAIL_MODE", "log")]);
    assert_eq!(exit_code, 0, "stderr: {stderr}");
    assert!(stdout.contains("via log"), "{stdout}");
}
