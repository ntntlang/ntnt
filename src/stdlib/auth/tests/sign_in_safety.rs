//! Who a sign-in is for, and which sessions and codes stop working.
use super::*;

const EMAIL: &str = "ada@example.com";

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn map(entries: &[(&str, Value)]) -> HashMap<String, Value> {
    entries
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

fn request(cookie: &str, query: &[(&str, &str)]) -> Value {
    let raw: Vec<_> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let query: Vec<_> = query.iter().map(|(k, v)| (*k, text(v))).collect();
    Value::Map(map(&[
        ("method", text("GET")),
        ("path", text("/")),
        ("params", Value::Map(map(&[("provider", text("github"))]))),
        ("query_params", Value::Map(map(&query))),
        ("query", text(&raw.join("&"))),
        (
            "headers",
            Value::Map(map(&[("host", text("app.test")), ("cookie", text(cookie))])),
        ),
    ]))
}

fn query_value(url: &str, name: &str) -> String {
    let (_, query) = url.split_once('?').unwrap();
    let value = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name);
    urlencoding::decode(value.unwrap().1).unwrap().into_owned()
}

/// `name=value` of a Set-Cookie header.
fn cookie_pair(response: &HashMap<String, Value>) -> String {
    let cookie = header_string(response, "Set-Cookie");
    cookie.split(';').next().unwrap().to_string()
}

fn github(config: &mut AuthConfig) {
    config.providers = vec![ProviderConfig {
        name: "github".into(),
        authorize_url: "https://idp.invalid/authorize".into(),
        token_url: "https://idp.invalid/token".into(),
        ..ProviderConfig::default()
    }];
    config.success_url = "/in".into();
    config.failure_url = "/failed".into();
}

/// Every store there is: memory and SQLite always, PostgreSQL and Redis where a
/// server is given. CI gives both. A server keeps its data between tests, so use
/// new names.
fn stores() -> (tempfile::TempDir, Vec<SessionStore>) {
    let dir = tempfile::tempdir().unwrap();
    let sqlite = dir.path().join("auth.db").to_str().unwrap().to_string();
    let mut stores = vec![SessionStore::Memory, SessionStore::Sqlite(sqlite)];
    for (server, name) in [
        (auth_test_postgres_store(), "PostgreSQL"),
        (auth_test_redis_store(), "Redis"),
    ] {
        match server {
            Some(store) => stores.push(store),
            None => eprintln!("[auth-test] skipping {name}: no server given"),
        }
    }
    (dir, stores)
}

fn sign_in(cookie: &str, spec: &[(&str, Value)]) -> String {
    let module = init();
    let mut spec = map(spec);
    spec.entry("subject_id".into())
        .or_insert_with(|| text("user"));
    let response = module_fn(&module, "sign_in_session")(&[
        redirect_response("/", None),
        request(cookie, &[]),
        Value::Map(spec),
    ])
    .unwrap();
    cookie_pair(&expect_map(response))
}

fn session(cookie: &str) -> Option<Session> {
    get_session_by_id(&get_session_id_from_request(&request(cookie, &[]))?)
}

#[test]
fn a_sign_in_finishes_only_in_the_browser_that_started_it() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let (_dir, stores) = stores();
    for store in stores {
        reset_auth_test_state();
        init_test_auth_with(store, |config| {
            github(config);
            // Coming back from the provider, a Strict cookie would be missing.
            config.cookie_same_site = "Strict".into();
        });
        let start = expect_map(handle_auth_start(&[request("", &[])]).unwrap());
        let state = query_value(&header_string(&start, "Location"), "state");
        let set_cookie = header_string(&start, "Set-Cookie");
        for part in ["; HttpOnly", "; SameSite=Lax", "; Max-Age=600"] {
            assert!(set_cookie.contains(part), "{set_cookie}");
        }
        let browser = cookie_pair(&start);

        // A second tab keeps the value, so the first can still finish.
        let again = expect_map(handle_auth_start(&[request(&browser, &[])]).unwrap());
        assert_eq!(cookie_pair(&again), browser);

        // Two tabs can also start before either has an answer.
        let tab = expect_map(handle_auth_start(&[request("", &[])]).unwrap());
        let both = format!("{browser}; {}", cookie_pair(&tab));
        let config = get_auth_config().unwrap();
        let tab_state = query_value(&header_string(&tab, "Location"), "state");
        for state in [&state, &tab_state] {
            assert!(browser_binding::is_bound(
                state,
                &request(&both, &[]),
                &config
            ));
        }
        assert!(!browser_binding::is_bound(
            &tab_state,
            &request(&browser, &[]),
            &config
        ));

        let other = cookie_pair(&tab);
        let callback = |cookie: &str| {
            let request = request(cookie, &[("code", "x"), ("state", &state)]);
            expect_map(handle_auth_callback(&[request]).unwrap())
        };
        for cookie in ["", other.as_str()] {
            assert_eq!(header_string(&callback(cookie), "Location"), "/failed");
        }
        // Those attempts did not use up the state.
        assert!(consume_oauth_state(&state).is_some());
    }
    reset_auth_test_state();
}

#[test]
fn an_unbound_attempt_is_not_a_browser_proof() {
    assert!(!browser_binding::is_bound(
        "unbound",
        &request("", &[]),
        &AuthConfig::default()
    ));
}

#[test]
fn old_exchange_links_cannot_issue_a_cookie_even_in_the_original_browser() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let (_dir, stores) = stores();
    for store in stores {
        reset_auth_test_state();
        init_test_auth_with(store, github);
        let signed_in = sign_in("", &[]);
        let id = session(&signed_in).unwrap().id;
        let config = get_auth_config().unwrap();
        let (token, cookie) = browser_binding::bind("token", &request("", &[]), &config).unwrap();
        let browser = cookie.split(';').next().unwrap();
        store_exchange_token(&token, &id).unwrap();
        let legacy = uuid::Uuid::new_v4().to_string();
        store_exchange_token(&legacy, &id).unwrap();
        for (cookie, ticket) in [("", &token), (browser, &token), ("", &legacy)] {
            let req = request(cookie, &[("exchange", ticket)]);
            let reply = expect_map(handle_auth_callback(&[req]).unwrap());
            assert_eq!(header_string(&reply, "Location"), "/failed");
            let Some(Value::Map(headers)) = reply.get("headers") else {
                panic!("missing response headers");
            };
            assert!(!headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("set-cookie")));
        }
        assert_eq!(session(&signed_in).unwrap().id, id);
    }
    reset_auth_test_state();
}

#[test]
fn a_sign_in_on_another_address_moves_to_the_site_first() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let _env = TestEnvVarGuard::set("SITE_URL", "https://site.test");
    reset_auth_test_state();
    init_test_auth_with(SessionStore::Memory, github);
    let start = |query: &[(&str, &str)]| {
        let response = expect_map(handle_auth_start(&[request("", query)]).unwrap());
        header_string(&response, "Location")
    };
    // The request came to app.test.
    let moved = start(&[("return_to", "/x")]);
    assert_eq!(
        moved,
        "https://site.test/auth/github?return_to=/x&on_site=1"
    );
    // A proxy that rewrites Host would look the same again. Go on.
    let provider = start(&[("on_site", "1")]);
    assert!(provider.starts_with("https://idp.invalid/"), "{provider}");
    reset_auth_test_state();
}

#[test]
fn another_site_cannot_confirm_a_magic_link() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    clear_magic_link_flow_test_events();
    init_test_auth_with(SessionStore::Memory, |_| {});
    store_magic_flow_active_user(EMAIL);
    let issued = issue_magic_link_record("email", EMAIL, None).unwrap();
    let Some(Value::String(token)) = issued.get("token") else {
        panic!("{issued:?}")
    };
    let confirm = |site: &str| {
        let body = format!("token={token}");
        let mut request = expect_map(magic_flow_request("POST", "/email-login/consume", &body));
        if let Some(Value::Map(headers)) = request.get_mut("headers") {
            headers.insert("sec-fetch-site".into(), text(site));
        }
        let options = magic_flow_options(test_flow_deliver, test_flow_authorize);
        let args = [Value::Map(request), options];
        expect_map(run_magic_link_flow(&args, &mut invoke_test_flow).unwrap())
    };
    let signed_in = |response: &HashMap<String, Value>| matches!(response.get("headers"), Some(Value::Map(h)) if h.contains_key("Set-Cookie"));
    assert!(!signed_in(&confirm("cross-site")));
    // The link itself still works from its own page.
    assert!(signed_in(&confirm("same-origin")));
    reset_auth_test_state();
}

#[test]
fn ending_all_sessions_reaches_those_made_with_another_provider_name() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let (_dir, stores) = stores();
    for store in stores {
        reset_auth_test_state();
        init_test_auth_with(store, |_| {});
        let id = format!("local:{}", uuid::Uuid::new_v4());
        let ada = ("subject_id", text(&id));
        let email = ("provider", text("email"));
        let sessions = || {
            [
                sign_in("", std::slice::from_ref(&ada)),
                sign_in("", &[ada.clone(), email.clone()]),
                sign_in("", &[("subject_id", text("local:not-ada")), email.clone()]),
                sign_in(
                    "",
                    &[("subject_id", text("ada")), ("provider", text("github"))],
                ),
            ]
        };
        let alive = |cookies: &[String]| -> Vec<bool> {
            cookies.iter().map(|c| session(c).is_some()).collect()
        };
        // An ID that starts with `local:` is whole, whatever it contains.
        let tenant = sign_in("", &[("subject_id", text(&format!("local:tenant:{id}")))]);
        let made = sessions();
        let now = chrono::Utc::now().timestamp();
        for id in [id.clone(), format!("email:{id}")] {
            assert_eq!(
                list_session_records_for_user(&id, None, now).unwrap().len(),
                2
            );
        }
        assert_eq!(delete_all_sessions_for_user(&id, None).unwrap(), 2);
        assert!(session(&tenant).is_some());
        assert_eq!(alive(&made), [false, false, true, true]);
        // `logout_all` starts from whichever session the visitor has.
        let made = sessions();
        let own = session(&made[1]).unwrap();
        delete_all_sessions_for_user(&own.user_id, Some(&own.id)).unwrap();
        assert_eq!(alive(&made), [false, true, true, true]);
    }
    reset_auth_test_state();
}

#[test]
fn signing_in_with_no_groups_removes_the_old_ones() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_test_auth_with(SessionStore::Memory, |_| {});
    let admins = Value::Map(map(&[("group_ids", Value::array(vec![text("admins")]))]));
    for (again, kept) in [
        (vec![("claims", Value::Map(HashMap::new()))], false),
        (vec![("data", Value::Map(HashMap::new()))], false),
        // Without either, the app says nothing about them.
        (vec![], true),
    ] {
        let first = sign_in("", &[("data", admins.clone())]);
        let second = sign_in(&first, &again);
        let data = session(&second).unwrap().data_json;
        assert_eq!(data.contains("admins"), kept, "{again:?}");
    }
    reset_auth_test_state();
}

#[test]
fn a_totp_code_works_once() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let (_dir, stores) = stores();
    for store in stores {
        reset_auth_test_state();
        init_test_auth_with(store, |_| {});
        let email = &format!("{}@example.com", uuid::Uuid::new_v4());
        store_magic_flow_active_user(email);
        let setup = begin_totp_enrollment_record("email", email, None, None).unwrap();
        let Some(Value::String(uri)) = setup.get("uri") else {
            panic!("{setup:?}")
        };
        let secret = query_value(uri, "secret");
        let codes = |now: i64| -> Vec<String> {
            let totp = |step| primitives::totp_code_at(&secret, step * 30);
            (now / 30 - 1..=now / 30 + 1).map(totp).collect()
        };
        let now = chrono::Utc::now().timestamp();
        let current = codes(now)[1].clone();
        confirm_totp_enrollment_record("email", email, &current).unwrap();
        // The enrollment code can still finish the sign-in that follows it.
        let status = verify_local_totp_record("email", email, &current).unwrap();
        assert!(
            !format!("{status:?}").contains("last_used"),
            "internal: {status:?}"
        );
        assert!(verify_local_totp_record("email", email, &current).is_err());
        // An older code that is still in its window is refused too.
        assert!(verify_local_totp_record("email", email, &codes(now)[0]).is_err());
        assert!(verify_local_totp_record("email", email, &codes(now)[2]).is_ok());
    }
    reset_auth_test_state();
}

fn enrolled(email: &str) -> String {
    store_magic_flow_active_user(email);
    let setup = begin_totp_enrollment_record("email", email, None, None).unwrap();
    let Some(Value::String(uri)) = setup.get("uri") else {
        panic!("{setup:?}")
    };
    let secret = query_value(uri, "secret");
    confirm_totp_enrollment_record("email", email, &code_now(&secret)).unwrap();
    secret
}

fn code_now(secret: &str) -> String {
    primitives::totp_code_at(secret, chrono::Utc::now().timestamp() / 30 * 30)
}

#[test]
fn a_change_made_during_an_update_is_not_lost() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let Some(store) = auth_test_redis_store() else {
        return;
    };
    reset_auth_test_state();
    init_test_auth_with(store, |_| {});
    let email = format!("{}@example.com", uuid::Uuid::new_v4());
    let secret = enrolled(&email);
    let code = code_now(&secret);
    // The first attempt read the record before this code was used.
    let mut attempts = 0;
    let used = storage::update_local_identity_by_identifier_record("email", &email, |identity| {
        attempts += 1;
        if attempts == 1 {
            verify_local_totp_record("email", &email, &code).unwrap();
        }
        identity.updated_at += 1;
        Ok(())
    });
    assert!(used
        .unwrap()
        .unwrap()
        .metadata_json
        .contains("last_used_step"));
    assert_eq!(attempts, 2);
    assert!(verify_local_totp_record("email", &email, &code).is_err());
    reset_auth_test_state();
}

#[test]
fn a_new_password_keeps_what_changed_meanwhile() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let (_dir, stores) = stores();
    for store in stores {
        reset_auth_test_state();
        init_test_auth_with(store, |_| {});
        let email = format!("{}@example.com", uuid::Uuid::new_v4());
        enrolled(&email);
        let get = || {
            storage::get_local_identity_by_identifier_record("email", &email)
                .unwrap()
                .unwrap()
        };
        let update = |change: &dyn Fn(&mut storage::LocalIdentity)| {
            storage::update_local_identity_by_identifier_record("email", &email, |identity| {
                change(identity);
                Ok(())
            })
            .unwrap();
        };
        let before = get();
        let credential = storage::LocalCredentialSecret {
            local_user_id: before.id.clone(),
            password_hash: "new".into(),
            password_hash_algorithm: "bcrypt".into(),
            password_hash_params_json: "{}".into(),
            password_changed_at: 1,
            must_change_password: false,
        };
        // Both land while the new password is being hashed.
        update(&|identity| {
            identity.metadata_json = identity.metadata_json.replace("NTNT", "Changed");
        });
        storage::change_local_password_record(&before, &credential).unwrap();
        assert!(get().metadata_json.contains("Changed"), "{:?}", get());
        assert_eq!(get().state, storage::LocalAccountState::Active);
        update(&|identity| identity.state = storage::LocalAccountState::Locked);
        storage::change_local_password_record(&before, &credential).unwrap();
        assert_eq!(get().state, storage::LocalAccountState::Locked);
        assert_eq!((get().id, get().created_at), (before.id, before.created_at));
    }
    reset_auth_test_state();
}

#[test]
fn plain_http_goes_to_the_site_before_a_sign_in_starts() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_test_auth_with(SessionStore::Memory, github);
    let config = get_auth_config().unwrap();
    std::env::set_var("SITE_URL", "https://app.test");
    let go = |proto: Option<&str>, query: &[(&str, &str)]| {
        let mut req = expect_map(request("", query));
        if let (Some(proto), Some(Value::Map(headers))) = (proto, req.get_mut("headers")) {
            headers.insert("x-forwarded-proto".into(), text(proto));
        }
        browser_binding::go_to_site(&Value::Map(req), &config, "github")
            .map(|response| header_string(&expect_map(response), "Location"))
    };
    let on_http = go(Some("http"), &[("return_to", "/x")]);
    let others = [
        go(Some("https"), &[]),
        go(None, &[]),
        // A proxy that always says http must not send them round for ever.
        go(Some("http"), &[("on_site", "1")]),
    ];
    std::env::remove_var("SITE_URL");
    reset_auth_test_state();
    assert_eq!(
        on_http.as_deref(),
        Some("https://app.test/auth/github?return_to=/x&on_site=1")
    );
    assert_eq!(others, [None, None, None]);
}

#[test]
fn a_password_longer_than_bcrypt_reads_is_refused() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    reset_auth_test_state();
    init_test_auth_with(SessionStore::Memory, |_| {});
    let long = "p".repeat(73);
    let error = bootstrap_local_user_record("email", EMAIL, &long)
        .err()
        .unwrap();
    assert!(error.contains("at most 72 bytes"), "{error}");
    bootstrap_local_user_record("email", EMAIL, &long[..72]).unwrap();
    // The reset page can say what is wrong.
    let shown = password_reset_error_response(error).to_string();
    assert!(shown.contains("at most 72 bytes"), "{shown}");
    let error = set_local_password_record("email", EMAIL, &long[..72], &long)
        .err()
        .unwrap();
    assert!(error.contains("at most 72 bytes"), "{error}");
    reset_auth_test_state();
}

#[test]
fn starting_a_sign_in_clears_old_attempts() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    let (_dir, stores) = stores();
    let state = |name: &str, created_at| OAuthState {
        state: name.into(),
        nonce: None,
        pkce_verifier: None,
        provider: "github".into(),
        redirect_url: "https://app.test/callback".into(),
        remember_me: false,
        device_name: None,
        user_agent_hash: None,
        last_ip_hash: None,
        return_to: None,
        created_at,
    };
    let now = chrono::Utc::now().timestamp();
    for store in stores {
        let backend = match &store {
            SessionStore::Sqlite(_) => storage::AuthStorageBackend::Sqlite,
            SessionStore::Postgres(_) => storage::AuthStorageBackend::Postgres,
            // Memory is cleaned on every read, and Redis expires them itself.
            _ => continue,
        };
        reset_auth_test_state();
        init_test_auth_with(store, github);
        for _ in 0..2 {
            let name = uuid::Uuid::new_v4().to_string();
            let old = state(&name, now - OAUTH_STATE_TTL - 100);
            storage::store_oauth_state_record(backend, &old).unwrap();
        }
        storage::reset_old_attempt_cleanup();
        let new = uuid::Uuid::new_v4().to_string();
        storage::persist_oauth_state(state(&new, now)).unwrap();
        assert_eq!(
            storage::cleanup_expired_oauth_states().unwrap(),
            0,
            "already gone"
        );
        assert!(consume_oauth_state(&new).is_some());
    }
    reset_auth_test_state();
}
