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
fn provider_options_check_only_known_literals() {
    let script = |extra: &str| {
        format!(
            r#"import {{ enable_auth }} from "std/auth"
fn configure(flag, names, extras) {{
  enable_auth([map {{ "name": "app", "client_id": "client", "authorize_url": "https://idp.invalid/a", "token_url": "https://idp.invalid/t", {extra} }}])
}}"#
        )
    };
    for options in [
        r#""use_pkce": flag, "scopes": names, "extra_params": extras"#,
        r#""use_pkce": Some(true), "supports_oidc": Ok(flag), "scopes": ["email", flag], "extra_params": map { "prompt": flag }"#,
        r#""use_pkce": "bad", "use_pkce": flag, "scopes": [flag]"#,
        r#""extra_params": map { "client_id": None }"#,
        r#""extra_params": map { "state": "replaced", flag: "login" }"#,
        r#""extra_params": map { 7: true, "7": "login" }"#,
    ] {
        assert!(lint(&script(options), true).is_empty());
    }
    for (options, field) in [
        (
            r#""use_pkce": "PRIVATE_VALUE", "scopes": names"#,
            "use_pkce",
        ),
        (r#""scopes": [flag, 2], "supports_oidc": flag"#, "scopes"),
        (r#""extra_params": map { "prompt": true }"#, "extra_params"),
        (
            r#""extra_params": map { flag: "login", "state": "bad" }"#,
            "extra_params",
        ),
        (
            r#""extra_params": map { "7": "login", 7: true }"#,
            "extra_params",
        ),
        (r#"flag: names, "use_pkce": "bad""#, "use_pkce"),
    ] {
        let issues = lint(&script(options), false);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0]["message"].as_str().unwrap().contains(field),
            "{issues:?}"
        );
        assert!(!issues[0].to_string().contains("PRIVATE_VALUE"));
    }
}

#[test]
fn provider_defaults_survive_absence_but_not_invalid_values() {
    let program = r#"import { oauth } from "std/auth"
let twitter = oauth("twitter", "id", "fixture", map { "use_pkce": Ok(None), "scopes": None })
print(twitter["use_pkce"])
print(twitter["scopes"])
let own = oauth("own", map { "client_id": "id", "authorize_url": "https://idp.invalid/a", "token_url": "https://idp.invalid/t", "issuer": Some("https://idp.invalid"), "supports_oidc": Some(false) })
print(own["supports_oidc"])
print(own["scopes"])"#;
    let mut run = fixture::Fixture::start(program, &["run"], &[]);
    assert!(run.wait().success(), "{}", run.stderr());
    assert_eq!(
        run.stdout().lines().collect::<Vec<_>>(),
        [
            "true",
            "[users.read, tweet.read]",
            "false",
            "[openid, email, profile]"
        ]
    );
    for (provider, opts, reason) in [
        ("github", r#""use_pkce": Ok(true)"#, "does not support PKCE"),
        ("google", r#""use_pkce": Some("false")"#, "use_pkce"),
        ("google", r#""scopes": [Ok("email"), None]"#, "scopes"),
        (
            "google",
            r#""prompt": Err(get_env("TEST_DETAIL"))"#,
            "extra_params",
        ),
        ("google", r#""state": Some("ignored")"#, "extra_params"),
        (
            "google",
            r#""unknown_setting": Some("not-public")"#,
            "extra_params",
        ),
    ] {
        let src = format!(
            r#"import {{ oauth }} from "std/auth"
let p = oauth("{provider}", "id", "fixture", map {{ {opts} }})
print("accepted")"#
        );
        let mut run =
            fixture::Fixture::start(&src, &["run"], &[("TEST_DETAIL", "not-for-display")]);
        assert!(!run.wait().success(), "{opts}");
        assert!(
            run.stderr().contains(reason)
                && !run.stderr().contains("not-for-display")
                && !run.stdout().contains("accepted")
        );
    }
}

#[test]
fn provider_errors_keep_the_location_without_printing_nearby_credentials() {
    for (call, reason) in [
        (
            r#"oauth("google", "client", "PRIVATE_FIXTURE", map { "prompt": Err("no") })"#,
            "extra_params",
        ),
        (
            r#"oauth("github", "client", "PRIVATE_FIXTURE", map { "use_pkce": Some(true) })"#,
            "does not support PKCE",
        ),
        (
            r#"enable_auth([map { "name": "manual", "client_id": "id", "client_secret": "PRIVATE_FIXTURE", "authorize_url": "https://idp.invalid/a", "token_url": "https://idp.invalid/t", "use_pkce": Err("no") }])"#,
            "use_pkce",
        ),
    ] {
        let src = format!("import {{ oauth, enable_auth }} from \"std/auth\"\n{call}\nprint(\"ADJACENT_FIXTURE\")");
        let mut run = fixture::Fixture::start(&src, &["run"], &[("NTNT_ENV", "production")]);
        assert!(!run.wait().success());
        let err = run.stderr();
        assert!(
            err.contains("fixture.tnt:2") && err.contains(reason),
            "{err}"
        );
        assert!(!err.contains("PRIVATE_FIXTURE") && !err.contains("ADJACENT_FIXTURE"));
    }
}

#[test]
fn oauth_discovery_validates_before_fetching_without_quoting_credentials() {
    for (tail, reason) in [
        (r#", map {}"#, "client_secret"),
        (
            r#", "PRIVATE_FIXTURE", map { "use_pkce": Err("failed") }"#,
            "use_pkce",
        ),
        (r#", "PRIVATE_FIXTURE", false"#, "options"),
        (
            r#", "PRIVATE_FIXTURE", map { "use_pkce": "false" }"#,
            "use_pkce",
        ),
        (
            r#", "PRIVATE_FIXTURE", map { "scopes": ["openid", None] }"#,
            "scopes",
        ),
        (
            r#", "PRIVATE_FIXTURE", map { "scopes": Err("PRIVATE_FIXTURE") }"#,
            "scopes",
        ),
        (
            r#", "PRIVATE_FIXTURE", map { "use_pcke": true }"#,
            "options",
        ),
        (r#", "PRIVATE_FIXTURE", map {}, true"#, "arguments"),
    ] {
        let src = format!(
            r#"import {{ oauth_discover }} from "std/auth"
let p = oauth_discover("invalid-url", "id"{tail})
print("ADJACENT_FIXTURE")"#
        );
        let mut run = fixture::Fixture::start(&src, &["run"], &[]);
        assert!(!run.wait().success(), "accepted {tail}");
        let error = run.stderr();
        assert!(
            error.contains("fixture.tnt:2") && error.contains(reason),
            "{error}"
        );
        assert!(!error.contains("PRIVATE_FIXTURE") && !error.contains("ADJACENT_FIXTURE"));
    }
}

#[test]
fn oauth_rejects_options_in_unused_argument_positions() {
    let source = r#"import { oauth } from "std/auth"
let custom = map { "client_id": "id", "authorize_url": "https://idp.invalid/a", "token_url": "https://idp.invalid/t" }
let settings = map { "use_pkce": Some(true) }
print(is_err(try { oauth("own", custom, settings) }))
print(is_err(try { oauth("google", "id", "", map {}, settings) }))"#;
    let mut run = fixture::Fixture::start(source, &["run"], &[]);
    assert!(run.wait().success(), "{}", run.stderr());
    assert_eq!(run.stdout().lines().collect::<Vec<_>>(), ["true", "true"]);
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
