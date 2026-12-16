//! Returning to the requested page after sign-in (#545): the guard, the
//! built-in sign-in page, OAuth start and exchange, the public helpers and
//! `magic_link_flow`, with the option on and off. A live server and a
//! loopback provider exercise the whole OAuth flow in
//! `tests/auth_return_to_tests.rs`.
use super::*;

const PAGE: &str = "/reports/42?view=history&tag=a&tag=b&q=a%20b";
const ENCODED_PAGE: &str = "/reports/42%3Fview%3Dhistory%26tag%3Da%26tag%3Db%26q%3Da%2520b";

/// `after_login` and `after_failure` differ, so a fallback after a completed
/// sign-in is distinguishable from a failed one.
const AFTER_LOGIN: &str = "/home";
const AFTER_FAILURE: &str = "/sign-in-failed";

fn init_return_to_auth(enabled: bool, providers: &[&str]) {
    init_test_auth_with(SessionStore::Memory, |config| {
        config.return_to_requested_url = enabled;
        config.success_url = AFTER_LOGIN.to_string();
        config.failure_url = AFTER_FAILURE.to_string();
        config.providers = providers
            .iter()
            .map(|name| ProviderConfig {
                name: name.to_string(),
                client_id: "fixture-client".to_string(),
                client_secret: "fixture-secret".to_string(),
                authorize_url: "https://idp.example/authorize".to_string(),
                token_url: "https://idp.example/token".to_string(),
                use_pkce: true,
                ..ProviderConfig::default()
            })
            .collect();
    });
}

/// A request map shaped like the server's, query string and parameters both.
fn page_request(method: &str, path: &str, query: &str) -> Value {
    let query_params = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| {
            (
                key.to_string(),
                Value::String(urlencoding::decode(value).unwrap().into_owned()),
            )
        })
        .collect();
    Value::Map(HashMap::from([
        ("method".to_string(), Value::String(method.to_string())),
        ("path".to_string(), Value::String(path.to_string())),
        ("query".to_string(), Value::String(query.to_string())),
        ("query_params".to_string(), Value::Map(query_params)),
        (
            "headers".to_string(),
            Value::Map(HashMap::from([(
                "host".to_string(),
                Value::String("app.test".to_string()),
            )])),
        ),
    ]))
}

fn with_route_param(mut request: Value, name: &str, value: &str) -> Value {
    if let Value::Map(map) = &mut request {
        map.insert(
            "params".to_string(),
            Value::Map(HashMap::from([(
                name.to_string(),
                Value::String(value.to_string()),
            )])),
        );
    }
    request
}

fn location(response: &Value) -> String {
    header_string(&expect_map(response.clone()), "Location")
}

fn denial(request: &Value) -> Value {
    *enforce_auth_for_request(request, true).expect_err("a request without a session is denied")
}

/// Start an attempt and return the provider URL and the stored state.
fn start(provider: &str, query: &str) -> (Value, String, OAuthState) {
    let response = handle_auth_start(&[with_route_param(
        page_request("GET", "/auth/x", query),
        "provider",
        provider,
    )])
    .unwrap();
    let authorize = location(&response);
    let state = authorize
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("state="))
        .expect("authorize URL carries the state")
        .to_string();
    let stored = SESSION_STORE
        .lock()
        .unwrap()
        .oauth_states
        .get(&state)
        .cloned()
        .expect("the attempt's state is stored");
    (response, authorize, stored)
}

#[test]
fn option_defaults_off_and_requires_a_bool() {
    let parse = |options: Option<Value>| {
        let mut args = vec![Value::array(vec![])];
        args.extend(options);
        parse_enable_auth_args(&args)
    };
    assert!(!parse(None).unwrap().return_to_requested_url);
    let enabled = Value::Map(HashMap::from([(
        "return_to_requested_url".to_string(),
        Value::Bool(true),
    )]));
    assert!(parse(Some(enabled)).unwrap().return_to_requested_url);
    let wrong = Value::Map(HashMap::from([(
        "return_to_requested_url".to_string(),
        Value::String("yes".to_string()),
    )]));
    let error = parse(Some(wrong)).unwrap_err().to_string();
    assert!(
        error.contains("return_to_requested_url") && error.contains("bool"),
        "{error}"
    );
}

#[test]
fn guard_sends_only_page_navigations_with_their_destination() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_return_to_auth(true, &["github"]);
    let (path, query) = PAGE.split_once('?').unwrap();

    let get = denial(&page_request("GET", path, query));
    assert_eq!(location(&get), format!("/auth?return_to={ENCODED_PAGE}"));
    let head = denial(&page_request("HEAD", "/reports/42/", ""));
    assert_eq!(location(&head), "/auth?return_to=/reports/42/");
    // A path the router matched only after removing repeated slashes is
    // not rewritten into a destination.
    assert_eq!(
        location(&denial(&page_request("GET", "//reports/42", ""))),
        "/auth"
    );
    // A write is never repeated after sign-in: no destination at all.
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        assert_eq!(
            location(&denial(&page_request(method, path, query))),
            "/auth"
        );
    }
    // An unsafe target falls back the same way.
    assert_eq!(
        location(&denial(&page_request("GET", "/a/../b", ""))),
        "/auth"
    );
    // API callers still get the JSON 401.
    let mut api = page_request("GET", path, query);
    if let Value::Map(map) = &mut api {
        map.insert(
            "headers".to_string(),
            Value::Map(HashMap::from([(
                "accept".to_string(),
                Value::String("application/json".to_string()),
            )])),
        );
    }
    assert_eq!(map_int(&expect_map(denial(&api)), "status"), 401);

    reset_auth_test_state();
    init_return_to_auth(false, &["github"]);
    assert_eq!(
        location(&denial(&page_request("GET", path, query))),
        "/auth"
    );
    reset_auth_test_state();
}

#[test]
fn sign_in_page_forwards_only_a_safe_destination() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_return_to_auth(true, &["github"]);
    let index = |query: &str| handle_auth_index(&[page_request("GET", "/auth", query)]).unwrap();
    assert_eq!(
        location(&index(&format!("return_to={ENCODED_PAGE}"))),
        format!("/auth/github?return_to={ENCODED_PAGE}")
    );
    for unsafe_target in [
        "%2F%2Fevil.example",
        "https%3A%2F%2Fevil.example",
        "%2Fauth%2Fgithub",
    ] {
        assert_eq!(
            location(&index(&format!("return_to={unsafe_target}"))),
            "/auth/github",
            "{unsafe_target}"
        );
    }
    assert_eq!(location(&index("")), "/auth/github");

    reset_auth_test_state();
    init_return_to_auth(true, &["github", "google"]);
    let page = expect_map(index(&format!("return_to={ENCODED_PAGE}")));
    let body = map_string(&page, "body");
    for provider in ["github", "google"] {
        assert!(
            body.contains(&format!(
                "href=\"/auth/{provider}?return_to={ENCODED_PAGE}\""
            )),
            "{body}"
        );
    }
    assert_eq!(header_string(&page, "Referrer-Policy"), "same-origin");
    let plain = expect_map(index(""));
    assert!(map_string(&plain, "body").contains("href=\"/auth/github\""));
    assert_eq!(header_string(&plain, "Referrer-Policy"), "");

    reset_auth_test_state();
    init_return_to_auth(false, &["github"]);
    assert_eq!(
        location(&index(&format!("return_to={ENCODED_PAGE}"))),
        "/auth/github"
    );
    reset_auth_test_state();
}

#[test]
fn oauth_start_keeps_each_destination_with_its_own_state() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_return_to_auth(true, &["github"]);

    let (first, first_url, first_state) = start("github", &format!("return_to={ENCODED_PAGE}"));
    let (_, second_url, second_state) = start("github", "return_to=%2Freports%2F7");
    assert_eq!(first_state.return_to.as_deref(), Some(PAGE));
    assert_eq!(second_state.return_to.as_deref(), Some("/reports/7"));
    assert_ne!(first_state.state, second_state.state);
    // State and PKCE are untouched, and the provider never sees the page.
    for (url, state) in [(&first_url, &first_state), (&second_url, &second_state)] {
        assert!(url.starts_with("https://idp.example/authorize?"), "{url}");
        assert!(url.contains(&format!("state={}", state.state)), "{url}");
        assert!(url.contains("code_challenge="), "{url}");
        assert!(state.pkce_verifier.is_some());
        assert!(
            !url.contains("reports") && !url.contains("return_to"),
            "{url}"
        );
    }
    assert_eq!(
        header_string(&expect_map(first), "Referrer-Policy"),
        "no-referrer"
    );

    let (_, _, unsafe_state) = start("github", "return_to=%2F%2Fevil.example%2Freports");
    assert_eq!(unsafe_state.return_to, None);
    let (_, _, no_target) = start("github", "");
    assert_eq!(no_target.return_to, None);

    reset_auth_test_state();
    init_return_to_auth(false, &["github"]);
    let (response, _, disabled) = start("github", &format!("return_to={ENCODED_PAGE}"));
    assert_eq!(disabled.return_to, None);
    assert_eq!(header_string(&expect_map(response), "Referrer-Policy"), "");
    reset_auth_test_state();
}

/// A stored session and the exchange token that finishes signing it in.
fn exchange_for_new_session() -> String {
    let session = create_session(
        "github",
        HashMap::from([("id".to_string(), Value::String("1".to_string()))]),
        None,
        300,
    )
    .unwrap();
    store_session(session.clone());
    let token = generate_session_id();
    store_exchange_token(&token, &session.id);
    token
}

fn exchange(query: &str) -> Value {
    handle_auth_callback(&[page_request("GET", "/auth/github/callback", query)]).unwrap()
}

#[test]
fn exchange_step_redirects_only_to_the_destination_signed_for_it() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_return_to_auth(true, &["github"]);
    let secret = get_auth_config().unwrap().session_secret;
    let signed = |token: &str, destination: &str| {
        format!(
            "exchange={token}&return_to={}&return_sig={}",
            return_to::encode_return_to(destination),
            return_to::exchange_return_tag(&secret, token, destination)
        )
    };

    let token = exchange_for_new_session();
    let response = exchange(&signed(&token, PAGE));
    assert_eq!(location(&response), PAGE);
    assert!(header_string(&expect_map(response), "Set-Cookie").contains("ntnt_session="));
    // The exchange token is single use: a replay fails like any bad token.
    assert_eq!(location(&exchange(&signed(&token, PAGE))), AFTER_FAILURE);

    // Another token's signature, a changed page or no signature: the
    // sign-in still completes, on after_login.
    let other = exchange_for_new_session();
    let token = exchange_for_new_session();
    let foreign = format!(
        "exchange={token}&return_to={}&return_sig={}",
        return_to::encode_return_to(PAGE),
        return_to::exchange_return_tag(&secret, &other, PAGE)
    );
    let response = exchange(&foreign);
    assert_eq!(location(&response), AFTER_LOGIN);
    assert!(header_string(&expect_map(response), "Set-Cookie").contains("ntnt_session="));
    let token = exchange_for_new_session();
    let swapped = signed(&token, PAGE).replace("/reports/42", "/reports/43");
    assert!(swapped.contains("/reports/43"));
    assert_eq!(location(&exchange(&swapped)), AFTER_LOGIN);
    let token = exchange_for_new_session();
    assert_eq!(
        location(&exchange(&format!(
            "exchange={token}&return_to={ENCODED_PAGE}"
        ))),
        AFTER_LOGIN
    );
    // A signed page that is not a safe destination is still refused.
    let token = exchange_for_new_session();
    assert_eq!(
        location(&exchange(&signed(&token, "/auth/github"))),
        AFTER_LOGIN
    );

    reset_auth_test_state();
    init_return_to_auth(false, &["github"]);
    let secret = get_auth_config().unwrap().session_secret;
    let token = exchange_for_new_session();
    let disabled = format!(
        "exchange={token}&return_to={}&return_sig={}",
        return_to::encode_return_to(PAGE),
        return_to::exchange_return_tag(&secret, &token, PAGE)
    );
    assert_eq!(location(&exchange(&disabled)), AFTER_LOGIN);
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
    let text = |text: &str| Value::String(text.to_string());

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

    init_return_to_auth(true, &["github"]);
    let (path, query) = PAGE.split_once('?').unwrap();
    assert_eq!(
        url(&[page_request("GET", path, query)]),
        format!("/auth?return_to={ENCODED_PAGE}")
    );
    assert_eq!(
        url(&[page_request("POST", path, query), text("/login")]),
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
    init_return_to_auth(false, &["github"]);
    assert_eq!(url(&[page_request("GET", path, query)]), "/auth");
    assert_eq!(url(&[text(PAGE), text("/login")]), "/login");
    reset_auth_test_state();
}

fn magic_request(method: &str, path: &str, query: &str, body: &str) -> Value {
    let mut request = magic_flow_request(method, path, body);
    let Value::Map(page) = page_request(method, path, query) else {
        unreachable!()
    };
    if let Value::Map(map) = &mut request {
        map.insert("query".to_string(), page["query"].clone());
        map.insert("query_params".to_string(), page["query_params"].clone());
    }
    request
}

fn run_magic(request: Value) -> HashMap<String, Value> {
    let mut options = expect_map(magic_flow_options(test_flow_deliver, test_flow_authorize));
    // These tests request more links per address than the default allows.
    options.insert("identity_limit".to_string(), Value::Int(100));
    let mut invoke = invoke_test_flow;
    expect_map(run_magic_link_flow(&[request, Value::Map(options)], &mut invoke).unwrap())
}

fn delivered_url() -> String {
    magic_link_flow_test_events()
        .into_iter()
        .rev()
        .find_map(|event| event.strip_prefix("deliver:").map(str::to_string))
        .expect("a link was delivered")
}

/// Request a link for `email` from a request page that carried `query`.
fn request_link(email: &str, query: &str) -> String {
    clear_magic_link_flow_test_events();
    run_magic(magic_request(
        "POST",
        "/email-login",
        query,
        &format!("email={}", urlencoding::encode(email)),
    ));
    delivered_url()
}

/// Confirm an emailed link as its confirmation page does, posting the token
/// to the URL the link opened; return where the sign-in landed.
fn confirm_link(url: &str) -> String {
    let (link, token) = url.split_once("#token=").unwrap();
    let link_query = link.split_once('?').map_or("", |(_, query)| query);
    let landed = run_magic(magic_request(
        "POST",
        "/email-login/consume",
        link_query,
        &format!("token={token}"),
    ));
    assert!(header_string(&landed, "Set-Cookie").contains("ntnt_session="));
    header_string(&landed, "Location")
}

fn magic_sign_in(query: &str) -> (String, String) {
    let url = request_link("magic@example.com", query);
    let landed = confirm_link(&url);
    (url, landed)
}

#[test]
fn magic_link_flow_carries_the_destination_in_each_step_and_link() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_return_to_auth(true, &[]);
    store_magic_flow_active_user("magic@example.com");
    let query = format!("return_to={ENCODED_PAGE}");

    let page = run_magic(magic_request("GET", "/email-login", &query, ""));
    assert!(
        map_string(&page, "body")
            .contains(&format!("action=\"/email-login?return_to={ENCODED_PAGE}\"")),
        "{page:?}"
    );
    let confirmation = run_magic(magic_request("GET", "/email-login/consume", &query, ""));
    assert!(map_string(&confirmation, "body").contains(&format!(
        "action=\"/email-login/consume?return_to={ENCODED_PAGE}\""
    )));

    let (url, landed) = magic_sign_in(&query);
    assert!(
        url.starts_with(&format!(
            "https://auth.example.com/email-login/consume?return_to={ENCODED_PAGE}#token="
        )),
        "{url}"
    );
    assert_eq!(landed, PAGE);

    // Two links requested from two pages, confirmed in the other order, each
    // land on their own page. (A newer link for the same address replaces
    // the older one, so the two attempts belong to two addresses.)
    store_magic_flow_active_user("magic-second@example.com");
    let first = request_link("magic@example.com", "return_to=%2Freports%2F1");
    let second = request_link("magic-second@example.com", "return_to=%2Freports%2F2");
    assert_eq!(confirm_link(&second), "/reports/2");
    assert_eq!(confirm_link(&first), "/reports/1");

    for (unsafe_query, why) in [
        ("return_to=%2F%2Fevil.example", "off-site"),
        ("return_to=%2Femail-login", "the request page"),
        (
            "return_to=%2Femail-login%2Fconsume%3Fx%3D1",
            "the confirmation page",
        ),
        ("return_to=%2Fauth", "the auth prefix"),
        ("", "absent"),
    ] {
        let (url, landed) = magic_sign_in(unsafe_query);
        assert!(!url.contains("return_to"), "{why}: {url}");
        assert_eq!(landed, "/admin", "{why}");
    }
    reset_auth_test_state();
}

#[test]
fn magic_link_flow_ignores_destinations_when_disabled() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_return_to_auth(false, &[]);
    store_magic_flow_active_user("magic@example.com");
    let query = format!("return_to={ENCODED_PAGE}");

    let page = run_magic(magic_request("GET", "/email-login", &query, ""));
    assert!(map_string(&page, "body").contains("action=\"/email-login\""));
    let confirmation = run_magic(magic_request("GET", "/email-login/consume", &query, ""));
    assert!(map_string(&confirmation, "body").contains("action=\"/email-login/consume\""));
    let (url, landed) = magic_sign_in(&query);
    assert!(
        url.starts_with("https://auth.example.com/email-login/consume#token="),
        "{url}"
    );
    assert_eq!(landed, "/admin");
    reset_auth_test_state();
}
