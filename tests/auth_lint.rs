#[path = "support/system_fixture.rs"]
mod fixture;

use serde_json::Value;

fn lint(source: &str, success: bool) -> Vec<Value> {
    let mut cmd = fixture::Fixture::start(source, &["lint"], &[("NTNT_LINT_MODE", "default")]);
    let status = cmd.wait();
    let report: Value = serde_json::from_str(&cmd.stdout()).unwrap();
    assert_eq!(report["summary"]["total_files"], 1, "{report}");
    assert_eq!(status.success(), success, "{report}");
    report["files"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["issues"].as_array().unwrap())
        .filter(|issue| issue["rule"] == "auth_config")
        .cloned()
        .collect()
}

#[test]
fn literal_auth_option_reports_the_key_not_an_earlier_string() {
    let issues = lint(
        r#"import { enable_auth } from "std/auth"
let label = "login_url"
enable_auth([], map {
    "session_secret": "PRIVATE_VALUE",
    "login_url": "/login"
})"#,
        false,
    );
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0]["severity"], "error");
    assert_eq!(issues[0]["line"], 5);
    assert_eq!(issues[0]["column"], 5);
    assert!(issues[0]["message"].as_str().unwrap().contains("login_url"));
    assert!(issues[0]["hint"].is_string());
    assert!(!issues[0].to_string().contains("PRIVATE_VALUE"));
}

#[test]
fn validates_static_fields_alongside_dynamic_values_and_providers() {
    let issues = lint(
        r#"import { enable_auth } from "std/auth"
fn configure(providers, secret) {
    enable_auth(providers, "admin", map {
        "session_secret": secret,
        "protected_paths": ["/one", "/two"],
        "cookie_same_site": "INVALID_PRIVATE",
        "refresh_throttle": -1,
        "session_ttl": 0,
        "cookie_http_only": "yes"
    })
}"#,
        false,
    );
    let positions: Vec<_> = issues.iter().map(|i| i["line"].as_u64().unwrap()).collect();
    assert_eq!(positions, [6, 7, 8, 9], "{issues:?}");
    assert!(!format!("{issues:?}").contains("INVALID_PRIVATE"));
}

#[test]
fn local_auth_and_unknown_values_are_not_errors() {
    let source = r#"import { enable_auth } from "std/auth"
enable_auth([], map { "cookie_http_only": true, "cookie_same_site": "strict" })
enable_auth([], "admin", map { "cookie_http_only": false, "session_store": "memory" })
fn configure(opts, key, value) {
    enable_auth([], opts)
    enable_auth([], map { "session_ttl": 0, "session_ttl": value })
    enable_auth([], map { "session_ttl": 0, key: value })
    enable_auth([], map { "after_login": false, "success_url": value })
}"#;
    assert!(lint(source, true).is_empty());
}

#[test]
fn diagnoses_overloads_and_missing_provider_fields() {
    for (call, expected) in [
        (r#"[], "auth", map {}"#, "preset"),
        ("[], map {}, map {}", "overrides"),
        (r#"map { "session_store": "memory" }"#, "providers"),
        (
            r#"map { "providers": [], "session_store": "invalid" }"#,
            "session_store",
        ),
        (r#"[map { "name": "example" }]"#, "authorize_url"),
        ("[], 42", "preset"),
        (r#"[], "admin", false"#, "overrides"),
    ] {
        let source = format!("import {{ enable_auth }} from \"std/auth\"\nenable_auth({call})");
        let issues = lint(&source, false);
        assert!(
            issues
                .iter()
                .any(|i| i["message"].as_str().unwrap().contains(expected)),
            "{call}: {issues:?}"
        );
    }
}

#[test]
fn provider_positions_survive_computed_entries() {
    let issues = lint(
        r#"import { enable_auth } from "std/auth"
fn configure(provider) {
  enable_auth([provider,
    map { "name": "example" }
  ])
}"#,
        false,
    );
    assert_eq!(issues[0]["line"], 4, "{issues:?}");
    assert!(issues[0]["message"].as_str().unwrap().contains("index 1"));
}

#[test]
fn integer_keys_and_combined_map_options_follow_runtime_rules() {
    for args in [
        r#"[], map { 123: true }"#,
        r#"map { "providers": [], "_provider": true }"#,
    ] {
        let issues = lint(
            &format!("import {{ enable_auth }} from \"std/auth\"\nenable_auth({args})"),
            false,
        );
        assert!(issues[0]["message"]
            .as_str()
            .unwrap()
            .contains("unknown option"));
    }
}
