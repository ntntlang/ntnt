//! Follow one browser through the guard, a loopback OAuth provider and the
//! one-use exchange. Share the guard suite's raw client: do not normalize URLs.
use super::fixture::Fixture;
use super::http_peer::{read_fixture_request, serve_connections};
use super::{send, send_with_body, Reply};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

const PAGE: &str = "/reports/42?view=history&tag=a&tag=b&q=a%20b";
const ENCODED_PAGE: &str = "/reports/42%3Fview%3Dhistory%26tag%3Da%26tag%3Db%26q%3Da%2520b";

/// A provider's discovery, token and userinfo endpoints on loopback. The code names the
/// user, so a test chooses who signs in. Every request is kept.
struct Provider {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    done: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Provider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (done, stop) = tokio::sync::oneshot::channel();
        let recorded = requests.clone();
        let thread = std::thread::spawn(move || {
            serve_connections(listener, stop, |mut stream| {
                let request = read_fixture_request(&mut stream);
                let (status, body) = if request.starts_with("POST /redirect ") {
                    ("307 Temporary Redirect\r\nLocation: /token", String::new())
                } else if request.starts_with("POST /status ") {
                    (
                        "503 Unavailable",
                        r#"{"access_token":"not-success","active":true}"#.into(),
                    )
                } else if request.starts_with("POST /denied ") {
                    (
                        "200 OK",
                        r#"{"error":"invalid_client","error_description":"private-reply"}"#.into(),
                    )
                } else if request.starts_with("POST /large ") {
                    (
                        "200 OK",
                        format!(r#"{{"active":true,"extra":"{}"}}"#, "x".repeat(1024 * 1024)),
                    )
                } else {
                    ("200 OK", provider_reply(&request, port))
                };
                recorded.lock().unwrap().push(request);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            })
        });
        Self {
            port,
            requests,
            done: Some(done),
            thread: Some(thread),
        }
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            let _ = done.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn form_value<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    body.split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
}

fn provider_reply(request: &str, port: u16) -> String {
    if request.starts_with("GET /.well-known/openid-configuration ") {
        let issuer = format!("http://127.0.0.1:{port}");
        return serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "userinfo_endpoint": format!("{issuer}/userinfo"),
            "jwks_uri": format!("{issuer}/keys"),
        })
        .to_string();
    }
    let (head, body) = request.split_once("\r\n\r\n").unwrap_or((request, ""));
    if head.starts_with("POST /token ") {
        let code = form_value(body, "code").unwrap_or("missing");
        if code == "null-grant" {
            return r#"{"access_token":"token-reader","error":null}"#.into();
        }
        return format!(r#"{{"access_token":"token-{code}","token_type":"Bearer"}}"#);
    }
    if head.starts_with("GET /userinfo ") {
        let user = head
            .lines()
            .find_map(|line| line.strip_prefix("authorization: Bearer token-"))
            .or_else(|| {
                head.lines()
                    .find_map(|line| line.strip_prefix("Authorization: Bearer token-"))
            })
            .unwrap_or("missing");
        if user == "noid" {
            return r#"{"private-key":"private-value"}"#.to_string();
        }
        if user == "null-profile" {
            return r#"{"sub":"reader","error":null}"#.into();
        }
        if user == "denied-profile" {
            return r#"{"sub":"reader","error":"invalid_token"}"#.into();
        }
        return format!(r#"{{"id":"{user}","email":"{user}@example.com","name":"{user}"}}"#);
    }
    r#"{"error":"unexpected_request"}"#.to_string()
}

#[test]
fn oauth_discovery_matches_the_documented_call_and_defaults() {
    let peer = Provider::start();
    let issuer = format!("http://127.0.0.1:{}", peer.port);
    let source = r#"import { oauth_discover, oauth_start } from "std/auth"
import { get_env } from "std/env"
let issuer = unwrap(get_env("FIXTURE_ISSUER"))
let client_id = "fixture-id"
let p = unwrap(oauth_discover(issuer, client_id))
assert(p["issuer"] == issuer && p["client_secret"] == "")
assert(p["supports_oidc"] && !p["use_pkce"])
assert(is_err(try { oauth_discover(issuer, client_id, "unused") }))
assert(is_err(try { oauth_discover(issuer, client_id, "", map { "use_pkce": true }) }))
print(unwrap(oauth_start(p, "https://client.invalid/callback")))"#;
    let mut run = Fixture::start(
        source,
        &["run"],
        &[
            ("FIXTURE_ISSUER", &issuer),
            ("APP_ENV", "development"),
            ("NO_PROXY", "*"),
            ("no_proxy", "*"),
        ],
    );
    assert!(run.wait().success(), "{}", run.stderr());
    let requests = peer.requests.clone();
    drop(peer);
    assert_eq!(requests.lock().unwrap().len(), 1);
    let url = reqwest::Url::parse(run.stdout().trim()).unwrap();
    assert_eq!(url.path(), "/authorize");
    let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(params["client_id"], "fixture-id");
    assert_eq!(params["scope"], "openid email profile");
    assert!(!params.contains_key("code_challenge"));

    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["docs", "oauth_discover", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let docs: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        docs["signature"],
        "oauth_discover(issuer: String, client_id: String) -> Result<Provider, String>"
    );
    assert_eq!(docs["params"].as_array().unwrap().len(), 2);
    assert_eq!(
        docs["examples"][0]["code"],
        "oauth_discover(issuer, client_id)"
    );
}

#[test]
fn oauth_needs_explicit_development_on_loopback() {
    let peer = Provider::start();
    let source = format!(
        r#"import {{ oauth_m2m, oauth_discover }} from "std/auth"
let base = "http://127.0.0.1:{}"
print(is_err(oauth_m2m(base + "/token", "fixture", "", [])))
print(is_err(oauth_discover(base, "fixture")))"#,
        peer.port
    );
    for (app, mode, blocked) in [
        ("", "", ""),
        ("development", "production", ""),
        ("development", "", "127.0.0.1"),
    ] {
        let mut run = Fixture::start(
            &source,
            &["run"],
            &[
                ("APP_ENV", app),
                ("NTNT_ENV", mode),
                ("NTNT_BLOCKED_HOSTS", blocked),
                ("NTNT_ALLOW_LOCALHOST", "true"),
                ("NTNT_SSRF_PROTECTION", "false"),
                ("NO_PROXY", "*"),
                ("no_proxy", "*"),
            ],
        );
        assert!(run.wait().success());
        assert_eq!(run.stdout().lines().collect::<Vec<_>>(), ["true", "true"]);
    }
    let requests = peer.requests.clone();
    drop(peer);
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
fn oauth_uses_direct_requests_and_rejects_redirects_and_bad_responses() {
    let peer = Provider::start();
    let proxy = Provider::start();
    let proxy_url = format!("http://127.0.0.1:{}", proxy.port);
    let source = format!(
        r#"import {{ oauth_m2m, oauth_introspect }} from "std/auth"
let base = "http://127.0.0.1:{}"
fn grant(path) {{ return oauth_m2m(base + path, "fixture", "", []) }}
print(is_ok(grant("/token")))
print(is_err(grant("/redirect")))
print(is_err(grant("/status")))
print(is_err(oauth_introspect(base + "/status", "", "fixture", "")))
print(is_err(oauth_introspect(base + "/large", "", "fixture", "")))"#,
        peer.port
    );
    let mut run = Fixture::start(
        &source,
        &["run"],
        &[
            ("APP_ENV", "development"),
            ("HTTP_PROXY", &proxy_url),
            ("http_proxy", &proxy_url),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ],
    );
    assert!(run.wait().success());
    let requests = peer.requests.clone();
    let forwarded = proxy.requests.clone();
    drop((peer, proxy));
    assert!(forwarded.lock().unwrap().is_empty());
    assert_eq!(requests.lock().unwrap().len(), 5);
    assert_eq!(run.stdout().lines().collect::<Vec<_>>(), ["true"; 5]);
}

#[test]
fn oauth_transport_errors_keep_location_but_not_source_or_response() {
    let peer = Provider::start();
    let source = format!(
        r#"import {{ oauth_m2m }} from "std/auth"
let base = "http://127.0.0.1:{}"
unwrap(oauth_m2m(base + "/denied", "private-source", "", []))"#,
        peer.port
    );
    let mut run = Fixture::start(
        &source,
        &["run"],
        &[
            ("APP_ENV", "development"),
            ("NO_PROXY", "*"),
            ("no_proxy", "*"),
        ],
    );
    assert!(!run.wait().success());
    assert_eq!(peer.requests.lock().unwrap().len(), 1);
    let diagnostic = run.stderr();
    assert!(diagnostic.contains("fixture.tnt:3") && diagnostic.contains("[auth]"));
    assert!(!diagnostic.contains("private-reply"));
    assert!(!diagnostic.contains("private-source"));
}

#[test]
fn oauth_call_errors_do_not_quote_arguments() {
    for call in [
        r#"oauth_m2m("private-source", "fixture")"#,
        r#"oauth_m2m(42, "private-source", "", [])"#,
        r#"unwrap(oauth_discover("https://private-source@localhost/", "fixture"))"#,
        r#"unwrap(oauth_introspect("https://localhost/#private-source", "", "fixture", ""))"#,
        r#"unwrap(oauth_exchange(map {}, "private-source", "", ""))"#,
        r#"unwrap(oauth_exchange(oauth("github", "fixture", ""), "private-source", "missing", "https://app.invalid/callback"))"#,
    ] {
        let source = format!(
            "import {{ oauth, oauth_m2m, oauth_discover, oauth_introspect, oauth_exchange }} from \"std/auth\"\n{call}"
        );
        let mut run = Fixture::start(&source, &["run"], &[]);
        assert!(!run.wait().success());
        let diagnostic = run.stderr();
        assert!(diagnostic.contains("fixture.tnt:2"));
        assert!(!diagnostic.contains("private-source"));
    }
}

#[test]
fn early_file_errors_respect_oauth_source_privacy() {
    for (source, private) in [
        ("import { oauth_validate } from \"std/auth\"\nlet result = oauth_validate(\"source-marker\", map {})?", true),
        ("import { oauth_validate } from \"std/auth\"\nlet result = oauth_validate(\"source-marker\", map {})\nlet claims = result?", true),
        ("import { oauth_validate } from \"std/auth\"\nlet result = oauth_validate(\"source-marker\", Err(\"stopped\")?)", true),
        ("let result = Err(\"ordinary\")? // source-marker", false),
    ] {
        let mut run = Fixture::start(source, &["run"], &[]);
        assert!(!run.wait().success());
        let diagnostic = run.stderr();
        assert!(diagnostic.contains("fixture.tnt:") && diagnostic.contains("stopped early"));
        assert_eq!(diagnostic.contains("source-marker"), !private);
    }
}

#[test]
fn nested_failures_do_not_quote_neighboring_provider_calls() {
    for failure in ["unwrap(result)", "let claims = result?"] {
        let source = format!(
            r#"import {{ oauth_validate }} from "std/auth"
let result = oauth_validate("before-marker", map {{}})
if true {{ let n = 1; {failure} }}
let later = oauth_validate("after-marker", map {{}})"#
        );
        let mut run = Fixture::start(&source, &["run"], &[]);
        assert!(!run.wait().success());
        let diagnostic = run.stderr();
        assert!(diagnostic.contains("fixture.tnt:3"));
        assert!(!diagnostic.contains("before-marker"));
        assert!(!diagnostic.contains("after-marker"));
    }
}

#[test]
fn a_shared_line_stays_private_for_other_runtime_errors() {
    for failure in ["let n = 1 / 0", "let a = [1]; let n = a[2]"] {
        let source = format!(
            "import {{ oauth_validate }} from \"std/auth\"\nlet ignored = oauth_validate(\"source-marker\", map {{}}); {failure}"
        );
        let mut run = Fixture::start(&source, &["run"], &[]);
        assert!(!run.wait().success());
        let diagnostic = run.stderr();
        assert!(diagnostic.contains("fixture.tnt:2"));
        assert!(!diagnostic.contains("source-marker"));
    }
}

#[test]
fn oauth_native_errors_are_private_but_unrelated_diagnostics_keep_source() {
    for (source, private) in [
        ("import { oauth_validate } from \"std/auth\"\nunwrap(oauth_validate(\"source-marker\", map {}))", true),
        ("import { oauth_validate } from \"std/auth\"\nfn validate(v) { return oauth_validate(v, map {}) }\n\n\nunwrap(validate(\"source-marker\"))", true),
        ("import { oauth_validate } from \"std/auth\"\nlet check = oauth_validate\ncheck(\"source-marker\", 1 / 0)", true),
        ("import { oauth_validate } from \"std/auth\"\nlet check = oauth_validate\n\"source-marker\".check(1 / 0)", true),
        ("import { oauth_validate } from \"std/auth\"\nlet check = oauth_validate\nlet response = check(\"source-marker\", map {})\nunwrap(response)", true),
        ("import { oauth_validate } from \"std/auth\"\nlet answer = oauth_validate(\n    \"source-marker\", map {})\nunwrap(answer)", true),
        ("import { oauth_validate } from \"std/auth\"\nlet result = oauth_validate(\"source-marker\", map {}); let n = 1; unwrap(result)", true),
        ("import { oauth_validate } from \"std/auth\"\nlet ignored = oauth_validate(\"fixture\", map {})\n\n\nunwrap(Err(\"ordinary\")) // source-marker", false),
        ("fn oauth(x) { return x }\nlet functions = [oauth]\nfunctions[0](1, 2) // source-marker", false),
        ("unwrap(Err(\"[auth] ordinary\")) // source-marker", false),
        ("import { oauth_validate } from \"std/auth\"\nfn ordinary() { unwrap(Err(\"ordinary\")) } // source-marker\n\nlet ignored = oauth_validate(\"fixture\", map {})\nordinary()", false),
    ] {
        let mut run = Fixture::start(source, &["run"], &[]);
        assert!(!run.wait().success());
        let diagnostic = run.stderr();
        assert!(diagnostic.contains("fixture.tnt:"), "{diagnostic}");
        assert_eq!(diagnostic.contains("source-marker"), !private);
    }
}

#[test]
fn oauth_does_not_initialize_the_fetch_limit() {
    let peer = Provider::start();
    let dir = tempfile::tempdir().unwrap();
    let env_file = dir.path().join("lower.env");
    std::fs::write(&env_file, "NTNT_MAX_RESPONSE_SIZE=1\n").unwrap();
    for initial in [false, true] {
        let source = format!(
            r#"import {{ oauth_m2m }} from "std/auth"
import {{ fetch }} from "std/http"
import {{ get_env, load_env }} from "std/env"
let base = "http://127.0.0.1:{}"
fn grant() {{ return oauth_m2m(base + "/token", "fixture", "", []) }}
if {initial} {{ assert(is_ok(grant())) }}
unwrap(load_env({}))
assert(unwrap(get_env("NTNT_MAX_RESPONSE_SIZE")) == "1")
print(is_err(grant()))
print(is_err(fetch(base + "/userinfo")))"#,
            peer.port,
            literal(&env_file.to_string_lossy())
        );
        let mut run = Fixture::start(
            &source,
            &["run"],
            &[
                ("APP_ENV", "development"),
                ("NTNT_MAX_RESPONSE_SIZE", "50000"),
                ("NO_PROXY", "*"),
                ("no_proxy", "*"),
            ],
        );
        assert!(run.wait().success(), "{}", run.stderr());
        assert_eq!(run.stdout().lines().collect::<Vec<_>>(), ["true", "true"]);
    }
    assert_eq!(peer.requests.lock().unwrap().len(), 5);
}

#[test]
fn oauth_checks_the_body_limit_before_parsing_and_bounds_the_host_setting() {
    let peer = Provider::start();
    let source = format!(
        r#"import {{ oauth_m2m }} from "std/auth"
print(is_ok(oauth_m2m("http://127.0.0.1:{}/token", "fixture", "", [])))"#,
        peer.port
    );
    let maximum = usize::MAX.to_string();
    for (limit, expected) in [("1", "false"), (maximum.as_str(), "true")] {
        let mut run = Fixture::start(
            &source,
            &["run"],
            &[
                ("APP_ENV", "development"),
                ("NTNT_MAX_RESPONSE_SIZE", limit),
            ],
        );
        assert!(run.wait().success());
        assert_eq!(run.stdout().trim(), expected);
    }
    assert_eq!(peer.requests.lock().unwrap().len(), 2);
}

fn literal(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

/// An app with built-in protected paths, a custom guard and sign-in page,
/// a write route and a route with its own authorization check.
fn oauth_app(provider_port: u16, enabled: bool, files: &Path) -> String {
    format!(
        r##"
import {{ enable_auth, get_user, oauth, sign_in_url }} from "std/auth"
import {{ write_file }} from "std/fs"
import {{ html, redirect, status, text }} from "std/http/server"

let provider = oauth("fixture", map {{
    "client_id": "fixture-client",
    "client_secret": "fixture-secret",
    "authorize_url": "https://idp.invalid/authorize",
    "token_url": "http://127.0.0.1:{provider_port}/token",
    "userinfo_url": "http://127.0.0.1:{provider_port}/userinfo",
    "use_pkce": true,
    "scopes": ["profile"]
}})

enable_auth([provider], map {{
    "session_secret": "fixture-session-secret-0123456789abcdef",
    "after_login": "/",
    "after_failure": "/sign-in-failed",
    "cookie_secure": false,
    "session_store": {store},
    "protected_paths": ["/reports/*", "/admin/*"],
    "return_to_requested_url": {enabled}
}})

fn home(req: Request) -> Response {{ return text("home") }}

fn report(req: Request) -> Response {{
    return text("report #{{req.params.id}} query=#{{req.query}}")
}}

fn archive(req: Request) -> Response {{
    unwrap(write_file({marker}, "archived"))
    return text("archived")
}}

fn admin_panel(req: Request) -> Response {{
    let user = get_user(req) otherwise {{ return status(401, "no session") }}
    if user["email"] != "admin@example.com" {{
        return status(403, "forbidden")
    }}
    return text("admin-panel")
}}

fn members(req: Request) -> Response {{
    let user = get_user(req) otherwise {{ return redirect(sign_in_url(req, "/login")) }}
    return text("members #{{user["email"]}}")
}}

fn login_page(req: Request) -> Response {{
    let next = sign_in_url(req.query_params.return_to, "/auth/fixture")
    return html("<a href=\"#{{next}}\">Sign in</a>")
}}

get("/", home)
get("/reports/{{id}}", report)
post("/reports/{{id}}/archive", archive)
get("/admin/panel", admin_panel)
get("/members", members)
get("/login", login_page)
listen(0, map {{ "fixture": true, "readiness": "json" }})
"##,
        marker = literal(files.join("archived").to_str().unwrap()),
        store = literal(&format!("sqlite:{}", files.join("auth.db").display()))
    )
}

/// `ntnt run` without inherited proxy settings, so the server reaches the
/// loopback provider directly.
fn serve(source: &str) -> (Fixture, SocketAddr) {
    let mut server = Fixture::start_with_command(source, &[("APP_ENV", "development")], |file| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with("_proxy")
            {
                command.env_remove(&key);
            }
        }
        command.arg("run").arg(file);
        command
    });
    let addr = server.ready();
    (server, addr)
}

struct App {
    server: Fixture,
    provider: Provider,
    files: tempfile::TempDir,
    addr: SocketAddr,
}

impl App {
    fn start(enabled: bool) -> Self {
        let provider = Provider::start();
        let files = tempfile::tempdir().unwrap();
        let (server, addr) = serve(&oauth_app(provider.port, enabled, files.path()));
        // Pin fixture ages before any sign-in. Pausing between redirects
        // must not race a valid token's expiry. Expiry tests set the age explicitly.
        let db = rusqlite::Connection::open(files.path().join("auth.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER pin_state AFTER INSERT ON auth_oauth_states BEGIN
            UPDATE auth_oauth_states SET created_at = 4102444800 WHERE state = NEW.state; END;
            CREATE TRIGGER pin_exchange AFTER INSERT ON auth_exchange_tokens BEGIN
            UPDATE auth_exchange_tokens SET created_at = 4102444800 WHERE token = NEW.token; END;
            CREATE TRIGGER pin_session AFTER INSERT ON auth_sessions BEGIN
            UPDATE auth_sessions SET expires_at = 4102444800 WHERE id = NEW.id; END;",
        )
        .unwrap();
        Self {
            server,
            provider,
            files,
            addr,
        }
    }

    fn browser(&self) -> Browser {
        Browser {
            addr: self.addr,
            session: None,
            sign_in: None,
        }
    }
}

impl Reply {
    fn redirect(&self) -> &str {
        assert_eq!(self.status, 302, "{self}");
        self.location().expect("missing redirect location")
    }
}

struct Browser {
    addr: SocketAddr,
    session: Option<String>,
    /// Ties an attempt to this browser.
    sign_in: Option<String>,
}

impl Browser {
    fn get(&mut self, target: &str) -> Reply {
        let cookies: Vec<_> = [&self.session, &self.sign_in]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let cookies = cookies.join("; ");
        let header = (!cookies.is_empty()).then_some(("Cookie", cookies.as_str()));
        let reply = send(self.addr, "GET", target, header.as_slice());
        if let Some(cookie) = reply.header("set-cookie") {
            let pair = cookie.split(';').next().unwrap().trim();
            if let Some(value) = pair.strip_prefix("ntnt_session=") {
                self.session = (!value.is_empty()).then(|| pair.to_owned());
            } else if pair.starts_with("ntnt_session_oauth_") {
                self.sign_in = Some(pair.to_owned());
            }
        }
        reply
    }

    fn start(&mut self, start: &str) -> Attempt {
        let reply = self.get(start);
        assert_eq!(reply.header("referrer-policy"), Some("no-referrer"));
        assert_no_destination(reply.redirect(), "authorization URL");
        Attempt::new(reply.redirect())
    }

    fn callback(&mut self, attempt: &Attempt, code: &str) -> String {
        let callback = self.get(&attempt.callback(code));
        assert_eq!(callback.status, 200, "{callback}");
        exchange_url(&callback.body)
    }

    fn finish(&mut self, attempt: &Attempt, code: &str) -> Reply {
        let exchange = self.callback(attempt, code);
        self.get(&exchange)
    }
}

fn exchange_url(page: &str) -> String {
    let (_, rest) = page
        .split_once("window.location.replace(\"")
        .unwrap_or_else(|| panic!("exchange page: {page}"));
    rest.split_once('"').unwrap().0.to_string()
}

/// The provider authorization URL of one sign-in attempt.
struct Attempt {
    state: String,
    code_challenge: String,
}

impl Attempt {
    fn callback(&self, code: &str) -> String {
        format!("/auth/fixture/callback?code={code}&state={}", self.state)
    }

    fn new(url: &str) -> Self {
        assert!(url.starts_with("https://idp.invalid/authorize?"), "{url}");
        let param = |name: &str| {
            url.split(['?', '&'])
                .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                .unwrap_or_else(|| panic!("{name} in {url}"))
                .to_string()
        };
        Self {
            state: param("state"),
            code_challenge: param("code_challenge"),
        }
    }
}

fn assert_no_destination(text: &str, place: &str) {
    for trace in ["reports", "return_to", "members", "admin"] {
        assert!(!text.contains(trace), "{place} saw {trace:?}: {text}");
    }
}

#[test]
fn only_userinfo_allows_a_null_error_extension() {
    let app = App::start(true);
    for (code, requests) in [("null-grant", 1), ("denied-profile", 2)] {
        let mut browser = app.browser();
        let attempt = browser.start("/auth/fixture");
        let failure = browser.get(&attempt.callback(code));
        assert_eq!(failure.redirect(), "/sign-in-failed");
        assert!(browser.session.is_none());
        assert_eq!(
            std::mem::take(&mut *app.provider.requests.lock().unwrap()).len(),
            requests
        );
    }
    let mut browser = app.browser();
    let attempt = browser.start("/auth/fixture?return_to=%2Freports%2F1");
    let landed = browser.finish(&attempt, "null-profile");
    assert_eq!(landed.redirect(), "/reports/1");
    assert_eq!(browser.get("/reports/1").status, 200);
}

#[test]
fn missing_identifier_never_reports_userinfo_fields() {
    let app = App::start(true);
    let mut browser = app.browser();
    let attempt = browser.start("/auth/fixture");
    let reply = browser.get(&attempt.callback("noid"));
    assert_eq!(reply.status, 500);
    assert!(browser.session.is_none());
    let diagnostics = format!("{}{}", reply.body, app.server.stderr());
    assert!(diagnostics.contains("no user ID"));
    assert!(!diagnostics.contains("private-key"));
    assert!(!diagnostics.contains("private-value"));
}

#[test]
fn signed_out_visitor_returns_to_the_exact_requested_target() {
    let app = App::start(true);
    for (target, encoded, handler_output) in [
        ("/reports/42", "/reports/42", "report 42 query="),
        ("/reports/42?", "/reports/42%3F", "report 42 query="),
        (
            PAGE,
            ENCODED_PAGE,
            "report 42 query=view=history&tag=a&tag=b&q=a%20b",
        ),
        (
            "/reports/a|b?q={x}&r=a%7Cb",
            "/reports/a%7Cb%3Fq%3D%7Bx%7D%26r%3Da%257Cb",
            "report a|b query=q={x}&r=a%7Cb",
        ),
        (
            "/reports/42/??view=history",
            "/reports/42/%3F%3Fview%3Dhistory",
            "report 42 query=?view=history",
        ),
        (
            "/reports/7?q=a+b&next=%2Fhome",
            "/reports/7%3Fq%3Da%2Bb%26next%3D%252Fhome",
            "report 7 query=q=a+b&next=%2Fhome",
        ),
    ] {
        let mut browser = app.browser();
        let guarded = browser.get(target);
        assert_eq!(guarded.redirect(), format!("/auth?return_to={encoded}"));
        let sign_in = browser.get(guarded.redirect());
        assert_eq!(
            sign_in.redirect(),
            format!("/auth/fixture?return_to={encoded}")
        );
        let attempt = browser.start(sign_in.redirect());
        let landed = browser.finish(&attempt, "reader");
        assert_eq!(landed.redirect(), target);
        let page = browser.get(landed.redirect());
        assert_eq!(page.status, 200, "{page}");
        assert!(page.body.contains(handler_output), "{page}");

        let requests = std::mem::take(&mut *app.provider.requests.lock().unwrap());
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_no_destination(request, "provider");
        }
        let token_body = requests[0].split_once("\r\n\r\n").unwrap().1;
        let verifier = form_value(token_body, "code_verifier").expect("PKCE verifier");
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, attempt.code_challenge);
        assert_eq!(form_value(token_body, "code"), Some("reader"));
        let output = format!("{}{}", app.server.stdout(), app.server.stderr());
        for secret in ["view=history", "view%3Dhistory", "code=reader", verifier] {
            assert!(!output.contains(secret), "sensitive query in server output");
        }
    }
}

#[test]
fn tabs_finishing_out_of_order_each_return_to_their_own_page() {
    let app = App::start(true);
    let mut browser = app.browser();

    let first = browser.start("/auth/fixture?return_to=%2Freports%2F1%3Ftab%3Dfirst");
    let second = browser.start("/auth/fixture?return_to=%2Freports%2F2%3Ftab%3Dsecond");
    assert_ne!(first.state, second.state);

    let landed = browser.finish(&second, "reader");
    assert_eq!(landed.redirect(), "/reports/2?tab=second");
    let landed = browser.finish(&first, "reader");
    assert_eq!(landed.redirect(), "/reports/1?tab=first");
    let page = browser.get(landed.redirect());
    assert_eq!(page.status, 200, "{page}");
    assert!(page.body.contains("report 1 query=tab=first"), "{page}");
}

#[test]
fn consumed_state_and_exchange_steps_never_reuse_a_destination() {
    let app = App::start(true);
    let mut browser = app.browser();

    let attempt = browser.start(&format!("/auth/fixture?return_to={ENCODED_PAGE}"));
    let callback_url = attempt.callback("reader");
    let exchange = browser.callback(&attempt, "reader");
    assert!(
        exchange.contains("return_sig="),
        "the exchange step signs its destination: {exchange}"
    );
    assert_eq!(browser.get(&exchange).redirect(), PAGE);
    // The state and the exchange token were each consumed.
    assert_eq!(browser.get(&callback_url).redirect(), "/sign-in-failed");
    assert_eq!(browser.get(&exchange).redirect(), "/sign-in-failed");

    // A destination edited in the exchange URL is not followed; the sign-in
    // itself still completes.
    let mut other = app.browser();
    let attempt = other.start("/auth/fixture?return_to=%2Freports%2F1");
    let edited = other
        .callback(&attempt, "reader")
        .replace("/reports/1", "/reports/2");
    assert!(edited.contains("/reports/2"));
    let landed = other.get(&edited);
    assert_eq!(landed.redirect(), "/", "{landed}");
    assert!(other.session.is_some(), "signed in on after_login");
}

#[test]
fn expired_attempts_cannot_restore_the_page_or_issue_a_cookie() {
    let app = App::start(true);
    let db = rusqlite::Connection::open(app.files.path().join("auth.db")).unwrap();
    let mut browser = app.browser();
    let start = "/auth/fixture?return_to=/reports/1";
    let stale = browser.start(start);
    assert_eq!(
        db.execute("UPDATE auth_oauth_states SET created_at = 0", [])
            .unwrap(),
        1
    );
    assert_eq!(
        browser.get(&stale.callback("reader")).redirect(),
        "/sign-in-failed"
    );
    assert!(app.provider.requests.lock().unwrap().is_empty());
    assert!(browser.session.is_none());

    let fresh = browser.start(start);
    let exchange = browser.callback(&fresh, "reader");
    assert_eq!(
        db.execute("UPDATE auth_exchange_tokens SET created_at = 0", [])
            .unwrap(),
        1
    );
    assert_eq!(browser.get(&exchange).redirect(), "/sign-in-failed");
    assert!(browser.session.is_none());
}

#[test]
fn unsafe_destinations_fall_back_to_after_login() {
    let app = App::start(true);
    for unsafe_target in [
        "%2F%2Fevil.example%2Freports",
        "https%3A%2F%2Fevil.example%2F",
        "%2F%5Cevil.example",
        "%2F%09%2Fevil.example",
        "%2Freports%0D%0ASet-Cookie%3A%20x%3D1",
        "%2F.%2F%2Fevil.example",
        "%2Fauth",
        "%2Fauth%2Ffixture",
        "%2Fauth%2Ffixture%2Fcallback%3Fcode%3Dx",
        "reports",
    ] {
        let mut browser = app.browser();
        let attempt = browser.start(&format!("/auth/fixture?return_to={unsafe_target}"));
        let landed = browser.finish(&attempt, "reader");
        assert_eq!(landed.redirect(), "/", "{unsafe_target}: {landed}");
        assert!(browser.session.is_some(), "{unsafe_target}");
    }
}

#[test]
fn writes_are_not_replayed_and_the_page_keeps_its_own_checks() {
    let app = App::start(true);
    let marker = app.files.path().join("archived");
    let mut browser = app.browser();
    let denied = send_with_body(
        app.addr,
        "POST",
        "/reports/42/archive",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        "confirm=yes",
    );
    assert_eq!(denied.redirect(), "/auth", "{denied}");
    let start = browser.get("/auth").redirect().to_string();
    let attempt = browser.start(&start);
    assert_eq!(browser.finish(&attempt, "reader").redirect(), "/");
    assert!(!marker.exists(), "the write ran");

    // Returning to a page does not grant access to it.
    for (user, status, message) in [("reader", 403, "forbidden"), ("admin", 200, "admin-panel")] {
        let mut browser = app.browser();
        let guarded = browser.get("/admin/panel");
        assert_eq!(guarded.redirect(), "/auth?return_to=/admin/panel");
        let sign_in = browser.get(guarded.redirect());
        let attempt = browser.start(sign_in.redirect());
        let landed = browser.finish(&attempt, user);
        assert_eq!(landed.redirect(), "/admin/panel");
        let page = browser.get(landed.redirect());
        assert_eq!(page.status, status, "{page}");
        assert!(page.body.contains(message), "{page}");
    }
}

#[test]
fn custom_guard_and_sign_in_page_hand_off_the_destination() {
    let app = App::start(true);
    let mut browser = app.browser();

    let guarded = browser.get("/members?x=1&x=2");
    assert_eq!(
        guarded.redirect(),
        "/login?return_to=/members%3Fx%3D1%26x%3D2"
    );
    let page = browser.get(guarded.redirect());
    let href = "/auth/fixture?return_to=/members%3Fx%3D1%26x%3D2";
    assert!(page.body.contains(&format!("href=\"{href}\"")), "{page}");
    let attempt = browser.start(href);
    let landed = browser.finish(&attempt, "reader");
    assert_eq!(landed.redirect(), "/members?x=1&x=2");
    let page = browser.get(landed.redirect());
    assert!(page.body.contains("members reader@example.com"), "{page}");
}

#[test]
fn without_the_option_sign_in_keeps_its_existing_redirects() {
    let app = App::start(false);
    let mut browser = app.browser();

    assert_eq!(browser.get(PAGE).redirect(), "/auth");
    assert_eq!(
        browser
            .get(&format!("/auth?return_to={ENCODED_PAGE}"))
            .redirect(),
        "/auth/fixture"
    );
    assert_eq!(browser.get("/members").redirect(), "/login");
    let start = browser.get(&format!("/auth/fixture?return_to={ENCODED_PAGE}"));
    assert_ne!(start.header("referrer-policy"), Some("no-referrer"));
    let attempt = Attempt::new(start.redirect());
    let exchange = browser.callback(&attempt, "reader");
    assert!(!exchange.contains("return_to"), "{exchange}");
    assert_eq!(browser.get(&exchange).redirect(), "/");
}
