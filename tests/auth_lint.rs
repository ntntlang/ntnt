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
fn return_to_requested_url_is_a_bool_option() {
    assert!(lint(
        r#"import { enable_auth } from "std/auth"
enable_auth([], map { "after_login": "/", "return_to_requested_url": true })"#,
        true
    )
    .is_empty());
    let issues = lint(
        r#"import { enable_auth } from "std/auth"
enable_auth([], map {
    "return_to_requested_url": "yes"
})"#,
        false,
    );
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0]["line"], 3);
    let message = issues[0]["message"].as_str().unwrap();
    assert!(
        message.contains("return_to_requested_url") && message.contains("bool"),
        "{message}"
    );
}

#[test]
fn destination_helpers_type_check_with_their_documented_idioms() {
    // safe_return_to returns an optional string: `??`, `otherwise` and
    // passing it on to sign_in_url all type-check.
    lint(
        r#"import { safe_return_to, sign_in_url } from "std/auth"
import { redirect } from "std/http/server"
fn finish(value: String) -> Response {
    return redirect(safe_return_to(value) ?? "/dashboard")
}
fn finish_or_fail(value: String) -> Response {
    let next = safe_return_to(value) otherwise { return redirect("/") }
    return redirect(next)
}
fn hand_off(value: String) -> String {
    return sign_in_url(safe_return_to(value), "/login")
}"#,
        true,
    );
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
fn pipe_supplies_the_provider_argument() {
    assert!(lint(
        r#"import { enable_auth } from "std/auth"
[] |> enable_auth("admin")"#,
        true
    )
    .is_empty());
}

#[test]
fn piped_providers_and_config_maps_keep_their_locations() {
    for (source, key) in [
        ("[42]\n    |> enable_auth(\"admin\")", "index 0"),
        ("[42] |> enable_auth", "index 0"),
        (
            r#"map { "providers": [], "session_ttl": 0 } |> enable_auth()"#,
            "session_ttl",
        ),
        (
            r#"[] |> enable_auth("admin", map { "cookie_http_only": 1 })"#,
            "cookie_http_only",
        ),
    ] {
        let issues = lint(source, false);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0]["line"], 1, "{issues:?}");
        assert!(
            issues[0]["message"].as_str().unwrap().contains(key),
            "{issues:?}"
        );
    }
}

#[test]
fn negative_keys_do_not_mask_invalid_ttls() {
    let issues = lint(
        r#"enable_auth([], map { "session_ttl": 0, -1: true })"#,
        false,
    );
    assert_eq!(issues.len(), 2, "{issues:?}");
}

#[test]
fn interpolation_reports_the_outer_source_line() {
    let issues = lint(
        r##"import { enable_auth } from "std/auth"

let label = "test #{enable_auth([], map { "session_ttl": 0 })}"
"##,
        false,
    );
    assert_eq!(issues[0]["line"], 3, "{issues:?}");
    assert!(issues[0]["message"]
        .as_str()
        .unwrap()
        .contains("session_ttl"));
}

#[test]
fn ordinary_calls_outside_the_server_action_arity_are_not_auth() {
    assert!(lint(
        r#"import { enable_auth } from "std/auth"
fn user(enable_auth) { return enable_auth() }
print(user(fn() { return 123 }))"#,
        true
    )
    .is_empty());
    lint(
        "import { enable_auth } from \"std/auth\"\nenable_auth()",
        false,
    );
    assert!(lint(
        "fn enable_auth(a,b,c,d) { return 10 }\nenable_auth(1,2,3,4)",
        true
    )
    .is_empty());
    assert!(lint("fn enable_auth() { return 42 }\nenable_auth()", true).is_empty());
}

#[test]
fn computed_provider_fields_do_not_hide_known_errors() {
    for (fields, key) in [
        (r#""name": 42, "client_id": dynamic"#, "name"),
        (r#""name": dynamic, "client_id": dynamic"#, "authorize_url"),
    ] {
        let source = format!("fn configure(dynamic) {{ enable_auth([map {{ {fields} }}]) }}");
        let issues = lint(&source, false);
        assert!(
            issues[0]["message"].as_str().unwrap().contains(key),
            "{issues:?}"
        );
    }
    assert!(lint(r#"fn configure(dynamic) {
        enable_auth([map { "name": dynamic, "client_id": dynamic, "authorize_url": dynamic, "token_url": dynamic }])
    }"#, true).is_empty());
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
