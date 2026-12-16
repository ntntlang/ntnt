use crate::http_peer::{read_fixture_request, serve_connections};
use crate::interpreter::{SecretValue, Value};
use crate::stdlib::json::{intent_value_to_json, intent_value_to_json_reject};
use crate::stdlib::secrets;
use base64::Engine;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const SECRET_CANARY: &str = "s3cr3t-canary-value";

#[test]
fn secret_value_is_redacted_in_display_and_debug_output() {
    let secret = SecretValue::new("TEST_SECRET", SECRET_CANARY).expect("valid secret");
    let value = Value::Secret(secret);

    let display = value.to_string();
    let debug = format!("{value:?}");

    assert_eq!(display, "[REDACTED]");
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains(SECRET_CANARY));
}

#[test]
fn secret_value_has_distinct_runtime_type_and_is_truthy() {
    let value =
        Value::Secret(SecretValue::new("TEST_SECRET", SECRET_CANARY).expect("valid secret"));

    assert_eq!(value.type_name(), "Secret");
    assert!(value.is_truthy());
}

#[test]
fn contains_secret_finds_nested_secret_values() {
    let secret =
        Value::Secret(SecretValue::new("TEST_SECRET", SECRET_CANARY).expect("valid secret"));
    let mut nested = HashMap::new();
    nested.insert(
        "payload".to_string(),
        Value::array(vec![Value::some(secret)]),
    );

    assert!(Value::Map(nested).contains_secret());
    assert!(!Value::array(vec![Value::String("safe".to_string())]).contains_secret());
}

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .expect("environment test lock")
}

fn native_fn(module: &HashMap<String, Value>, name: &str) -> fn(&[Value]) -> crate::Result<Value> {
    match module.get(name) {
        Some(Value::NativeFunction { func, .. }) => *func,
        other => panic!("expected native function {name}, got {other:?}"),
    }
}

#[test]
fn secret_names_reject_unsafe_diagnostic_content() {
    for invalid in ["", "1STARTS_WITH_DIGIT", "HAS SPACE", "HAS\nNEWLINE"] {
        let err = SecretValue::new(invalid, SECRET_CANARY).expect_err("name must be rejected");
        assert!(!err.to_string().contains(SECRET_CANARY));
    }

    let too_long = "A".repeat(129);
    SecretValue::new(too_long, SECRET_CANARY).expect_err("overlong name must be rejected");
}

#[test]
fn std_secrets_gets_an_optional_redacted_secret_from_env() {
    let _guard = env_lock();
    let name = "NTNT_TEST_STD_SECRET_OPTIONAL";
    std::env::remove_var("NTNT_SECRETS_PROVIDER");
    std::env::set_var(name, SECRET_CANARY);

    let module = secrets::init();
    let value = native_fn(&module, "get_secret")(&[Value::String(name.to_string())])
        .expect("get_secret succeeds");

    assert!(value.contains_secret());
    assert!(!format!("{value:?}").contains(SECRET_CANARY));

    std::env::remove_var(name);
}

#[test]
fn std_secrets_distinguishes_missing_and_required_values() {
    let _guard = env_lock();
    let name = "NTNT_TEST_STD_SECRET_MISSING";
    std::env::remove_var("NTNT_SECRETS_PROVIDER");
    std::env::remove_var(name);

    let module = secrets::init();
    let optional = native_fn(&module, "get_secret")(&[Value::String(name.to_string())])
        .expect("optional lookup succeeds");
    assert!(matches!(
        optional,
        Value::EnumValue {
            ref enum_name,
            ref variant,
            ..
        } if enum_name == "Option" && variant == "None"
    ));

    let err = native_fn(&module, "require_secret")(&[Value::String(name.to_string())])
        .expect_err("required lookup must fail");
    assert!(err.to_string().contains(name));
    assert!(!err.to_string().contains(SECRET_CANARY));
}

#[test]
fn unsupported_provider_fails_without_falling_back_to_env() {
    let _guard = env_lock();
    let name = "NTNT_TEST_STD_SECRET_NO_FALLBACK";
    std::env::set_var(name, SECRET_CANARY);
    std::env::set_var("NTNT_SECRETS_PROVIDER", "unsupported");

    let module = secrets::init();
    let err = native_fn(&module, "get_secret")(&[Value::String(name.to_string())])
        .expect_err("unsupported provider must fail closed");
    let rendered = err.to_string();
    assert!(rendered.to_lowercase().contains("unsupported"));
    assert!(!rendered.contains(SECRET_CANARY));

    std::env::remove_var("NTNT_SECRETS_PROVIDER");
    std::env::remove_var(name);
}

#[test]
fn defensive_json_conversion_recursively_redacts_secrets() {
    let mut payload = HashMap::new();
    payload.insert(
        "token".to_string(),
        Value::some(Value::Secret(
            SecretValue::new("API_KEY", SECRET_CANARY).expect("valid secret"),
        )),
    );

    let json = intent_value_to_json(&Value::Map(payload));
    let rendered = json.to_string();
    assert!(rendered.contains("[REDACTED]"));
    assert!(!rendered.contains(SECRET_CANARY));
}

#[test]
fn public_json_conversion_rejects_nested_secrets() {
    let value = Value::array(vec![Value::Map(HashMap::from([(
        "token".to_string(),
        Value::Secret(SecretValue::new("API_KEY", SECRET_CANARY).expect("valid secret")),
    )]))]);

    let err = intent_value_to_json_reject(&value).expect_err("secret must not serialize");
    let rendered = err.to_string();
    assert!(rendered.contains("Secret"));
    assert!(!rendered.contains(SECRET_CANARY));
}

#[test]
fn stringify_and_server_json_reject_secret_values() {
    let secret = Value::Secret(SecretValue::new("API_KEY", SECRET_CANARY).expect("valid secret"));

    let json_module = crate::stdlib::json::init();
    let stringify_err = native_fn(&json_module, "stringify")(std::slice::from_ref(&secret))
        .expect_err("stringify must reject secrets");
    assert!(!stringify_err.to_string().contains(SECRET_CANARY));

    let server_module = crate::stdlib::http_server::init();
    let response_err = native_fn(&server_module, "json")(&[Value::Map(HashMap::from([(
        "token".to_string(),
        secret,
    )]))])
    .expect_err("server JSON must reject secrets");
    assert!(!response_err.to_string().contains(SECRET_CANARY));
}

fn configure_capture_stream(stream: &std::net::TcpStream) {
    // Windows may inherit the listener's nonblocking mode on accepted sockets.
    stream
        .set_nonblocking(false)
        .expect("blocking capture stream");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set timeout");
}

#[test]
fn secret_capture_accepts_delayed_bytes_on_nonblocking_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind capture listener");
    let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap())
        .expect("connect capture client");
    let (mut server, _) = listener.accept().expect("accept capture client");
    server.set_nonblocking(true).expect("force inherited mode");
    configure_capture_stream(&server);
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        client
            .write_all(SECRET_CANARY.as_bytes())
            .expect("send delayed bytes");
    });
    let mut bytes = vec![0; SECRET_CANARY.len()];
    let result = server.read_exact(&mut bytes);
    writer.join().expect("delayed writer");
    assert!(result.is_ok(), "delayed capture read failed: {result:?}");
    assert_eq!(bytes, SECRET_CANARY.as_bytes());
}

fn fetch_and_capture(mut options: HashMap<String, Value>) -> (Value, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
    let address = listener.local_addr().expect("listener address");
    options.insert(
        "url".to_string(),
        Value::String(format!("http://{address}/capture")),
    );

    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let capture = thread::spawn(move || {
        let started = Instant::now();
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < Duration::from_secs(5) =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept request: {error}"),
            }
        };
        configure_capture_stream(&stream);
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let mut expected_len = None;

        loop {
            let count = stream.read(&mut buffer).expect("read request");
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..count]);

            if expected_len.is_none() {
                if let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    expected_len = Some(header_end + 4 + content_len);
                }
            }

            if expected_len.is_some_and(|length| bytes.len() >= length) {
                break;
            }
        }

        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .expect("write response");
        String::from_utf8(bytes).expect("request is utf-8")
    });

    let result = crate::stdlib::http::http_fetch_with_app_env(&options, Some("development"))
        .expect("fetch executes");
    (result, capture.join().expect("capture thread"))
}

fn test_secret() -> Value {
    Value::Secret(SecretValue::new("API_KEY", SECRET_CANARY).expect("valid secret"))
}

#[test]
fn http_fetch_exposes_secrets_only_in_approved_header_auth_cookie_and_json_fields() {
    let mut options = HashMap::new();
    options.insert("method".to_string(), Value::String("POST".to_string()));
    options.insert(
        "headers".to_string(),
        Value::Map(HashMap::from([("x-api-key".to_string(), test_secret())])),
    );
    options.insert(
        "cookies".to_string(),
        Value::Map(HashMap::from([("session".to_string(), test_secret())])),
    );
    options.insert(
        "auth".to_string(),
        Value::Map(HashMap::from([
            ("user".to_string(), Value::String("client".to_string())),
            ("pass".to_string(), test_secret()),
        ])),
    );
    options.insert(
        "json".to_string(),
        Value::Map(HashMap::from([("token".to_string(), test_secret())])),
    );

    let (_result, request) = fetch_and_capture(options);
    let lower = request.to_lowercase();
    assert!(lower.contains(&format!("x-api-key: {}", SECRET_CANARY)));
    assert!(lower.contains(&format!("cookie: session={}", SECRET_CANARY)));
    let basic = base64::engine::general_purpose::STANDARD
        .encode(format!("client:{SECRET_CANARY}").as_bytes())
        .to_lowercase();
    assert!(lower.contains(&format!("authorization: basic {basic}")));
    assert!(request.contains(&format!(r#"{{"token":"{}"}}"#, SECRET_CANARY)));
    assert!(!request.contains("[REDACTED]"));
}

#[test]
fn http_fetch_exposes_secret_as_raw_body() {
    let options = HashMap::from([
        ("method".to_string(), Value::String("POST".to_string())),
        ("body".to_string(), test_secret()),
    ]);

    let (_result, request) = fetch_and_capture(options);
    assert!(request.ends_with(SECRET_CANARY));
    assert!(!request.contains("[REDACTED]"));
}

#[test]
fn http_fetch_exposes_secret_as_form_value() {
    let options = HashMap::from([
        ("method".to_string(), Value::String("POST".to_string())),
        (
            "form".to_string(),
            Value::Map(HashMap::from([("token".to_string(), test_secret())])),
        ),
    ]);

    let (_result, request) = fetch_and_capture(options);
    assert!(request.ends_with(&format!("token={SECRET_CANARY}")));
    assert!(!request.contains("[REDACTED]"));
}

/// Records every connection a loopback peer accepts, including one that sent
/// nothing, and answers each with `response`.
fn record_contacts(
    listener: TcpListener,
    done: tokio::sync::oneshot::Receiver<()>,
    response: Vec<u8>,
) -> thread::JoinHandle<Vec<String>> {
    thread::spawn(move || {
        let mut requests = Vec::new();
        serve_connections(listener, done, |mut stream| {
            requests.push(read_fixture_request(&mut stream));
            let _ = stream.write_all(&response);
        });
        requests
    })
}

struct ContactLog {
    address: SocketAddr,
    stop: tokio::sync::oneshot::Sender<()>,
    peer: thread::JoinHandle<Vec<String>>,
}

impl ContactLog {
    fn start(response: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind contact log");
        let address = listener.local_addr().expect("contact log address");
        let (stop, done) = tokio::sync::oneshot::channel();
        let peer = record_contacts(listener, done, response);
        Self {
            address,
            stop,
            peer,
        }
    }

    /// Call only after every client has finished. Connections still queued in
    /// the kernel are included.
    fn finish(self) -> Vec<String> {
        let _ = self.stop.send(());
        self.peer.join().expect("contact log")
    }
}

fn response_status(result: Value) -> i64 {
    let Value::EnumValue {
        enum_name,
        variant,
        values,
    } = result
    else {
        panic!("fetch returned a non-Result value");
    };
    assert_eq!(
        (enum_name.as_str(), variant.as_str()),
        ("Result", "Ok"),
        "fetch failed: {values:?}"
    );
    let Some(Value::Map(response)) = values.first() else {
        panic!("fetch returned a non-map response");
    };
    let Some(Value::Int(status)) = response.get("status") else {
        panic!("fetch response omitted its status");
    };
    *status
}

#[test]
fn contact_log_records_a_bare_connection_queued_before_stop() {
    // Stop before the peer first polls its listener: only the shutdown drain
    // can see this connection, and it never sends a byte.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind contact log");
    let client = TcpStream::connect(listener.local_addr().unwrap()).expect("queue contact");
    client.shutdown(Shutdown::Write).expect("end contact");
    let (stop, done) = tokio::sync::oneshot::channel();
    stop.send(()).expect("stop contact log");
    let contacts = record_contacts(listener, done, Vec::new())
        .join()
        .expect("contact log");
    assert_eq!(contacts, [String::new()]);
}

#[test]
fn http_fetch_manual_does_not_follow_redirects_when_request_contains_secrets() {
    let target = ContactLog::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
    );
    let redirect = ContactLog::start(
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            target.address
        )
        .into_bytes(),
    );

    let mut options = HashMap::from([("redirect".into(), Value::String("manual".into()))]);
    options.insert(
        "url".to_string(),
        Value::String(format!("http://{}/start", redirect.address)),
    );
    options.insert(
        "headers".to_string(),
        Value::Map(HashMap::from([("x-api-key".to_string(), test_secret())])),
    );
    let result = crate::stdlib::http::http_fetch_with_app_env(&options, Some("development"))
        .expect("fetch redirect response");

    // The fetch has returned, so it can no longer contact either peer.
    let forwarded = target.finish();
    let sent = redirect.finish();
    assert!(
        forwarded.is_empty(),
        "secret-bearing request followed redirect: {forwarded:?}"
    );
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .to_lowercase()
            .contains(&format!("x-api-key: {SECRET_CANARY}")),
        "{sent:?}"
    );
    assert_eq!(response_status(result), 307);
}

#[test]
fn generic_stringification_sinks_reject_secrets_without_leaking_them() {
    let cases = [
        (
            "csv.stringify",
            native_fn(&crate::stdlib::csv::init(), "stringify")(&[Value::array(vec![
                Value::array(vec![test_secret()]),
            ])]),
        ),
        (
            "url.build_query",
            native_fn(&crate::stdlib::url::init(), "build_query")(&[Value::Map(HashMap::from([
                ("token".to_string(), test_secret()),
            ]))]),
        ),
        (
            "string.join",
            native_fn(&crate::stdlib::string::init(), "join")(&[
                Value::array(vec![test_secret()]),
                Value::String(",".to_string()),
            ]),
        ),
        (
            "string.concat",
            native_fn(&crate::stdlib::string::init(), "concat")(&[
                Value::array(vec![test_secret()]),
                Value::String(String::new()),
            ]),
        ),
        (
            "collections.sort",
            native_fn(&crate::stdlib::collections::init(), "sort")(&[Value::array(vec![
                test_secret(),
            ])]),
        ),
    ];

    for (name, result) in cases {
        let error = result.expect_err(&format!("{name} must reject secrets"));
        let rendered = error.to_string();
        assert!(rendered.contains("Secret"), "{name}: {rendered}");
        assert!(!rendered.contains(SECRET_CANARY), "{name}: {rendered}");
    }
}
