#[path = "support/bounded_output.rs"]
mod bounded_output;
#[path = "support/system_fixture.rs"]
mod fixture;

use bounded_output::BoundedOutput;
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
enable_auth([], map { "protected_paths": ["/a"], "return_to_requested_url": true })"#,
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
fn a_computed_provider_setting_is_left_to_the_running_app() {
    let provider = |more: &str| {
        format!(
            "import {{ enable_auth }} from \"std/auth\"\nfn configure(flag, id) {{\n    enable_auth([map {{ \"name\": \"own\", \"client_id\": id, \"authorize_url\": \"https://a.example/a\", \"token_url\": \"https://a.example/t\", {more} }}])\n}}"
        )
    };
    for computed in [
        r#""use_pkce": flag"#,
        r#""use_pkce": Some(flag)"#,
        r#""scopes": [flag, "email"]"#,
        r#""extra_params": map { "prompt": flag }"#,
    ] {
        let issues = lint(&provider(computed), true);
        assert!(issues.is_empty(), "{computed}: {issues:?}");
    }
    let issues = lint(&provider(r#""use_pkce": "yes""#), false);
    let message = issues[0]["message"].as_str().unwrap();
    assert!(message.contains("must be a Bool"), "{message}");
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

/// The issues of an app with these files, linted as a whole.
fn lint_app(files: &[(&str, &str)], target: &str) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["lint", "--quiet", target])
        .env("NTNT_LINT_MODE", "default")
        .current_dir(dir.path())
        .bounded_output();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let files = report["files"].as_array().unwrap();
    files
        .iter()
        .flat_map(|f| f["issues"].as_array().unwrap())
        .filter(|issue| issue["rule"] == "auth_config")
        .cloned()
        .collect()
}

#[test]
fn a_destination_that_nothing_takes_to_the_sign_in_is_reported() {
    let server = |options: &str| {
        format!(
            "import {{ enable_auth, oauth }} from \"std/auth\"\nenable_auth([oauth(\"google\", \"id\", \"secret\")], map {{\n    \"session_secret\": \"fixture-secret-0123456789-abcdefghij\",\n    \"return_to_requested_url\": {options}\n}})\nlisten(0)\n"
        )
    };
    let on = server("true");
    let own = "import { get_user } from \"std/auth\"\nimport { redirect } from \"std/http/server\"\nexport fn members(req) {\n    let user = get_user(req) otherwise { return redirect(\"/login\") }\n    return user\n}\n";
    let forwards = own
        .replace("get_user }", "get_user, sign_in_url }")
        .replace(
            "redirect(\"/login\")",
            "redirect(sign_in_url(req, \"/login\"))",
        );
    let by_hand = "fn link(page) { return \"/auth/google?return_to=#{page}\" }\n";
    let imports = format!("import {{ members }} from \"./lib/guard\"\n{on}");

    let found = lint_app(&[("server.tnt", &on), ("lib/guard.tnt", own)], ".");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["line"], 4, "{found:?}");
    assert_eq!(found[0]["severity"], "warning", "{found:?}");
    assert_eq!(lint_app(&[("server.tnt", &on)], "server.tnt").len(), 1);
    // An import alone takes nothing along.
    let imported = own.replace("get_user }", "get_user, sign_in_url }");
    let found = lint_app(&[("server.tnt", &on), ("lib/guard.tnt", &imported)], ".");
    let none = server("true,\n    \"protected_paths\": []");
    assert_eq!(lint_app(&[("server.tnt", &none)], ".").len(), 1);
    assert_eq!(found.len(), 1, "{found:?}");

    for (files, target) in [
        // Another file takes it along, in one way or another.
        (
            vec![("server.tnt", on.as_str()), ("lib/guard.tnt", &forwards)],
            ".",
        ),
        (
            vec![("server.tnt", &on), ("routes/login.tnt", by_hand)],
            ".",
        ),
        // One file of several doesn't tell.
        (
            vec![("server.tnt", &imports), ("lib/guard.tnt", own)],
            "server.tnt",
        ),
        // std/auth does it, or the option is off.
        (
            vec![(
                "server.tnt",
                &server("true,\n    \"protected_paths\": [\"/a\"]"),
            )],
            ".",
        ),
        (
            vec![("server.tnt", &server("false")), ("lib/guard.tnt", own)],
            ".",
        ),
        // Files that are loaded without an import.
        (
            vec![("server.tnt", &format!("{on}routes(\"routes\")\n"))],
            "server.tnt",
        ),
        // Not an option of `enable_auth`.
        (
            vec![(
                "server.tnt",
                "let sent = map { \"return_to_requested_url\": true }\nprint(sent)\n",
            )],
            ".",
        ),
    ] {
        let found = lint_app(&files, target);
        assert!(found.is_empty(), "{files:?}: {found:?}");
    }
}
