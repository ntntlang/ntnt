//! Returning to the requested page after sign-in (#545), through a live
//! `ntnt run` server and a loopback OAuth provider this test owns. Each
//! sign-in follows the browser's steps in order: guard, sign-in page, start,
//! provider, callback, exchange, page. The provider only answers requests
//! the server makes during a callback, so no step races another.
//!
//! - The page a signed-out GET asked for, path and query, comes back after
//!   sign-in; writes, unsafe targets and replays fall back or fail.
//! - Each attempt keeps its own destination, so tabs can finish in any order.
//! - The provider never receives the destination; state and PKCE still work.
//! - The destination route runs its own checks with the new session.
//! - Custom guards, sign-in pages and `magic_link_flow` hand it off too.
//! - Without `return_to_requested_url`, behavior is unchanged.
#[path = "support/http_peer.rs"]
mod http_peer;
#[path = "support/system_fixture.rs"]
mod system_fixture;

use base64::Engine;
use http_peer::{read_fixture_request, serve_connections};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use system_fixture::{Fixture, HANG_GUARD};

const PAGE: &str = "/reports/42?view=history&tag=a&tag=b&q=a%20b";
const ENCODED_PAGE: &str = "/reports/42%3Fview%3Dhistory%26tag%3Da%26tag%3Db%26q%3Da%2520b";

/// A provider's token and userinfo endpoints on loopback. The code names the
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
                let body = provider_reply(&request);
                recorded.lock().unwrap().push(request);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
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

fn provider_reply(request: &str) -> String {
    let (head, body) = request.split_once("\r\n\r\n").unwrap_or((request, ""));
    if head.starts_with("POST /token ") {
        let code = form_value(body, "code").unwrap_or("missing");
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
        return format!(r#"{{"id":"{user}","email":"{user}@example.com","name":"{user}"}}"#);
    }
    r#"{"error":"unexpected_request"}"#.to_string()
}

fn literal(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

/// An app with built-in protected paths, a custom guard and sign-in page,
/// a write route and a route with its own authorization check.
fn oauth_app(provider_port: u16, enabled: bool, marker: &Path) -> String {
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
        marker = literal(marker.to_str().unwrap())
    )
}

/// `ntnt run` without inherited proxy settings, so the server reaches the
/// loopback provider directly.
fn serve(source: &str) -> (Fixture, SocketAddr) {
    let mut server = Fixture::start_with_command(source, &[], |file| {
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

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn location(&self) -> &str {
        self.header("location")
            .unwrap_or_else(|| panic!("expected a redirect: {self}"))
    }
}

impl std::fmt::Display for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n\n{}", self.head, self.body)
    }
}

/// One browser: a cookie jar holding the session cookie, and raw HTTP/1.1
/// requests so every target reaches the server exactly as written.
struct Browser {
    addr: SocketAddr,
    session: Option<String>,
}

impl Browser {
    fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            session: None,
        }
    }

    fn send(&mut self, method: &str, target: &str, body: &str) -> Reply {
        let mut stream = TcpStream::connect_timeout(&self.addr, HANG_GUARD).unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
        let mut request = format!(
            "{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        if !body.is_empty() {
            request.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
        }
        if let Some(session) = &self.session {
            request.push_str(&format!("Cookie: {session}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.take(1 << 20).read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or(0);
        let reply = Reply {
            status,
            head: head.to_string(),
            body: body.to_string(),
        };
        if let Some(cookie) = reply.header("set-cookie") {
            let pair = cookie.split(';').next().unwrap().trim();
            if let Some(value) = pair.strip_prefix("ntnt_session=") {
                self.session = (!value.is_empty()).then(|| pair.to_string());
            }
        }
        reply
    }

    fn get(&mut self, target: &str) -> Reply {
        self.send("GET", target, "")
    }

    /// Start an attempt at `start` (a sign-in route), returning the
    /// provider's authorization URL.
    fn start(&mut self, start: &str) -> Attempt {
        let reply = self.get(start);
        assert_eq!(reply.status, 302, "{start}: {reply}");
        assert_eq!(
            reply.header("referrer-policy"),
            Some("no-referrer"),
            "the start step keeps the page out of the provider's Referer: {reply}"
        );
        Attempt::new(reply.location())
    }

    /// Return from the provider with `code`, then follow the exchange step.
    /// Returns the final redirect.
    fn finish(&mut self, attempt: &Attempt, code: &str) -> Reply {
        let callback = self.get(&format!(
            "/auth/fixture/callback?code={code}&state={}",
            attempt.state
        ));
        assert_eq!(callback.status, 200, "callback: {callback}");
        let exchange = exchange_url(&callback.body);
        let reply = self.get(&exchange);
        assert_eq!(reply.status, 302, "exchange: {reply}");
        reply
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
    url: String,
    state: String,
    code_challenge: String,
}

impl Attempt {
    fn new(url: &str) -> Self {
        assert!(url.starts_with("https://idp.invalid/authorize?"), "{url}");
        let param = |name: &str| {
            url.split(['?', '&'])
                .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                .unwrap_or_else(|| panic!("{name} in {url}"))
                .to_string()
        };
        Self {
            url: url.to_string(),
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
fn signed_out_visitor_returns_to_the_requested_page_and_query() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let (server, addr) = serve(&oauth_app(
        provider.port,
        true,
        &markers.path().join("archived"),
    ));
    let mut browser = Browser::new(addr);

    let guarded = browser.get(PAGE);
    assert_eq!(guarded.status, 302, "{guarded}");
    assert_eq!(
        guarded.location(),
        format!("/auth?return_to={ENCODED_PAGE}")
    );
    let sign_in = browser.get(guarded.location());
    assert_eq!(
        sign_in.location(),
        format!("/auth/fixture?return_to={ENCODED_PAGE}")
    );
    let attempt = browser.start(sign_in.location());
    assert_no_destination(&attempt.url, "the authorization URL");

    let landed = browser.finish(&attempt, "reader");
    assert_eq!(landed.location(), PAGE, "{landed}");
    let page = browser.get(landed.location());
    assert_eq!(page.status, 200, "{page}");
    assert!(
        page.body
            .contains("report 42 query=view=history&tag=a&tag=b&q=a%20b"),
        "{page}"
    );

    // The provider saw a token and a userinfo request, neither carrying the
    // page, and the PKCE verifier that matches this attempt's challenge.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for request in &requests {
        assert_no_destination(request, "the provider");
    }
    let token_body = requests[0].split_once("\r\n\r\n").unwrap().1;
    let verifier = form_value(token_body, "code_verifier").expect("PKCE verifier");
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    assert_eq!(challenge, attempt.code_challenge);
    assert_eq!(form_value(token_body, "code"), Some("reader"));

    // The server's own output names neither the page's query nor the
    // provider's code.
    let output = format!("{}{}", server.stdout(), server.stderr());
    for secret in ["view=history", "view%3Dhistory", "code=reader", verifier] {
        assert!(!output.contains(secret), "{secret} in {output}");
    }
}

#[test]
fn characters_browsers_send_unescaped_come_back_as_sent() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let (_server, addr) = serve(&oauth_app(
        provider.port,
        true,
        &markers.path().join("archived"),
    ));
    let mut browser = Browser::new(addr);

    // Browsers leave `|` unescaped in a path and `{`, `}` in a query; the
    // route parameter and raw query must match a direct visit.
    let page = "/reports/a|b?q={x}&r=a%7Cb";
    let guarded = browser.get(page);
    assert_eq!(
        guarded.location(),
        "/auth?return_to=/reports/a%7Cb%3Fq%3D%7Bx%7D%26r%3Da%257Cb"
    );
    let start = browser.get(guarded.location()).location().to_string();
    let attempt = browser.start(&start);
    let landed = browser.finish(&attempt, "reader");
    assert_eq!(landed.location(), page);
    let reply = browser.get(landed.location());
    assert!(
        reply.body.contains("report a|b query=q={x}&r=a%7Cb"),
        "{reply}"
    );

    // A trailing slash and a query that itself starts with `?` come back
    // too: relative links on the page resolve as on a direct visit.
    let mut browser = Browser::new(addr);
    let page = "/reports/42/??view=history";
    let guarded = browser.get(page);
    assert_eq!(
        guarded.location(),
        "/auth?return_to=/reports/42/%3F%3Fview%3Dhistory"
    );
    let start = browser.get(guarded.location()).location().to_string();
    let attempt = browser.start(&start);
    let landed = browser.finish(&attempt, "reader");
    assert_eq!(landed.location(), page);
    let reply = browser.get(landed.location());
    assert!(
        reply.body.contains("report 42 query=?view=history"),
        "{reply}"
    );
}

#[test]
fn tabs_finishing_out_of_order_each_return_to_their_own_page() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let (_server, addr) = serve(&oauth_app(
        provider.port,
        true,
        &markers.path().join("archived"),
    ));
    let mut browser = Browser::new(addr);

    let first = browser.start("/auth/fixture?return_to=%2Freports%2F1%3Ftab%3Dfirst");
    let second = browser.start("/auth/fixture?return_to=%2Freports%2F2%3Ftab%3Dsecond");
    assert_ne!(first.state, second.state);

    let landed = browser.finish(&second, "reader");
    assert_eq!(landed.location(), "/reports/2?tab=second");
    let landed = browser.finish(&first, "reader");
    assert_eq!(landed.location(), "/reports/1?tab=first");
    let page = browser.get(landed.location());
    assert_eq!(page.status, 200, "{page}");
    assert!(page.body.contains("report 1 query=tab=first"), "{page}");
}

#[test]
fn consumed_state_and_exchange_steps_never_reuse_a_destination() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let (_server, addr) = serve(&oauth_app(
        provider.port,
        true,
        &markers.path().join("archived"),
    ));
    let mut browser = Browser::new(addr);

    let attempt = browser.start(&format!("/auth/fixture?return_to={ENCODED_PAGE}"));
    let callback_url = format!("/auth/fixture/callback?code=reader&state={}", attempt.state);
    let callback = browser.get(&callback_url);
    let exchange = exchange_url(&callback.body);
    assert!(
        exchange.contains("return_sig="),
        "the exchange step signs its destination: {exchange}"
    );
    assert_eq!(browser.get(&exchange).location(), PAGE);
    // The state and the exchange token were each consumed.
    assert_eq!(browser.get(&callback_url).location(), "/sign-in-failed");
    assert_eq!(browser.get(&exchange).location(), "/sign-in-failed");

    // A destination edited in the exchange URL is not followed; the sign-in
    // itself still completes.
    let mut other = Browser::new(addr);
    let attempt = other.start("/auth/fixture?return_to=%2Freports%2F1");
    let callback = other.get(&format!(
        "/auth/fixture/callback?code=reader&state={}",
        attempt.state
    ));
    let edited = exchange_url(&callback.body).replace("/reports/1", "/reports/2");
    let landed = other.get(&edited);
    assert_eq!(landed.location(), "/", "{landed}");
    assert!(other.session.is_some(), "signed in on after_login");
}

#[test]
fn unsafe_destinations_fall_back_to_after_login() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let (_server, addr) = serve(&oauth_app(
        provider.port,
        true,
        &markers.path().join("archived"),
    ));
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
        let mut browser = Browser::new(addr);
        let attempt = browser.start(&format!("/auth/fixture?return_to={unsafe_target}"));
        let landed = browser.finish(&attempt, "reader");
        assert_eq!(landed.location(), "/", "{unsafe_target}: {landed}");
        assert!(browser.session.is_some(), "{unsafe_target}");
    }
}

#[test]
fn writes_are_not_replayed_and_the_page_keeps_its_own_checks() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let marker = markers.path().join("archived");
    let (_server, addr) = serve(&oauth_app(provider.port, true, &marker));

    // A form post that needs a session goes to sign in without a
    // destination, and signing in does not run it.
    let mut browser = Browser::new(addr);
    let denied = browser.send("POST", "/reports/42/archive", "confirm=yes");
    assert_eq!(denied.location(), "/auth", "{denied}");
    let start = browser.get("/auth").location().to_string();
    let attempt = browser.start(&start);
    assert_eq!(browser.finish(&attempt, "reader").location(), "/");
    assert!(!marker.exists(), "the write ran");

    // Returning to a page does not grant access to it.
    let mut reader = Browser::new(addr);
    let guarded = reader.get("/admin/panel");
    assert_eq!(guarded.location(), "/auth?return_to=/admin/panel");
    let start = reader.get(guarded.location()).location().to_string();
    let attempt = reader.start(&start);
    let landed = reader.finish(&attempt, "reader");
    assert_eq!(landed.location(), "/admin/panel");
    let page = reader.get("/admin/panel");
    assert_eq!(page.status, 403, "{page}");

    let mut admin = Browser::new(addr);
    let sign_in = admin.get("/admin/panel").location().to_string();
    let start = admin.get(&sign_in).location().to_string();
    let attempt = admin.start(&start);
    assert_eq!(admin.finish(&attempt, "admin").location(), "/admin/panel");
    let page = admin.get("/admin/panel");
    assert_eq!(
        (page.status, page.body.contains("admin-panel")),
        (200, true),
        "{page}"
    );
}

#[test]
fn custom_guard_and_sign_in_page_hand_off_the_destination() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let (_server, addr) = serve(&oauth_app(
        provider.port,
        true,
        &markers.path().join("archived"),
    ));
    let mut browser = Browser::new(addr);

    let guarded = browser.get("/members?x=1&x=2");
    assert_eq!(
        guarded.location(),
        "/login?return_to=/members%3Fx%3D1%26x%3D2"
    );
    let page = browser.get(guarded.location());
    let href = "/auth/fixture?return_to=/members%3Fx%3D1%26x%3D2";
    assert!(page.body.contains(&format!("href=\"{href}\"")), "{page}");
    let attempt = browser.start(href);
    let landed = browser.finish(&attempt, "reader");
    assert_eq!(landed.location(), "/members?x=1&x=2");
    let page = browser.get(landed.location());
    assert!(page.body.contains("members reader@example.com"), "{page}");
}

#[test]
fn without_the_option_sign_in_keeps_its_existing_redirects() {
    let provider = Provider::start();
    let markers = tempfile::tempdir().unwrap();
    let (_server, addr) = serve(&oauth_app(
        provider.port,
        false,
        &markers.path().join("archived"),
    ));
    let mut browser = Browser::new(addr);

    assert_eq!(browser.get(PAGE).location(), "/auth");
    assert_eq!(
        browser
            .get(&format!("/auth?return_to={ENCODED_PAGE}"))
            .location(),
        "/auth/fixture"
    );
    assert_eq!(browser.get("/members").location(), "/login");
    let start = browser.get(&format!("/auth/fixture?return_to={ENCODED_PAGE}"));
    assert_ne!(start.header("referrer-policy"), Some("no-referrer"));
    let attempt = Attempt::new(start.location());
    let callback = browser.get(&format!(
        "/auth/fixture/callback?code=reader&state={}",
        attempt.state
    ));
    let exchange = exchange_url(&callback.body);
    assert!(!exchange.contains("return_to"), "{exchange}");
    assert_eq!(browser.get(&exchange).location(), "/");
}

/// A local-only app whose magic-link delivery writes the emailed URL to
/// `outbox`, with one active account.
fn magic_link_app(enabled: bool, outbox: &Path) -> String {
    format!(
        r#"
import {{ bootstrap_local_user, enable_auth, magic_link_flow, set_local_password }} from "std/auth"
import {{ write_file }} from "std/fs"
import {{ text }} from "std/http/server"

enable_auth([], map {{
    "session_secret": "fixture-session-secret-0123456789abcdef",
    "cookie_secure": false,
    "protected_paths": ["/reports/*"],
    "return_to_requested_url": {enabled}
}})
unwrap(bootstrap_local_user("reader@example.com", "fixture-setup-password-1"))
unwrap(set_local_password("reader@example.com", "fixture-setup-password-1", "fixture-password-2"))

fn email_login(req: Request) -> Response {{
    return magic_link_flow(req, map {{
        "base_url": "http://localhost",
        "success_url": "/",
        "failure_url": "/email-login",
        "eligible": fn(email) {{ return true }},
        "deliver": fn(message) {{
            unwrap(write_file({outbox}, message["url"]))
            return Ok(true)
        }},
        "authorize": fn(identity) {{ return Ok(map {{}}) }}
    }})
}}

fn report(req: Request) -> Response {{
    return text("report #{{req.params.id}} query=#{{req.query}}")
}}

get("/email-login", email_login)
post("/email-login", email_login)
get("/email-login/consume", email_login)
post("/email-login/consume", email_login)
get("/reports/{{id}}", report)
listen(0, map {{ "fixture": true, "readiness": "json" }})
"#,
        outbox = literal(outbox.to_str().unwrap())
    )
}

/// Request a link from the request page, then open and confirm it the way
/// its confirmation page does. Returns the emailed URL and the final reply.
fn magic_sign_in(browser: &mut Browser, outbox: &Path, request_page: &str) -> (String, Reply) {
    let page = browser.get(request_page);
    let (_, rest) = page
        .body
        .split_once("<form method=\"post\" action=\"")
        .unwrap_or_else(|| panic!("request page: {page}"));
    let action = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    let sent = browser.send("POST", &action, "email=reader%40example.com");
    assert_eq!(sent.status, 200, "{sent}");
    let url = std::fs::read_to_string(outbox).expect("a link was delivered");
    std::fs::remove_file(outbox).unwrap();
    let (link, token) = url.split_once("#token=").unwrap();
    let link = link.strip_prefix("http://localhost").unwrap();
    let confirmation = browser.get(link);
    let (_, rest) = confirmation
        .body
        .split_once("action=\"")
        .unwrap_or_else(|| panic!("confirmation page: {confirmation}"));
    let action = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    let reply = browser.send("POST", &action, &format!("token={token}"));
    assert_eq!(reply.status, 302, "{reply}");
    (url, reply)
}

#[test]
fn magic_link_sign_in_returns_to_the_requested_page() {
    let outbox_dir = tempfile::tempdir().unwrap();
    let outbox = outbox_dir.path().join("outbox");
    let (_server, addr) = serve(&magic_link_app(true, &outbox));
    let mut browser = Browser::new(addr);

    // The page reached through a custom link to the request page.
    let request_page = format!("/email-login?return_to={ENCODED_PAGE}");
    let (url, landed) = magic_sign_in(&mut browser, &outbox, &request_page);
    assert!(
        url.starts_with(&format!(
            "http://localhost/email-login/consume?return_to={ENCODED_PAGE}#token="
        )),
        "{url}"
    );
    assert_eq!(landed.location(), PAGE);
    let page = browser.get(PAGE);
    assert_eq!(page.status, 200, "{page}");

    let mut other = Browser::new(addr);
    let (url, landed) = magic_sign_in(
        &mut other,
        &outbox,
        "/email-login?return_to=%2F%2Fevil.example",
    );
    assert!(!url.contains("return_to"), "{url}");
    assert_eq!(landed.location(), "/");
}

#[test]
fn magic_link_sign_in_ignores_destinations_without_the_option() {
    let outbox_dir = tempfile::tempdir().unwrap();
    let outbox = outbox_dir.path().join("outbox");
    let (_server, addr) = serve(&magic_link_app(false, &outbox));
    let mut browser = Browser::new(addr);
    let (url, landed) = magic_sign_in(
        &mut browser,
        &outbox,
        &format!("/email-login?return_to={ENCODED_PAGE}"),
    );
    assert!(
        url.starts_with("http://localhost/email-login/consume#token="),
        "{url}"
    );
    assert_eq!(landed.location(), "/");
}
