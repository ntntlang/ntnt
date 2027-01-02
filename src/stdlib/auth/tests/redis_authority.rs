//! Redis/Valkey is the authority for transient records, including on failure.
use super::*;

fn field(k: &str, v: &str) -> Value {
    Value::Map(HashMap::from([(k.into(), Value::String(v.into()))]))
}

fn provider() -> ProviderConfig {
    ProviderConfig {
        name: "github".into(),
        authorize_url: "https://idp.invalid/authorize".into(),
        token_url: "https://idp.invalid/token".into(),
        ..ProviderConfig::default()
    }
}

fn unavailable() {
    reset_auth_test_state();
    // Select the backend without publishing a usable connection. Every
    // operation must surface storage failure without performing network I/O.
    init_auth(AuthConfig {
        session_store: SessionStore::Redis("valkey://store.invalid".into()),
        session_secret: uuid::Uuid::new_v4().to_string(),
        providers: vec![provider()],
        ..AuthConfig::default()
    });
}

#[test]
fn no_success_response_or_local_write_without_store_confirmation() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    unavailable();
    let module = init();
    let sign = module_fn(&module, "sign_in_session");
    let begin = module_fn(&module, "begin_auth_challenge");
    let oauth = module_fn(&module, "oauth_start");
    let create = module_fn(&module, "create_session_from_oauth");
    let response = redirect_response("/", None);
    let sign_result = sign(&[
        response.clone(),
        request_with_cookies(&[]),
        field("subject_id", "fixture"),
    ]);
    let spec = Value::Map(HashMap::from([
        ("subject_id".into(), Value::String("fixture".into())),
        ("kind".into(), Value::String("pending".into())),
    ]));
    let challenge = begin(&[response, spec]);
    let start = oauth(&[
        provider_to_value(&provider()),
        Value::String("https://app.invalid/callback".into()),
    ])
    .unwrap();
    let created = create(&[Value::String("github".into()), field("id", "fixture")]).unwrap();
    let route = handle_auth_start(&[Value::Map(HashMap::from([
        ("params".into(), field("provider", "github")),
        ("headers".into(), field("host", "app.invalid")),
    ]))]);
    let exchange = store_exchange_token("fixture", "fixture");
    let (state, cookie) = browser_binding::bind(
        "fixture",
        &request_with_cookies(&[]),
        &get_auth_config().unwrap(),
    )
    .unwrap();
    let callback = handle_auth_callback(&[Value::Map(HashMap::from([
        (
            "query_params".into(),
            Value::Map(HashMap::from([
                ("state".into(), Value::String(state)),
                ("code".into(), Value::String("fixture".into())),
            ])),
        ),
        (
            "headers".into(),
            field("cookie", cookie.split(';').next().unwrap()),
        ),
    ]))]);
    let local = {
        let s = SESSION_STORE.lock().unwrap();
        (
            s.sessions.len(),
            s.oauth_states.len(),
            s.exchange_tokens.len(),
            s.auth_challenges.len(),
        )
    };
    reset_auth_test_state();
    assert_eq!(local, (0, 0, 0, 0));
    assert!(exchange.is_err());
    for outcome in [sign_result, challenge] {
        assert!(outcome.is_err_and(|e| e.to_string().contains("auth store unavailable")));
    }
    for value in [start, created] {
        assert!(
            matches!(&value, Value::EnumValue { enum_name, variant, .. } if enum_name == "Result" && variant == "Err")
        );
        assert!(result_err_string(value).contains("retired"));
    }
    for response in [route, callback] {
        let Ok(Value::Map(r)) = response else {
            panic!("expected an HTTP storage error")
        };
        assert!(matches!(r.get("status"), Some(Value::Int(503))));
        let Some(Value::Map(headers)) = r.get("headers") else {
            panic!("missing headers")
        };
        assert!(!headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("set-cookie") || k.eq_ignore_ascii_case("location")));
    }
}

#[test]
fn redis_unavailability_does_not_consult_process_memory() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    unavailable();
    let spec = HashMap::from([
        ("subject_id".into(), Value::String("fixture".into())),
        ("kind".into(), Value::String("pending".into())),
    ]);
    let mut session = create_manual_session(&spec, 86400).unwrap();
    let mut challenge = create_auth_challenge(&spec).unwrap();
    session.expires_at = 4_102_444_800;
    challenge.expires_at = 4_102_444_800;
    let created_at = 4_102_444_800;
    {
        let mut s = SESSION_STORE.lock().unwrap();
        s.set_session(session.clone());
        s.set_auth_challenge(challenge.clone());
        s.set_oauth_state(OAuthState {
            state: "fixture".into(),
            nonce: None,
            pkce_verifier: None,
            provider: "github".into(),
            redirect_url: String::new(),
            remember_me: false,
            device_name: None,
            user_agent_hash: None,
            last_ip_hash: None,
            return_to: None,
            created_at,
        });
        s.exchange_tokens
            .insert("fixture".into(), ("fixture".into(), created_at));
    }
    let missing = get_session_by_id(&session.id).is_none();
    let oauth = consume_oauth_state("fixture").is_none();
    let exchange_failed = consume_exchange_token("fixture").is_err();
    let read = get_auth_challenge_by_id(&challenge.id).is_err();
    let consume = consume_auth_challenge(&challenge.id).is_err();
    // A definitive miss is not a reason to look for a second copy either.
    let id = session.id.clone();
    let (none, get) = exchange(b"$-1\r\n", move || {
        matches!(storage::lookup_session(&id), Ok(None))
    });
    assert!(none && get == ["GET"]);
    let (none, take) = exchange(b"$-1\r\n", || {
        matches!(consume_exchange_token("fixture"), Ok(None))
    });
    assert!(none && take == ["GETDEL"]);
    let (none, take) = exchange(b"$-1\r\n", || {
        matches!(storage::try_consume_oauth_state("fixture"), Ok(None))
    });
    assert!(none && take == ["GETDEL"]);
    let id = challenge.id.clone();
    let (none, get) = exchange(b"$-1\r\n", move || {
        matches!(get_auth_challenge_by_id(&id), Ok(None))
    });
    assert!(none && get == ["GET"]);
    let intact = {
        let s = SESSION_STORE.lock().unwrap();
        s.oauth_states.contains_key("fixture")
            && s.exchange_tokens.contains_key("fixture")
            && s.auth_challenges.contains_key(&challenge.id)
    };
    reset_auth_test_state();
    assert_eq!(
        [missing, oauth, exchange_failed, read, consume, intact],
        [true; 6]
    );
}

// Exercise synchronous storage calls while the loopback peer controls time.
// No real socket deadline competes with the clock at the reply boundary.
fn live_reply(command: &str, reply: &[u8], operation: fn() -> std::result::Result<(), String>) {
    use crate::stdlib::redis_setup::TEST_RUNTIME;
    use crate::stdlib::redis_test_server::{closed, commands, controlled};
    use crate::stdlib::redis_tls::CONNECT_TIMEOUT;
    use tokio::io::AsyncWriteExt;
    use tokio::time::advance;

    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    unavailable();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(controlled(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        *REDIS_URL.lock().unwrap() = Some(format!("valkey://{}/0", listener.local_addr().unwrap()));
        for late in [true, false] {
            let client = tokio::task::spawn_blocking(move || {
                TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
                let result = operation();
                TEST_RUNTIME.take();
                result
            });
            let (mut peer, _) = listener.accept().await.unwrap();
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            advance(CONNECT_TIMEOUT / 2).await;
            peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
            commands(&mut peer, &[command]).await;
            if command == "EVALSHA" {
                // A definite cache miss permits loading the script. Only the
                // final command can have applied the increment.
                peer.write_all(b"-NOSCRIPT Not loaded\r\n").await.unwrap();
                commands(&mut peer, &["SCRIPT"]).await;
                peer.write_all(b"+OK\r\n").await.unwrap();
                commands(&mut peer, &["EVALSHA"]).await;
            }
            peer.write_all(reply).await.unwrap();
            // The command gets a fresh budget, but its final byte must be on time.
            advance(CONNECT_TIMEOUT - std::time::Duration::from_secs(1)).await;
            if late {
                advance(std::time::Duration::from_secs(1)).await;
                // A held GETDEL must time out without another byte. For the
                // other cases, also reject a final byte queued at expiry.
                if command != "GETDEL" {
                    let _ = peer.write_all(b"\n").await;
                }
            } else {
                peer.write_all(b"\n").await.unwrap();
            }
            let result = client.await.unwrap();
            closed(&mut peer).await;
            if late {
                let error = result.unwrap_err();
                if command == "EVALSHA" {
                    assert!(error.contains("timed out"), "{error}");
                } else {
                    assert_eq!(error, storage::UNAVAILABLE);
                }
            } else {
                result.unwrap();
            }
        }
    }));
    reset_auth_test_state();
}

#[test]
fn live_exchange_discards_a_late_reply_and_a_fresh_lookup_can_succeed() {
    live_reply("GETDEL", b"$2\r\nok\r", || {
        let result = storage::consume_exchange_token("fixture")?;
        assert_eq!(result.as_deref(), Some("ok"));
        Ok(())
    });
}

#[test]
fn live_session_read_distinguishes_a_late_miss_from_a_confirmed_miss() {
    live_reply("GET", b"$-1\r", || {
        assert!(storage::lookup_session("fixture")?.is_none());
        Ok(())
    });
}

#[test]
fn live_sign_in_requires_a_timely_store_reply() {
    live_reply("SETEX", b"+OK\r", || {
        let spec = HashMap::from([("subject_id".into(), Value::String("fixture".into()))]);
        let mut session = create_manual_session(&spec, 86400).unwrap();
        session.expires_at = 4_102_444_800;
        sessions::try_store_session(&session)
    });
}

#[test]
fn live_rate_limit_does_not_reissue_an_unconfirmed_increment() {
    live_reply("EVALSHA", b"*2\r\n:1\r\n:120\r", || {
        let bucket = increment_auth_rate_limit_record("client", &"a".repeat(64), 60, 60)?;
        assert_eq!((bucket.count, bucket.expires_at), (1, 120));
        Ok(())
    });
}

// The stand-in records only command names. Drive the real Redis client through
// setup, then provide the result for a single storage operation.
fn exchange<T>(reply: &[u8], operation: impl FnOnce() -> T + Send + 'static) -> (T, Vec<String>)
where
    T: Send + 'static,
{
    use crate::stdlib::redis_test_server::{read_command, HANG_GUARD};
    use std::io::{BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    *REDIS_URL.lock().unwrap() = Some(format!("redis://{}/0", listener.local_addr().unwrap()));
    let accept = in_background(move || listener.accept().unwrap().0);
    // The protocol tests control the reply, not the deadline. Keep both setup
    // and command timeouts outside their watchdog even on a paused runner.
    let result = in_background(move || {
        crate::stdlib::redis_tls::with_default_connect_timeout(10 * HANG_GUARD, operation)
    });
    let mut peer = BufReader::new(accept.recv_timeout(HANG_GUARD).unwrap());
    peer.get_ref().set_nonblocking(false).unwrap();
    peer.get_ref().set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut seen = Vec::new();
    while let Some(cmd) = read_command(&mut peer) {
        if cmd == "CLIENT" {
            peer.get_mut().write_all(b"+OK\r\n").unwrap();
            continue;
        }
        seen.push(cmd);
        if reply.is_empty() {
            // Give the caller EOF but keep observing its write side until close.
            if seen.len() == 1 {
                peer.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
            }
            continue;
        }
        let response = if seen.len() == 1 { reply } else { b"$-1\r\n" };
        peer.get_mut().write_all(response).unwrap();
    }
    drop(peer);
    let outcome = result.recv_timeout(HANG_GUARD).unwrap();
    *REDIS_URL.lock().unwrap() = None;
    (outcome, seen)
}

#[test]
fn rotation_distinguishes_an_absent_session_from_an_unavailable_store() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    unavailable();
    let attempt = || {
        let spec = HashMap::from([("subject_id".into(), Value::String("fixture".into()))]);
        let mut session = create_manual_session(&spec, 86400).unwrap();
        session.expires_at = 4_102_444_800;
        migrate_session("old", &session).map_err(String::from)
    };
    let (absent, commands) = exchange(b":0\r\n", attempt);
    assert_eq!(commands, ["EVALSHA"]);
    assert_eq!(absent.unwrap_err(), "Session not found");
    let (lost, commands) = exchange(b"", attempt);
    assert_eq!(commands, ["EVALSHA"]);
    assert_eq!(lost.unwrap_err(), "auth store unavailable");
    for backend in [
        SessionStore::Memory,
        SessionStore::Sqlite(":memory:".into()),
    ] {
        reset_auth_test_state();
        init_test_auth(backend);
        assert_eq!(attempt().unwrap_err(), "Session not found");
    }
    reset_auth_test_state();
}

#[test]
fn a_lost_reply_does_not_attempt_another_command_on_a_closed_connection() {
    // redis-rs closes its socket on EOF. Count attempts above the driver as
    // well as observing the wire, where a rejected second send may be invisible.
    for kind in [
        std::io::ErrorKind::UnexpectedEof,
        std::io::ErrorKind::TimedOut,
    ] {
        let mut attempts = 0;
        let outcome = storage::redis_take_with("fixture", |_| {
            attempts += 1;
            Err(std::io::Error::from(kind).into())
        });
        assert_eq!(attempts, 1);
        assert_eq!(outcome.unwrap_err(), storage::UNAVAILABLE);
    }
}

#[test]
fn both_consumers_use_lua_only_for_an_unsupported_getdel() {
    let _guard = AUTH_TEST_MUTEX.lock().unwrap();
    unavailable();
    for oauth in [true, false] {
        for (reply, compatibility, success) in [
            (
                b"-ERR unknown command 'GETDEL', with args beginning with: 'fixture'\r\n"
                    .as_slice(),
                true,
                true,
            ),
            (
                b"-ERR unknown command `GETDEL`, with args beginning with:\r\n",
                true,
                true,
            ),
            (b"$-1\r\n", false, true),
            (b"-NOPERM command not allowed\r\n", false, false),
            (b"-ERR unknown command 'OTHER'\r\n", false, false),
            (b"-ERR unexpected reply\r\n", false, false),
            (b"", false, false),
        ] {
            let (outcome, commands) = exchange(reply, move || {
                if oauth {
                    storage::try_consume_oauth_state("fixture").map(|state| state.is_none())
                } else {
                    consume_exchange_token("fixture").map(|id| id.is_none())
                }
            });
            if compatibility {
                assert_eq!(commands, ["GETDEL", "EVAL"]);
            } else {
                assert_eq!(commands, ["GETDEL"]);
            }
            if success {
                assert_eq!(outcome, Ok(true));
            } else {
                assert_eq!(outcome.err().as_deref(), Some("auth store unavailable"));
            }
        }
    }
    reset_auth_test_state();
}
