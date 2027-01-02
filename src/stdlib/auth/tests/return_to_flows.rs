//! Unit boundaries not covered by the live guard → OAuth → page round trip.
use super::*;

const PAGE: &str = "/reports/42?view=history&tag=a&tag=b&q=a%20b";
const ENCODED_PAGE: &str = "/reports/42%3Fview%3Dhistory%26tag%3Da%26tag%3Db%26q%3Da%2520b";

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn request(method: &str, path: &str, query: &str) -> Value {
    Value::Map(HashMap::from([
        ("method".into(), text(method)),
        ("path".into(), text(path)),
        ("query".into(), text(query)),
    ]))
}

fn query_page(page: &str) -> Value {
    Value::Map(HashMap::from([("return_to".into(), text(page))]))
}

#[test]
fn option_defaults_off_and_requires_a_bool() {
    let parse = |value| {
        parse_enable_auth_args(&[
            Value::array(vec![]),
            Value::Map(HashMap::from([("return_to_requested_url".into(), value)])),
        ])
    };
    assert!(
        !parse_enable_auth_args(&[Value::array(vec![])])
            .unwrap()
            .return_to_requested_url
    );
    assert!(parse(Value::Bool(true)).unwrap().return_to_requested_url);
    let error = parse(text("yes")).unwrap_err().to_string();
    assert!(
        error.contains("return_to_requested_url") && error.contains("bool"),
        "{error}"
    );
}

#[test]
fn guard_carries_only_safe_page_navigations() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_test_auth_with(SessionStore::Memory, |c| c.return_to_requested_url = true);
    let denial = |req| expect_map(*enforce_auth_for_request(&req, true).unwrap_err());
    for (method, path, location) in [
        ("HEAD", "/reports/42/", "/auth?return_to=/reports/42/"),
        ("GET", "//reports/42", "/auth"),
        ("GET", "/a/../b", "/auth"),
        ("POST", "/x", "/auth"),
        ("PUT", "/x", "/auth"),
        ("PATCH", "/x", "/auth"),
        ("DELETE", "/x", "/auth"),
    ] {
        assert_eq!(
            header_string(&denial(request(method, path, "")), "Location"),
            location,
            "{method} {path}"
        );
    }
    let mut api = expect_map(request("GET", "/x", ""));
    api.insert(
        "headers".into(),
        Value::Map(HashMap::from([("accept".into(), text("application/json"))])),
    );
    assert_eq!(map_int(&denial(Value::Map(api)), "status"), 401);
    reset_auth_test_state();
}

#[test]
fn sign_in_page_links_keep_safe_destinations_on_site() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_test_auth_with(SessionStore::Memory, |c| {
        c.return_to_requested_url = true;
        c.providers = ["github", "google"]
            .map(|name| ProviderConfig {
                name: name.into(),
                ..ProviderConfig::default()
            })
            .to_vec();
    });
    let index = |page| {
        let req = Value::Map(HashMap::from([("query_params".into(), query_page(page))]));
        expect_map(handle_auth_index(&[req]).unwrap())
    };
    let page = index(PAGE);
    for provider in ["github", "google"] {
        assert!(map_string(&page, "body").contains(&format!(
            "href=\"/auth/{provider}?return_to={ENCODED_PAGE}\""
        )));
    }
    assert_eq!(header_string(&page, "Referrer-Policy"), "same-origin");
    for invalid in ["", "//evil.example", "/auth/google"] {
        let plain = index(invalid);
        assert!(!map_string(&plain, "body").contains("return_to="));
        assert_eq!(header_string(&plain, "Referrer-Policy"), "");
    }
    reset_auth_test_state();
}

/// The text of a `String` value, or of the `Some` in an `Option`.
fn text_of(value: Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text),
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } if enum_name == "Option" => match (variant.as_str(), values.as_slice()) {
            ("Some", [Value::String(text)]) => Some(text.clone()),
            ("None", []) => None,
            other => panic!("unexpected option {other:?}"),
        },
        other => panic!("expected a string or option, got {other:?}"),
    }
}

#[test]
fn public_helpers_share_the_destination_check() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    let module = init();
    let safe_return_to =
        |args: &[Value]| text_of(module_fn(&module, "safe_return_to")(args).unwrap());
    let sign_in_url = module_fn(&module, "sign_in_url");
    let url = |args: &[Value]| text_of(sign_in_url(args).unwrap()).unwrap();

    // Validation needs no auth configuration.
    assert_eq!(safe_return_to(&[text(PAGE)]).as_deref(), Some(PAGE));
    for unsafe_target in [
        "//evil.example",
        "/\\evil.example",
        "https://evil.example",
        "/auth",
    ] {
        assert_eq!(
            safe_return_to(&[text(unsafe_target)]),
            None,
            "{unsafe_target}"
        );
    }
    assert_eq!(safe_return_to(&[Value::none()]), None);
    assert_eq!(
        safe_return_to(&[Value::some(text(PAGE))]).as_deref(),
        Some(PAGE),
        "an optional destination, such as safe_return_to's own result"
    );
    assert!(module_fn(&module, "safe_return_to")(&[Value::Int(1)]).is_err());
    assert!(module_fn(&module, "safe_return_to")(&[Value::some(Value::Int(1))]).is_err());
    assert!(
        sign_in_url(&[text(PAGE)]).is_err(),
        "sign_in_url needs enable_auth"
    );

    init_test_auth_with(SessionStore::Memory, |c| c.return_to_requested_url = true);
    let (path, query) = PAGE.split_once('?').unwrap();
    assert_eq!(
        url(&[request("GET", path, query)]),
        format!("/auth?return_to={ENCODED_PAGE}")
    );
    assert_eq!(
        url(&[request("POST", path, query), text("/login")]),
        "/login"
    );
    assert_eq!(
        url(&[text(PAGE), text("/auth/github")]),
        format!("/auth/github?return_to={ENCODED_PAGE}")
    );
    assert_eq!(
        url(&[text("/x"), text("/login?tab=email")]),
        "/login?tab=email&return_to=/x"
    );
    assert_eq!(url(&[text("//evil.example"), text("/login")]), "/login");
    assert_eq!(url(&[Value::none(), text("/login")]), "/login");
    assert_eq!(
        url(&[Value::some(text(PAGE)), text("/login")]),
        format!("/login?return_to={ENCODED_PAGE}")
    );
    for path in [
        "https://evil.example/login",
        "//evil.example",
        "login",
        "/login#x",
    ] {
        assert!(sign_in_url(&[text(PAGE), text(path)]).is_err(), "{path}");
    }
    assert!(sign_in_url(&[Value::Int(1)]).is_err());

    reset_auth_test_state();
    init_test_auth(SessionStore::Memory);
    assert_eq!(url(&[request("GET", path, query)]), "/auth");
    assert_eq!(url(&[text(PAGE), text("/login")]), "/login");
    reset_auth_test_state();
}

#[test]
fn oauth_return_does_not_copy_the_requested_page_into_email() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    clear_magic_link_flow_test_events();
    init_test_auth_with(SessionStore::Memory, |config| {
        config.return_to_requested_url = true
    });
    store_magic_flow_active_user("magic@example.com");
    let mut request = expect_map(magic_flow_request(
        "POST",
        "/email-login",
        "email=magic%40example.com",
    ));
    request.insert("query_params".into(), query_page(PAGE));
    let options = magic_flow_options(test_flow_deliver, test_flow_authorize);
    run_magic_link_flow(&[Value::Map(request), options], &mut invoke_test_flow).unwrap();
    assert!(
        magic_link_flow_test_events().iter().any(|event| event
            .starts_with("deliver:https://auth.example.com/email-login/consume#token=")),
        "OAuth destinations must not change the emailed URL"
    );
    reset_auth_test_state();
}

#[test]
fn a_failed_sign_in_keeps_the_requested_page() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let (suffix, cookie) =
        browser_binding::bind("", &request("GET", "/", ""), &AuthConfig::default()).unwrap();
    let browser = cookie.split(';').next().unwrap();
    let start = |failure_url: &str, enabled: bool| {
        reset_auth_test_state();
        init_test_auth_with(SessionStore::Memory, |c| {
            c.return_to_requested_url = enabled;
            c.failure_url = failure_url.into();
        });
        let attempt = |state: &str, page: Option<&str>| {
            let state = OAuthState {
                state: format!("{state}{suffix}"),
                nonce: None,
                pkce_verifier: None,
                provider: "removed".into(),
                redirect_url: "https://app.invalid/callback".into(),
                remember_me: false,
                device_name: None,
                user_agent_hash: None,
                last_ip_hash: None,
                return_to: page.map(Into::into),
                created_at: chrono::Utc::now().timestamp(),
            };
            storage::store_oauth_state_record(storage::AuthStorageBackend::Memory, &state).unwrap();
        };
        attempt("cancelled", Some(PAGE));
        attempt("failed", Some(PAGE));
        attempt("no-page", None);
        attempt("unsafe", Some("//evil.example"));
    };
    let callback = |params: &[(&str, &str)]| {
        let query = params.iter().map(|(k, v)| {
            let value = if *k == "state" {
                text(&format!("{v}{suffix}"))
            } else {
                text(v)
            };
            (k.to_string(), value)
        });
        let request = HashMap::from([
            ("query_params".into(), Value::Map(query.collect())),
            (
                "headers".into(),
                Value::Map(HashMap::from([("cookie".into(), text(browser))])),
            ),
        ]);
        let response = expect_map(handle_auth_callback(&[Value::Map(request)]).unwrap());
        header_string(&response, "Location")
    };
    let denied = ("error", "access_denied");
    let login = "/login?error=auth_failed";

    start(login, true);
    let kept = format!("{login}&return_to={ENCODED_PAGE}");
    assert_eq!(callback(&[denied, ("state", "cancelled")]), kept);
    assert_eq!(
        callback(&[denied, ("state", "cancelled")]),
        login,
        "used up"
    );
    assert_eq!(callback(&[("code", "x"), ("state", "failed")]), kept);
    for state in ["no-page", "unsafe", "unknown"] {
        assert_eq!(callback(&[denied, ("state", state)]), login, "{state}");
    }
    // The callback's own query never names the page.
    assert_eq!(callback(&[denied, ("return_to", "/x")]), login);

    for (failure_url, enabled) in [(login, false), ("https://other.example/login", true)] {
        start(failure_url, enabled);
        assert_eq!(callback(&[denied, ("state", "cancelled")]), failure_url);
        assert_eq!(callback(&[("code", "x"), ("state", "failed")]), failure_url);
    }
    reset_auth_test_state();
}
