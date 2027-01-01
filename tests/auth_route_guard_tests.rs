//! Auth route protection in live and buffered test modes of the async server.
//!
//! - The public exemption under the auth `route_prefix` covers std/auth's own
//!   handlers only. A custom handler sharing that prefix gets the protection
//!   the app asked for: `use_middleware(require_auth())` or a protected path.
//! - Auth decides on the canonical path the router matches, so repeated or
//!   trailing slashes cannot select a protected handler while missing its rule.
//! - Path rules never disappear while the server serves: setup that runs
//!   again then (another worker starting, a development reload) only adds
//!   rules.
#[path = "support/system_fixture.rs"]
mod fixture;
use fixture as system_fixture;
#[path = "support/http_peer.rs"]
mod http_peer;
#[path = "auth_route_guard_tests/return_to.rs"]
mod return_to;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

/// Where the auth guard sends a browser that has no session.
const LOGIN_PAGE: &str = "/auth";
const GITHUB_AUTHORIZE: &str = "https://github.com/login/oauth/authorize?";

/// Every request goes through `use_middleware(require_auth())`. The app wires
/// std/auth's convenience handlers itself (as `examples/auth_demo` does) and
/// registers `/auth/profile` before `enable_auth()`, so the router selects
/// these handlers rather than the built-in `{provider}` routes.
const REQUIRE_AUTH_APP: &str = r#"
import { auth_callback, auth_me, auth_start, enable_auth, oauth, require_auth } from "std/auth"
import { text } from "std/http/server"

fn profile(req: Request) -> Response { return text("custom-profile") }
fn settings(req: Request) -> Response { return text("custom-settings") }
fn revoke(req: Request) -> Response { return text("custom-revoke") }

get("/auth/profile", profile)
get("/auth/me", auth_me)
get("/auth/{provider}", auth_start)
get("/auth/{provider}/callback", auth_callback)
enable_auth([oauth("github", "fixture-client", "fixture-secret")], map { "session_secret": "fixture-session-secret-0123456789abcdef" })
use_middleware(require_auth())
get("/auth/account/settings", settings)
post("/auth/sessions/revoke", revoke)
listen(0, map { "fixture": true, "readiness": "json" })
"#;

/// Protection through path rules (`protected_paths` and `require_auth(path)`),
/// with the built-in auth routes and a public `/login` that signs in.
const PROTECTED_PATHS_APP: &str = r#"
import { enable_auth, oauth, require_auth, sign_in_session } from "std/auth"
import { redirect, text } from "std/http/server"

fn login(req: Request) -> Response { return sign_in_session(redirect("/public"), req, map { "subject_id": "fixture-user" }) }
fn public_page(req: Request) -> Response { return text("public-page") }
fn admin_home(req: Request) -> Response { return text("admin-home") }
fn admin_panel(req: Request) -> Response { return text("admin-panel") }
fn daily_report(req: Request) -> Response { return text("daily-report") }
fn auth_admin_panel(req: Request) -> Response { return text("auth-admin-panel") }

enable_auth([oauth("github", "fixture-client", "fixture-secret")], map { "session_secret": "fixture-session-secret-0123456789abcdef", "protected_paths": ["/auth/*"] })
require_auth("/admin/*")
require_auth("/reports/daily")
get("/login", login)
get("/public", public_page)
get("/admin", admin_home)
get("/admin/panel", admin_panel)
get("/reports/daily", daily_report)
get("/auth/admin/panel", auth_admin_panel)
listen(0, map { "fixture": true, "readiness": "json" })
"#;

/// Path rules from `protected_paths` and from `require_auth(path)`, for a
/// server with two workers. Worker 0 sets up and starts serving before the
/// second worker evaluates the same setup; that second setup waits after its
/// `enable_auth()` and before its `require_auth()` until `continue` exists
/// in `gate`.
fn second_setup_held_app(gate: &Path) -> String {
    let literal = |name: &str| serde_json::to_string(gate.join(name).to_str().unwrap()).unwrap();
    let (first_done, release) = (literal("first-setup-done"), literal("continue"));
    format!(
        r#"
import {{ enable_auth, require_auth }} from "std/auth"
import {{ sleep_ms }} from "std/concurrent"
import {{ exists, write_file }} from "std/fs"
import {{ text }} from "std/http/server"

fn admin_panel(req: Request) -> Response {{ return text("admin-panel") }}
fn invoices(req: Request) -> Response {{ return text("billing-invoices") }}
fn public_page(req: Request) -> Response {{ return text("public-page") }}

enable_auth([], map {{ "session_secret": "fixture-session-secret-0123456789abcdef", "protected_paths": ["/billing/*"] }})
if exists({first_done}) {{
    print("SECOND_SETUP_HELD")
    while !exists({release}) {{ sleep_ms(10) }}
}} else {{
    unwrap(write_file({first_done}, "done"))
}}
require_auth("/admin/*")
get("/admin/panel", admin_panel)
get("/billing/invoices", invoices)
get("/public", public_page)
print("SETUP_DONE")
listen(0, map {{ "fixture": true, "readiness": "json" }})
"#
    )
}

/// One `require_auth(path)` rule, edited during a development reload test.
const RELOADED_RULE_APP: &str = r#"
import { enable_auth, require_auth } from "std/auth"
import { text } from "std/http/server"

fn admin_panel(req: Request) -> Response { return text("admin-panel") }
fn daily_report(req: Request) -> Response { return text("daily-report") }
fn public_page(req: Request) -> Response { return text("public-page-v1") }

enable_auth([], map { "session_secret": "fixture-session-secret-0123456789abcdef" })
require_auth("/admin/*")
get("/admin/panel", admin_panel)
get("/reports/daily", daily_report)
get("/public", public_page)
listen(0, map { "fixture": true, "readiness": "json" })
"#;

/// RELOADED_RULE_APP plus `/hold`, for `ntnt test`, whose client
/// sends one request at a time: `/hold` writes `ready` in `gate`,
/// then holds the server until `go` exists there.
fn held_reload_app(gate: &Path) -> String {
    let literal = |name: &str| serde_json::to_string(gate.join(name).to_str().unwrap()).unwrap();
    let (ready, go) = (literal("ready"), literal("go"));
    format!(
        r#"
import {{ enable_auth, require_auth }} from "std/auth"
import {{ exists, write_file }} from "std/fs"
import {{ error, text }} from "std/http/server"
import {{ monotonic_deadline, monotonic_remaining, sleep }} from "std/time"

fn admin_panel(req: Request) -> Response {{ return text("admin-panel") }}
fn daily_report(req: Request) -> Response {{ return text("daily-report") }}
fn public_page(req: Request) -> Response {{ return text("public-page-v1") }}

fn hold(req: Request) -> Response {{
    unwrap(write_file({ready}, "ready"))
    let hang_guard_ms = 60000
    let deadline = unwrap(monotonic_deadline(hang_guard_ms))
    while !exists({go}) {{
        if unwrap(monotonic_remaining(deadline)) == 0 {{
            return error("hang guard: the test never created the go file")
        }}
        sleep(10)
    }}
    return text("held")
}}

enable_auth([], map {{ "session_secret": "fixture-session-secret-0123456789abcdef" }})
require_auth("/admin/*")
get("/admin/panel", admin_panel)
get("/reports/daily", daily_report)
get("/public", public_page)
get("/hold", hold)
listen(0, map {{ "fixture": true }})
"#
    )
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

    fn location(&self) -> Option<&str> {
        self.header("location")
    }
}

impl std::fmt::Display for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n\n{}", self.head, self.body)
    }
}

/// One raw HTTP/1.1 exchange, so the request target reaches the server exactly
/// as written (`//admin` is not rewritten by a client URL parser).
fn send(addr: SocketAddr, method: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
    send_with_body(addr, method, target, headers, "")
}

fn send_with_body(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Reply {
    let mut stream = TcpStream::connect_timeout(&addr, fixture::HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(fixture::HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(fixture::HANG_GUARD)).unwrap();
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n", body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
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
    Reply {
        status,
        head: head.to_string(),
        body: body.to_string(),
    }
}

/// The guard's denial for a browser: a redirect to the login page, and the
/// protected handler's output never appears.
fn assert_sent_to_login(reply: &Reply, request: &str, handler_output: &str) {
    assert_eq!(
        (reply.status, reply.location()),
        (302, Some(LOGIN_PAGE)),
        "{request} must require a session: {reply}"
    );
    assert!(
        !reply.body.contains(handler_output),
        "{request} ran the protected handler: {reply}"
    );
}

/// Sign in through the app's public `/login` route and return the cookie pair.
fn session_cookie(addr: SocketAddr) -> String {
    let reply = send(addr, "GET", "/login", &[]);
    assert_eq!(reply.status, 302, "login: {reply}");
    let cookie = reply.header("set-cookie").expect("login sets a cookie");
    let pair = cookie.split(';').next().unwrap().trim().to_string();
    assert!(pair.starts_with("ntnt_session="), "{cookie}");
    pair
}

/// Wait until the server has printed `marker` at least `count` times.
fn wait_for_output(server: &mut fixture::Fixture, marker: &str, count: usize) {
    let deadline = std::time::Instant::now() + fixture::HANG_GUARD;
    while server.stdout().matches(marker).count() < count {
        assert!(
            server.child.try_wait().unwrap().is_none(),
            "server exited before printing {marker}: {} {}",
            server.stdout(),
            server.stderr()
        );
        assert!(
            std::time::Instant::now() < deadline,
            "hang guard: waiting for {count} x {marker}: {} {}",
            server.stdout(),
            server.stderr()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Wait until `path` exists, which the app creates while `run` serves.
fn wait_for_file(run: &mut fixture::Fixture, path: &Path) {
    let deadline = std::time::Instant::now() + fixture::HANG_GUARD;
    while !path.exists() {
        assert!(
            run.child.try_wait().unwrap().is_none(),
            "exited before creating {}: {} {}",
            path.display(),
            run.stdout(),
            run.stderr()
        );
        assert!(
            std::time::Instant::now() < deadline,
            "hang guard: waiting for {}: {} {}",
            path.display(),
            run.stdout(),
            run.stderr()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Replace the served app's source for a development reload. The
/// modification time moves forward rather than the test sleeping past
/// coarse filesystem timestamps.
fn edit_app(app: &Path, edited: &str) {
    let previous = std::fs::metadata(app).unwrap().modified().unwrap();
    std::fs::write(app, edited).unwrap();
    std::fs::File::options()
        .write(true)
        .open(app)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(previous + Duration::from_secs(2)))
        .unwrap();
}

/// Start `ntnt test` on `source` with request flags such as `--get /path`.
/// Its server binds a free port; its requests start once the server listens.
fn ntnt_test(source: &str, requests: &[&str]) -> fixture::Fixture {
    let mut args = vec!["test", "--port", "0"];
    args.extend_from_slice(requests);
    // Uncolored output, whatever the environment asks for.
    fixture::Fixture::start(source, &args, &[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "0")])
}

/// One request as `ntnt test` reports it.
struct Reported {
    /// `METHOD PATH`
    request: String,
    /// 0 when the request could not be sent.
    status: u16,
    body: String,
}

/// Wait for `ntnt test` to exit and parse what it reports per request:
/// `[REQUEST n] METHOD PATH`, `[RESPONSE] STATUS (...)`, then the body. It
/// exits 1 when any response is an error (a 401 too), so callers check the
/// statuses instead.
fn reported_requests(run: &mut fixture::Fixture) -> Vec<Reported> {
    run.wait();
    let stdout = run.stdout();
    let report = stdout
        .find("[REQUEST 1] ")
        .map_or("", |start| &stdout[start..]);
    let mut reported: Vec<Reported> = Vec::new();
    let mut lines = report.lines();
    while let Some(line) = lines.next() {
        if line.starts_with("=== ") {
            break;
        }
        let Some((_, request)) = line
            .strip_prefix("[REQUEST ")
            .and_then(|line| line.split_once("] "))
        else {
            if let Some(last) = reported.last_mut() {
                last.body.push_str(line);
                last.body.push('\n');
            }
            continue;
        };
        let status = lines
            .next()
            .and_then(|line| line.strip_prefix("[RESPONSE] "))
            .and_then(|response| response.split_whitespace().next())
            .and_then(|status| status.parse().ok())
            .unwrap_or(0);
        reported.push(Reported {
            request: request.to_string(),
            status,
            body: String::new(),
        });
    }
    reported
}

fn statuses(reported: &[Reported]) -> Vec<(&str, u16)> {
    reported
        .iter()
        .map(|reported| (reported.request.as_str(), reported.status))
        .collect()
}

#[test]
fn development_error_pages_respect_provider_source_privacy() {
    let source = r#"import { oauth } from "std/auth"
fn provider(req) {
    let p = oauth("google", "client", "PRIVATE_FIXTURE", map { "use_pkce": Some("false") })
    return text("unreachable")
}
fn ordinary(req) {
    let n = 1 / 0
    return text("unreachable")
}
get("/provider", provider)
get("/ordinary", ordinary)
listen(0, map { "fixture": true, "readiness": "json" })"#;
    let mut server = fixture::Fixture::start(source, &["run"], &[("NTNT_ENV", "development")]);
    let addr = server.ready();
    let ordinary = send(addr, "GET", "/ordinary", &[]);
    assert_eq!(ordinary.status, 500);
    assert!(ordinary.body.contains("Source excerpt:") && ordinary.body.contains("let n = 1 / 0"));
    let reply = send(addr, "GET", "/provider", &[]);
    assert_eq!(reply.status, 500);
    assert!(
        reply.body.contains("use_pkce")
            && reply.body.contains("Location:")
            && reply.body.contains("fixture.tnt:3")
    );
    assert!(!reply.body.contains("PRIVATE_FIXTURE") && !reply.body.contains("Source excerpt:"));
}

#[test]
fn oauth_discovery_uses_the_supplied_credentials_and_options() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let metadata = serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": "https://idp.invalid/authorize",
        "token_endpoint": "https://idp.invalid/token",
        "jwks_uri": "https://idp.invalid/keys",
    });
    let (done, stop) = tokio::sync::oneshot::channel();
    let peer = std::thread::spawn(move || {
        let mut requests = Vec::new();
        http_peer::serve_connections(listener, stop, |mut stream| {
            let request = http_peer::read_fixture_request(&mut stream);
            let mut document = metadata.clone();
            let status = if request.starts_with("GET /redirect/") {
                "302 Found\r\nLocation: /.well-known/openid-configuration"
            } else if request.starts_with("GET /failed/") {
                document["issuer"] =
                    format!("{}/failed", metadata["issuer"].as_str().unwrap()).into();
                "503 Unavailable"
            } else {
                if request.starts_with("GET /insecure/") {
                    document["issuer"] =
                        format!("{}/insecure", metadata["issuer"].as_str().unwrap()).into();
                    document["token_endpoint"] = "http://idp.invalid/token".into();
                }
                "200 OK"
            };
            let document = document.to_string();
            requests.push(request);
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{document}", document.len()).unwrap();
        });
        requests
    });
    let source = r#"import { oauth_discover, oauth_start } from "std/auth"
import { get_env } from "std/env"
let issuer = unwrap(get_env("FIXTURE_ISSUER"))
let basic = unwrap(oauth_discover(issuer, "fixture-id"))
let private = unwrap(oauth_discover(issuer, "fixture-id", "fixture-secret"))
let scoped = unwrap(oauth_discover(issuer, "fixture-id", "fixture-secret", map { "scopes": ["openid", "read"], "use_pkce": true }))
let public_client = unwrap(oauth_discover(issuer, "fixture-id", "", map { "scopes": Some([Ok("read")]), "use_pkce": Ok(true) }))
for suffix in ["/wrong-issuer", "/insecure", "/redirect", "/failed"] {
    assert(is_err(oauth_discover(issuer + suffix, "fixture-id", "fixture-secret")))
}
assert(basic["client_secret"] == "")
assert(private["client_secret"] == "fixture-secret")
assert(scoped["client_secret"] == "fixture-secret")
assert(public_client["client_secret"] == "")
for p in [basic, private, scoped, public_client] {
    assert(p["issuer"] == issuer)
    assert(p["token_url"] == "https://idp.invalid/token")
    print(unwrap(oauth_start(p, "https://client.invalid/callback")))
}
"#;
    let mut run = fixture::Fixture::start(
        source,
        &["run"],
        &[
            ("FIXTURE_ISSUER", &issuer),
            ("APP_ENV", "development"),
            ("NO_PROXY", "*"),
            ("no_proxy", "*"),
        ],
    );
    let status = run.wait();
    done.send(()).unwrap();
    let requests = peer.join().unwrap();
    assert!(status.success(), "{}", run.stderr());
    let expected = [
        ("openid email profile", false),
        ("openid email profile", false),
        ("openid read", true),
        ("read", true),
    ];
    let paths = [
        "",
        "",
        "",
        "",
        "/wrong-issuer",
        "/insecure",
        "/redirect",
        "/failed",
    ];
    assert_eq!(requests.len(), paths.len());
    for (request, path) in requests.iter().zip(paths) {
        assert!(request.starts_with(&format!("GET {path}/.well-known/openid-configuration ")));
        assert!(!request.contains("fixture-secret") && !request.contains("fixture-id"));
    }
    let output = run.stdout();
    assert_eq!(output.lines().count(), expected.len());
    for (line, (scope, pkce)) in output.lines().zip(expected) {
        assert!(line.starts_with("https://idp.invalid/authorize?"));
        assert!(!line.contains("fixture-secret"));
        let url = reqwest::Url::parse(line).unwrap();
        let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(params["client_id"], "fixture-id");
        assert_eq!(params["scope"], scope);
        assert_eq!(params.contains_key("code_challenge"), pkce);
        assert_eq!(
            params.get("code_challenge_method").map(|s| s.as_ref()),
            pkce.then_some("S256")
        );
        assert!(!params.contains_key("client_secret"));
    }
}

#[test]
fn wrapped_provider_options_reach_the_sign_in_redirect() {
    let source = r#"
import { oauth, enable_auth } from "std/auth"
let builtin = oauth("google", "client", "fixture", map { "use_pkce": Some(true), "scopes": Ok([Some("profile"), "read"]), "prompt": Ok("select_account") })
let custom = oauth("own", map { "client_id": "client", "authorize_url": "https://idp.invalid/a", "token_url": "https://idp.invalid/t", "use_pkce": Ok(true), "supports_oidc": Some(true), "scopes": [Ok("profile"), Some("read")], "extra_params": Some(map { "prompt": "select_account" }) })
let manual = map { "name": "manual", "client_id": "client", "authorize_url": "https://idp.invalid/a", "token_url": "https://idp.invalid/t", "use_pkce": Some(Ok(true)), "supports_oidc": Ok(true), "scopes": Some(["profile", "read"]), "extra_params": map { "prompt": Some("select_account") } }
enable_auth([builtin, custom, manual], map { "session_store": "memory", "session_secret": "fixture-session-secret-0123456789abcdef", "cookie_secure": false })
listen(0, map { "fixture": true, "readiness": "json" })
"#;
    let mut server = fixture::Fixture::start(source, &["run"], &[("NTNT_TYPE_MODE", "strict")]);
    let addr = server.ready();
    for provider in ["google", "own", "manual"] {
        let reply = send(addr, "GET", &format!("/auth/{provider}"), &[]);
        assert_eq!(reply.status, 302, "{provider}");
        let url = reqwest::Url::parse(reply.location().unwrap()).unwrap();
        let values = |key: &str| {
            url.query_pairs()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(values("code_challenge_method"), ["S256"], "{provider}");
        assert_eq!(values("scope"), ["profile read"], "{provider}");
        assert_eq!(values("prompt"), ["select_account"], "{provider}");
        for key in ["code_challenge", "state", "nonce"] {
            assert!(
                matches!(values(key).as_slice(), [v] if !v.is_empty()),
                "{provider} {key}"
            );
        }
        assert!(values("client_secret").is_empty());
    }
}

#[test]
fn require_auth_middleware_protects_custom_handlers_under_the_auth_prefix() {
    let mut server = fixture::Fixture::start(REQUIRE_AUTH_APP, &["run"], &[]);
    let addr = server.ready();
    for (method, target, output) in [
        ("GET", "/auth/profile", "custom-profile"),
        ("GET", "/auth/account/settings", "custom-settings"),
        ("GET", "//auth/account/settings", "custom-settings"),
        ("POST", "/auth/sessions/revoke", "custom-revoke"),
    ] {
        let reply = send(addr, method, target, &[]);
        assert_sent_to_login(&reply, &format!("{method} {target}"), output);
    }
    // An API client gets the guard's JSON 401 instead of a redirect.
    let reply = send(
        addr,
        "POST",
        "/auth/sessions/revoke",
        &[("Accept", "application/json")],
    );
    assert_eq!(reply.status, 401, "{reply}");
    assert!(reply.body.contains("Authentication required"), "{reply}");
    assert!(!reply.body.contains("custom-revoke"), "{reply}");
}

#[test]
fn require_auth_middleware_keeps_std_auth_handlers_public() {
    let mut server = fixture::Fixture::start(REQUIRE_AUTH_APP, &["run"], &[]);
    let addr = server.ready();
    // Built-in login page: one provider, so it forwards to that provider.
    let reply = send(addr, "GET", "/auth", &[]);
    assert_eq!(
        (reply.status, reply.location()),
        (302, Some("/auth/github")),
        "{reply}"
    );
    // The app-wired convenience handlers start and finish the OAuth flow.
    let reply = send(addr, "GET", "/auth/github", &[]);
    assert_eq!(reply.status, 302, "{reply}");
    assert!(
        reply
            .location()
            .is_some_and(|to| to.starts_with(GITHUB_AUTHORIZE)),
        "{reply}"
    );
    let reply = send(addr, "GET", "/auth/github/callback", &[]);
    assert_eq!(
        (reply.status, reply.location()),
        (302, Some("/")),
        "{reply}"
    );
    // auth_me answers an anonymous caller itself.
    let reply = send(addr, "GET", "/auth/me", &[]);
    assert_eq!(reply.status, 401, "{reply}");
    assert!(reply.body.contains("Not authenticated"), "{reply}");
    // Built-in logout.
    let reply = send(addr, "POST", "/auth/logout", &[]);
    assert_eq!(
        (reply.status, reply.location()),
        (302, Some("/")),
        "{reply}"
    );
    assert!(reply.header("set-cookie").is_some(), "{reply}");
}

#[test]
fn protected_path_rule_protects_custom_handler_under_the_auth_prefix() {
    let mut server = fixture::Fixture::start(PROTECTED_PATHS_APP, &["run"], &[]);
    let addr = server.ready();
    let spellings = [
        "/auth/admin/panel",
        "//auth/admin/panel",
        "/auth//admin/panel",
    ];
    for target in spellings {
        let reply = send(addr, "GET", target, &[]);
        assert_sent_to_login(&reply, &format!("GET {target}"), "auth-admin-panel");
    }

    let cookie = session_cookie(addr);
    for target in spellings {
        let reply = send(addr, "GET", target, &[("Cookie", &cookie)]);
        assert_eq!(reply.status, 200, "GET {target} with a session: {reply}");
        assert!(reply.body.contains("auth-admin-panel"), "{reply}");
    }

    // `/auth/*` also covers the built-in auth routes; they stay public.
    let reply = send(addr, "GET", "/auth", &[]);
    assert_eq!(
        (reply.status, reply.location()),
        (302, Some("/auth/github")),
        "{reply}"
    );
    let reply = send(addr, "GET", "/auth/github", &[]);
    assert!(
        reply.status == 302
            && reply
                .location()
                .is_some_and(|to| to.starts_with(GITHUB_AUTHORIZE)),
        "{reply}"
    );
    let reply = send(addr, "GET", "/auth/github/callback", &[]);
    assert_eq!(
        (reply.status, reply.location()),
        (302, Some("/")),
        "{reply}"
    );
    let reply = send(addr, "GET", "/auth/health", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(reply.body.contains("\"ok\":true"), "{reply}");
    let reply = send(addr, "POST", "/auth/logout", &[]);
    assert_eq!(
        (reply.status, reply.location()),
        (302, Some("/")),
        "{reply}"
    );
}

#[test]
fn protected_path_rules_match_the_path_the_router_serves() {
    let mut server = fixture::Fixture::start(PROTECTED_PATHS_APP, &["run"], &[]);
    let addr = server.ready();
    let spellings = [
        // `/admin/*`: leading repeated slashes, interior and trailing ones.
        ("//admin", "admin-home"),
        ("//admin/", "admin-home"),
        ("//admin/panel", "admin-panel"),
        ("/admin//panel", "admin-panel"),
        ("/admin/panel/", "admin-panel"),
        ("/admin/panel", "admin-panel"),
        // `/reports/daily` (exact rule).
        ("/reports/daily", "daily-report"),
        ("/reports/daily/", "daily-report"),
        ("/reports//daily", "daily-report"),
        ("//reports/daily", "daily-report"),
        ("/reports//daily//", "daily-report"),
    ];
    for (target, output) in spellings {
        let reply = send(addr, "GET", target, &[]);
        assert_sent_to_login(&reply, &format!("GET {target}"), output);
    }

    let cookie = session_cookie(addr);
    for (target, output) in spellings {
        let reply = send(addr, "GET", target, &[("Cookie", &cookie)]);
        assert_eq!(reply.status, 200, "GET {target} with a session: {reply}");
        assert!(reply.body.contains(output), "GET {target}: {reply}");
    }

    // Unprotected paths stay public in every spelling.
    for target in ["/public", "//public", "/public/"] {
        let reply = send(addr, "GET", target, &[]);
        assert_eq!(reply.status, 200, "GET {target}: {reply}");
        assert!(reply.body.contains("public-page"), "GET {target}: {reply}");
    }
}

#[test]
fn auth_exemption_uses_the_path_the_router_serves() {
    // `//auth/github` selects the app-wired auth_start, like `/auth/github`.
    let mut server = fixture::Fixture::start(REQUIRE_AUTH_APP, &["run"], &[]);
    let addr = server.ready();
    let reply = send(addr, "GET", "//auth/github", &[]);
    assert_eq!(reply.status, 302, "{reply}");
    assert!(
        reply
            .location()
            .is_some_and(|to| to.starts_with(GITHUB_AUTHORIZE)),
        "{reply}"
    );
}

#[test]
fn path_rules_stay_in_force_while_another_worker_runs_setup() {
    let gate = tempfile::tempdir().unwrap();
    let mut server = fixture::Fixture::start(
        &second_setup_held_app(gate.path()),
        &["run"],
        &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    );
    let addr = server.ready();
    let protected = [
        ("/admin/panel", "admin-panel"),
        ("/billing/invoices", "billing-invoices"),
    ];
    // The second worker is held inside its setup, after enable_auth() and
    // before require_auth(), so worker 0 serves these requests alone.
    wait_for_output(&mut server, "SECOND_SETUP_HELD", 1);
    for (target, output) in protected {
        let reply = send(addr, "GET", target, &[]);
        assert_sent_to_login(
            &reply,
            &format!("GET {target} while the second worker runs setup"),
            output,
        );
    }

    std::fs::write(gate.path().join("continue"), "continue").unwrap();
    wait_for_output(&mut server, "SETUP_DONE", 2);
    // Both workers serve now; whichever takes a request denies it.
    for _ in 0..4 {
        for (target, output) in protected {
            let reply = send(addr, "GET", target, &[]);
            assert_sent_to_login(&reply, &format!("GET {target}"), output);
        }
    }
    let reply = send(addr, "GET", "/public", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(reply.body.contains("public-page"), "{reply}");
}

#[test]
fn development_reload_adds_path_rules_and_keeps_removed_ones_until_restart() {
    // Development mode, one worker: a reload applies on the next request.
    let mut server = fixture::Fixture::start(RELOADED_RULE_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let reply = send(addr, "GET", "/admin/panel", &[]);
    assert_sent_to_login(&reply, "GET /admin/panel", "admin-panel");
    let reply = send(addr, "GET", "/reports/daily", &[]);
    assert_eq!(reply.status, 200, "unprotected before the reload: {reply}");

    // The edit protects /reports/* instead of /admin/*.
    edit_app(
        &server.dir.path().join("fixture.tnt"),
        &RELOADED_RULE_APP
            .replace(
                r#"require_auth("/admin/*")"#,
                r#"require_auth("/reports/*")"#,
            )
            .replace("public-page-v1", "public-page-v2"),
    );
    let reply = send(addr, "GET", "/public", &[]);
    assert!(
        reply.status == 200 && reply.body.contains("public-page-v2"),
        "the reload must run before this request: {reply}\n{}",
        server.stderr()
    );

    // A rule the reloaded code adds applies at once.
    let reply = send(addr, "GET", "/reports/daily", &[]);
    assert_sent_to_login(
        &reply,
        "GET /reports/daily after the reload",
        "daily-report",
    );
    // A rule it no longer registers stays until restart: workers that have
    // not reloaded may still serve the old code that relies on it.
    let reply = send(addr, "GET", "/admin/panel", &[]);
    assert_sent_to_login(&reply, "GET /admin/panel after the reload", "admin-panel");
}

const PUBLIC_RELOAD_APP: &str = r#"
get("/public", fn(req) { return text("app-ready") })
listen(0, map { "fixture": true, "readiness": "json" })
"#;

// A public route makes partial setup observable without relying on any auth
// policy or credentials in the edited source.
const PARTIAL_PUBLIC_RELOAD: &str = r#"
get("/public", fn(req) { return text("incomplete-app") })
assert(false)
"#;

#[test]
fn development_server_refuses_incomplete_reload_until_setup_succeeds() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let app = server.dir.path().join("fixture.tnt");
    let broken_syntax = "let unfinished = {";

    // A parse error doesn't touch the running setup.
    edit_app(&app, broken_syntax);
    let reply = send(addr, "GET", "/public", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(reply.body.contains("app-ready"), "{reply}");

    edit_app(&app, PARTIAL_PUBLIC_RELOAD);
    let reply = send(addr, "GET", "/public", &[]);
    assert_eq!(reply.status, 503, "{reply}\n{}", server.stderr());
    assert!(!reply.body.contains("incomplete-app"), "{reply}");

    // A later rejected edit must not make the incomplete setup serveable.
    edit_app(&app, broken_syntax);
    let reply = send(addr, "GET", "/public", &[]);
    assert_eq!(reply.status, 503, "{reply}");
    assert!(!reply.body.contains("incomplete-app"), "{reply}");

    edit_app(
        &app,
        &PUBLIC_RELOAD_APP.replace("app-ready", "app-recovered"),
    );
    let reply = send(addr, "GET", "/public", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(reply.body.contains("app-recovered"), "{reply}");
}

#[test]
fn development_server_recovers_after_fixing_only_an_import() {
    let source = r#"
import { page_label } from "./labels.tnt"
get("/public", fn(req) { return text(page_label) })
listen(0, map { "fixture": true, "readiness": "json" })
"#;
    let mut server =
        fixture::Fixture::start_with_command(source, &[("NTNT_WORKERS", "1")], |app| {
            std::fs::write(
                app.with_file_name("labels.tnt"),
                "export let page_label = \"old\"",
            )
            .unwrap();
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
            command.arg("run").arg(app);
            command
        });
    let addr = server.ready();
    let labels = server.dir.path().join("labels.tnt");
    edit_app(&labels, "let unfinished = {");
    let reply = send(addr, "GET", "/public", &[]);
    assert_eq!(reply.status, 503, "{reply}\n{}", server.stderr());

    // The failed import may no longer be in the reload watch list.
    edit_app(&labels, "export let page_label = \"import-repaired\"");
    let reply = send(addr, "GET", "/public", &[]);
    assert_eq!(reply.status, 200, "{reply}\n{}", server.stderr());
    assert!(reply.body.contains("import-repaired"), "{reply}");
}

#[test]
fn server_block_routes_use_the_cli_router() {
    let mut run = ntnt_test(
        r#"
fn health(req) { text("ready") }
server 0 {
    GET /health -> health
    group "/api" { GET /items/{id: Int} -> health }
}
"#,
        &[
            "--get",
            "/health",
            "--get",
            "/api/items/7",
            "--get",
            "/api/items/bad",
            "--get",
            "/missing",
        ],
    );
    let replies = reported_requests(&mut run);
    assert_eq!(
        statuses(&replies),
        [
            ("GET /health", 200),
            ("GET /api/items/7", 200),
            ("GET /api/items/bad", 400),
            ("GET /missing", 404),
        ],
        "{}",
        run.stderr()
    );
    assert_eq!(replies[0].body.trim(), "ready");
}

#[test]
fn server_block_reload_stops_after_setup_not_inside_a_handler_import() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    let handlers = dir.join("handlers.tnt");
    let source = r#"
import { text } from "std/http/server"
export fn health(req) { text("first") }
"#;
    std::fs::write(&handlers, source).unwrap();
    std::fs::write(
        dir.join("service.tnt"),
        r#"
fn make_handler() {
    import { health } from "./handlers.tnt"
    return health
}
fn boot() { server 0 { GET /health -> make_handler() } }
mod service {
    if true { boot(); new_server() }
    new_server()
}
export fn after_shutdown() { true }
"#,
    )
    .unwrap();
    // Bootstrap with fixture readiness, then exercise a server started by an import.
    edit_app(
        &dir.join("fixture.tnt"),
        "import { after_shutdown } from \"./service.tnt\"\nnew_server()",
    );
    for version in ["first", "second"] {
        if version == "second" {
            edit_app(&handlers, &source.replace("first", "second"));
        }
        let reply = send(addr, "GET", "/health", &[]);
        assert_eq!(reply.status, 200, "{}", server.stderr());
        assert!(reply.body.contains(version), "{reply}");
    }
}

#[test]
fn ntnt_test_server_refuses_incomplete_reload() {
    let gate = tempfile::tempdir().unwrap();
    let mut run = ntnt_test(
        &held_reload_app(gate.path()),
        &["--get", "/public", "--get", "/hold", "--get", "/public"],
    );
    wait_for_file(&mut run, &gate.path().join("ready"));
    edit_app(&run.dir.path().join("fixture.tnt"), PARTIAL_PUBLIC_RELOAD);
    std::fs::write(gate.path().join("go"), "go").unwrap();

    let reported = reported_requests(&mut run);
    let output = format!("{}\n{}", run.stdout(), run.stderr());
    assert_eq!(
        statuses(&reported),
        [
            ("GET /public", 200),
            ("GET /hold", 200),
            ("GET /public", 503)
        ],
        "{output}"
    );
    assert!(!reported[2].body.contains("incomplete-app"), "{output}");
}

#[test]
fn ntnt_test_server_exempts_only_std_auth_handlers_under_the_auth_prefix() {
    let mut run = ntnt_test(
        REQUIRE_AUTH_APP,
        &[
            "--get",
            "/auth/me",
            "--get",
            "/auth/profile",
            "--get",
            "//auth/profile",
        ],
    );
    let reported = reported_requests(&mut run);
    let output = format!("{}\n{}", run.stdout(), run.stderr());
    // auth_me answers an anonymous caller itself; require_auth() sends the
    // custom handler's caller to the login page in either spelling.
    assert_eq!(
        statuses(&reported),
        [
            ("GET /auth/me", 401),
            ("GET /auth/profile", 302),
            ("GET //auth/profile", 302)
        ],
        "{output}"
    );
    assert!(reported[0].body.contains("Not authenticated"), "{output}");
    for denied in &reported[1..] {
        assert!(
            !denied.body.contains("custom-profile"),
            "{} ran the protected handler: {output}",
            denied.request
        );
    }
}

#[test]
fn ntnt_test_reload_adds_path_rules_and_keeps_removed_ones_until_restart() {
    let gate = tempfile::tempdir().unwrap();
    let source = held_reload_app(gate.path());
    let mut run = ntnt_test(
        &source,
        &[
            "--get",
            "/admin/panel",
            "--get",
            "/reports/daily",
            "--get",
            "/hold",
            "--get",
            "/public",
            "--get",
            "/reports/daily",
            "--get",
            "/admin/panel",
        ],
    );
    // The server holds /hold, so the edit lands between two requests.
    wait_for_file(&mut run, &gate.path().join("ready"));
    // The edit protects /reports/* instead of /admin/*.
    edit_app(
        &run.dir.path().join("fixture.tnt"),
        &source
            .replace(
                r#"require_auth("/admin/*")"#,
                r#"require_auth("/reports/*")"#,
            )
            .replace("public-page-v1", "public-page-v2"),
    );
    std::fs::write(gate.path().join("go"), "go").unwrap();

    let reported = reported_requests(&mut run);
    let output = format!("{}\n{}", run.stdout(), run.stderr());
    // After the reload, a rule the new code adds applies at once, and the
    // one it no longer registers stays until restart.
    assert_eq!(
        statuses(&reported),
        [
            ("GET /admin/panel", 302),
            ("GET /reports/daily", 200),
            ("GET /hold", 200),
            ("GET /public", 200),
            ("GET /reports/daily", 302),
            ("GET /admin/panel", 302)
        ],
        "{output}"
    );
    assert!(
        reported[3].body.contains("public-page-v2"),
        "the reload must run before this request: {output}"
    );
    for (denied, handler_output) in [
        (&reported[0], "admin-panel"),
        (&reported[4], "daily-report"),
        (&reported[5], "admin-panel"),
    ] {
        assert!(
            !denied.body.contains(handler_output),
            "{} ran the protected handler: {output}",
            denied.request
        );
    }
}
