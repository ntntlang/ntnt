//! Auth route protection over the real async `ntnt run` server and the
//! synchronous server that `ntnt test` and `ntnt intent check` run.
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

/// RELOADED_RULE_APP plus `/hold`, for `ntnt test`, whose single-threaded
/// server serves one request at a time: `/hold` writes `ready` in `gate`,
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
    let mut stream = TcpStream::connect_timeout(&addr, fixture::HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(fixture::HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(fixture::HANG_GUARD)).unwrap();
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n"
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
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

/// A declarative `server { }` block: the block is the server start, so the
/// same route must be found by `ntnt test` and by a development reload.
const SERVER_BLOCK_APP: &str = r#"
import { text } from "std/http/server"

fn health(req: Request) -> Response { return text("ready-v1") }

server 0 {
    GET /health -> health
    GET /items/{id: Int}/details -> health
    GET /items/latest/details -> health
    GET /posts/latest -> health
    GET /posts/{id: Int} -> health
}
server 0 { GET /unreachable -> assert(false) }
new_server()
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

#[test]
fn ntnt_test_serves_server_block_routes_and_404s_unknown_paths() {
    let mut run = ntnt_test(
        SERVER_BLOCK_APP,
        &[
            "--get",
            "/health",
            "--get",
            "/items/latest/details",
            "--get",
            "/posts/latest",
            "--get",
            "/items/7/details",
            "--get",
            "/items/nope/details",
            "--get",
            "/items/nope/other",
            "--get",
            "/missing",
        ],
    );
    let reported = reported_requests(&mut run);
    let output = format!("{}\n{}", run.stdout(), run.stderr());
    assert_eq!(
        statuses(&reported),
        [
            ("GET /health", 200),
            ("GET /items/latest/details", 200),
            ("GET /posts/latest", 200),
            ("GET /items/7/details", 200),
            ("GET /items/nope/details", 400),
            ("GET /items/nope/other", 404),
            ("GET /missing", 404)
        ],
        "{output}"
    );
    assert!(reported[0].body.contains("ready-v1"), "{output}");
}

#[test]
fn typed_route_beats_a_broader_pattern_in_either_order() {
    let typed = "GET /x/{id: Int}/k -> narrow";
    let broad = "GET /x/{one}/{two} -> fallback";
    for (first, second) in [(broad, typed), (typed, broad)] {
        let app = format!(
            r#"
fn narrow(req) {{ text("narrow") }}
fn fallback(req) {{ text("fallback") }}
server 0 {{
    {first}
    {second}
}}
"#
        );
        let mut run = ntnt_test(
            &app,
            &["--get", "/x/abc/k", "--get", "/x/42/k", "--get", "/x/abc/y"],
        );
        let reported = reported_requests(&mut run);
        assert_eq!(
            statuses(&reported),
            [
                ("GET /x/abc/k", 400),
                ("GET /x/42/k", 200),
                ("GET /x/abc/y", 200)
            ],
            "first: {first}, stderr: {}",
            run.stderr()
        );
        assert_eq!(reported[1].body.trim(), "narrow");
        assert_eq!(reported[2].body.trim(), "fallback");
    }
}

#[test]
fn library_edit_does_not_replay_the_server_block_as_a_file_route() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    std::fs::create_dir(dir.join("lib")).unwrap();
    std::fs::create_dir(dir.join("routes")).unwrap();
    let file_route = dir.join("routes/about.tnt");
    let handler = r#"export fn get(req) { return text("file-v1") }"#;
    std::fs::write(&file_route, handler).unwrap();
    let marker = dir.join("setup-marker");
    let replayed_marker = dir.join("replayed");
    let library = dir.join("lib/labels.tnt");
    std::fs::write(&library, "export fn label() { return \"one\" }").unwrap();
    let app = format!(
        r#"
import {{ text }} from "std/http/server"
import {{ exists, write_file }} from "std/fs"
libs("lib/")
routes("routes/")
fn health(req) {{ return text("ready") }}
// Make an unexpected second evaluation observable without starting another server.
if exists({marker}) {{ unwrap(write_file({replayed}, "yes")) }} else {{
    unwrap(write_file({marker}, "yes"))
    server 0 {{ GET /health -> health }}
}}
"#,
        marker = serde_json::to_string(&marker).unwrap(),
        replayed = serde_json::to_string(&replayed_marker).unwrap()
    );
    edit_app(&dir.join("fixture.tnt"), &app);
    assert_eq!(send(addr, "GET", "/health", &[]).status, 200);
    assert!(marker.is_file());
    assert!(send(addr, "GET", "/about", &[]).body.contains("file-v1"));
    edit_app(&library, "export fn label() { return \"two\" }");
    let reply = send(addr, "GET", "/health", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(
        !replayed_marker.exists(),
        "a library-only edit replayed the main source"
    );
    edit_app(&file_route, &handler.replace("file-v1", "file-v2"));
    let reply = send(addr, "GET", "/about", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(reply.body.contains("file-v2"), "{reply}");
}

#[test]
fn rediscovery_keeps_server_block_routes_and_middleware() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    let routes = dir.join("routes");
    std::fs::create_dir(&routes).unwrap();
    std::fs::create_dir(dir.join("other")).unwrap();
    std::fs::create_dir(dir.join("lib")).unwrap();
    let ran = dir.join("lib-ran");
    let setup = format!(
        r#"
import {{ exists, write_file }} from "std/fs"
assert(!exists({ran}))
unwrap(write_file({ran}, "once"))
get("/fromlib", fn(req) {{ return text("lib-route") }})
use_middleware(fn(req) {{
    if req.path == "/libguard" {{ return text("lib-guard") }}
    return req
}})
"#,
        ran = serde_json::to_string(&ran).unwrap()
    );
    std::fs::write(dir.join("lib/setup.tnt"), setup).unwrap();
    let other = dir.join("other/later.tnt");
    let later = r#"export fn get(req) { return text("later-v1") }"#;
    std::fs::write(&other, later).unwrap();
    std::fs::create_dir(dir.join("middleware")).unwrap();
    let middleware = dir.join("middleware/check.tnt");
    let check = r#"
get("/side", fn(req) { return text("old-side") })
export fn middleware(req) {
        if req.path == "/check" { return text("file-v1") }
        return req
    }"#;
    std::fs::write(&middleware, check).unwrap();
    edit_app(
        &dir.join("fixture.tnt"),
        r#"
routes("routes/")
get("/between", fn(req) { return text("inline") })
routes("other/")
fn guard(req) {
    if req.path == "/guard" { return text("protected") }
    return req
}
fn health(req) { return text("ready") }
server 0 {
    middleware [guard]
    GET /health -> health
    GET /guard -> health
    GET /libguard -> health
    GET /check -> health
}
"#,
    );
    let expect = |path: &str, body: &str| {
        let reply = send(addr, "GET", path, &[]);
        assert_eq!(reply.status, 200, "{path}: {reply}");
        assert!(reply.body.contains(body), "{path}: {reply}");
    };
    expect("/check", "file-v1");
    assert!(ran.is_file());
    expect("/side", "old-side");
    expect("/fromlib", "lib-route");
    expect("/libguard", "lib-guard");
    expect("/guard", "protected");
    // A new subdirectory changes the directory count even on coarse filesystems.
    let nested = routes.join("more");
    std::fs::create_dir(&nested).unwrap();
    let page = nested.join("index.tnt");
    std::fs::write(&page, r#"export fn get(req) { return text("added") }"#).unwrap();
    expect("/health", "ready");
    expect("/more", "added");
    expect("/fromlib", "lib-route");
    expect("/libguard", "lib-guard");
    expect("/guard", "protected");
    edit_app(&other, &later.replace("later-v1", "later-v2"));
    expect("/later", "later-v2");
    // A broken edit must not publish a table missing the last working guard.
    edit_app(&middleware, "export fn middleware(req) {");
    expect("/check", "file-v1");
    expect("/more", "added");
    edit_app(
        &middleware,
        &check
            .replace("file-v1", "file-v2")
            .replace("/side", "/renamed"),
    );
    expect("/check", "file-v2");
    assert_eq!(send(addr, "GET", "/side", &[]).status, 404);
    expect("/renamed", "old-side");
    expect("/between", "inline");
    expect("/fromlib", "lib-route");
    expect("/libguard", "lib-guard");
    expect("/guard", "protected");
    expect("/more", "added");
    std::fs::remove_file(&page).unwrap();
    std::fs::remove_dir(&nested).unwrap();
    expect("/health", "ready");
    expect("/later", "later-v2");
    assert_eq!(send(addr, "GET", "/more", &[]).status, 404);
}

#[test]
fn discovery_reuses_unchanged_imports_and_refreshes_edited_helpers() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    std::fs::create_dir(dir.join("routes")).unwrap();
    let helper = dir.join("helper.tnt");
    let source = r#"get("/helper", fn(req) { text("initial") })
export fn label() { text("initial") }"#;
    std::fs::write(&helper, source).unwrap();
    std::fs::write(
        dir.join("routes/page.tnt"),
        r#"
import { label } from "../helper.tnt"
export fn get(req) { return label() }
"#,
    )
    .unwrap();
    edit_app(
        &dir.join("fixture.tnt"),
        r#"routes("routes/")
server 0 { GET /ready -> fn(req) { text("ok") } }"#,
    );
    assert!(send(addr, "GET", "/helper", &[]).body.contains("initial"));
    std::fs::create_dir(dir.join("routes/extra")).unwrap();
    assert_eq!(send(addr, "GET", "/helper", &[]).status, 200);
    for version in ["second", "third"] {
        edit_app(&helper, &source.replace("initial", version));
        for path in ["/helper", "/page"] {
            let reply = send(addr, "GET", path, &[]);
            assert_eq!(reply.status, 200, "{reply}");
            assert!(reply.body.contains(version), "{reply}");
        }
    }
}

#[test]
fn discovery_only_library_edit_and_deletion_replace_the_setup() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    std::fs::create_dir(dir.join("routes")).unwrap();
    std::fs::create_dir(dir.join("lib")).unwrap();
    let library = dir.join("lib/setup.tnt");
    let source = r#"get("/report", fn(req) { text("first") })"#;
    std::fs::write(&library, source).unwrap();
    edit_app(
        &dir.join("fixture.tnt"),
        r#"
routes("routes/")
fn health(req) { text("ready") }
server 0 { GET /health -> health }
"#,
    );
    assert!(send(addr, "GET", "/report", &[]).body.contains("first"));
    edit_app(&library, &source.replace("first", "second"));
    assert!(send(addr, "GET", "/report", &[]).body.contains("second"));
    std::fs::remove_file(&library).unwrap();
    assert_eq!(send(addr, "GET", "/health", &[]).status, 200);
    assert_eq!(send(addr, "GET", "/report", &[]).status, 404);
}

#[test]
fn middleware_discovery_keeps_invariants_and_rejects_resets() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    std::fs::create_dir(dir.join("routes")).unwrap();
    edit_app(
        &dir.join("fixture.tnt"),
        r#"
struct Checked { own: Int }
impl Checked { invariant self.own >= 0 }
routes("routes/")
fn health(req) { let c = Checked { own: 1 }; text("ready") }
server 0 { GET /health -> health
 GET /check -> health }
"#,
    );
    assert_eq!(send(addr, "GET", "/health", &[]).status, 200);
    std::fs::create_dir(dir.join("middleware")).unwrap();
    let file = dir.join("middleware/guard.tnt");
    let guard = r#"export fn middleware(req) { if req.path == "/check" { return text("guarded") } return req }"#;
    std::fs::write(&file, guard).unwrap();
    assert!(send(addr, "GET", "/check", &[]).body.contains("guarded"));
    edit_app(
        &file,
        "struct Checked { own: Int }\nimpl Checked { invariant self.own > 100 }\nassert(false)",
    );
    assert_eq!(send(addr, "GET", "/health", &[]).status, 200);
    edit_app(
        &file,
        "new_server()\nget(\"/wrong\", fn(req) { text(\"wrong\") })",
    );
    assert!(send(addr, "GET", "/check", &[]).body.contains("guarded"));
    assert_eq!(send(addr, "GET", "/wrong", &[]).status, 404);
    edit_app(&file, &guard.replace("guarded", "repaired"));
    assert!(send(addr, "GET", "/check", &[]).body.contains("repaired"));
}

#[test]
fn in_place_route_edit_replaces_module_registrations() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    std::fs::create_dir(dir.join("routes")).unwrap();
    let page = dir.join("routes/page.tnt");
    std::fs::create_dir(dir.join("lib")).unwrap();
    let library = dir.join("lib/labels.tnt");
    std::fs::write(&library, "export fn label() { return 1 }").unwrap();
    let source = r#"
get("/side", fn(req) { text("side-v1") })
export fn get(req) { text("page-v1") }
"#;
    std::fs::write(&page, source).unwrap();
    edit_app(
        &dir.join("fixture.tnt"),
        r#"
routes("routes/")
fn health(req) { text("ready") }
server 0 { GET /health -> health }
"#,
    );
    assert!(send(addr, "GET", "/side", &[]).body.contains("side-v1"));
    edit_app(&library, "export fn label() { return 2 }");
    assert!(send(addr, "GET", "/page", &[]).body.contains("page-v1"));
    edit_app(
        &page,
        &source.replace("/side", "/renamed").replace("v1", "v2"),
    );
    assert_eq!(send(addr, "GET", "/side", &[]).status, 404);
    assert!(send(addr, "GET", "/renamed", &[]).body.contains("side-v2"));
    assert!(send(addr, "GET", "/page", &[]).body.contains("page-v2"));
    edit_app(&page, r#"export fn get(req) { text("page-v3") }"#);
    assert!(send(addr, "GET", "/page", &[]).body.contains("page-v3"));
    assert_eq!(send(addr, "GET", "/renamed", &[]).status, 404);
    // A previously export-only file can start registering routes on an edit.
    edit_app(&page, source);
    assert!(send(addr, "GET", "/page", &[]).body.contains("page-v1"));
    assert_eq!(send(addr, "GET", "/side", &[]).status, 200);
    edit_app(&page, r#"export fn get(req) { text("page-v4") }"#);
    std::fs::create_dir(dir.join("routes/new")).unwrap();
    assert_eq!(send(addr, "GET", "/side", &[]).status, 404);
    assert_eq!(send(addr, "GET", "/health", &[]).status, 200);
}

#[test]
fn nested_discovery_replays_only_through_its_owner() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    std::fs::create_dir(dir.join("routes")).unwrap();
    std::fs::create_dir(dir.join("middleware")).unwrap();
    std::fs::create_dir_all(dir.join("nested/routes")).unwrap();
    std::fs::create_dir(dir.join("nested/lib")).unwrap();
    std::fs::write(
        dir.join("nested/lib/setup.tnt"),
        r#"get("/nestedlib", fn(req) { return text("nested library") })"#,
    )
    .unwrap();
    let layer = dir.join("middleware/pass.tnt");
    let source = r#"
fn pass(req) { return req }
use_middleware(pass)
routes("../nested/routes/")
export fn middleware(req) { if req.path == "/check" { return text("before") } return req }
"#;
    std::fs::write(&layer, source).unwrap();
    edit_app(
        &dir.join("fixture.tnt"),
        r#"
routes("routes/")
fn check(req) { return text("missed") }
server 0 { GET /check -> check }
"#,
    );
    let reply = send(addr, "GET", "/check", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(reply.body.contains("before"));
    assert_eq!(send(addr, "GET", "/nestedlib", &[]).status, 200);
    edit_app(&layer, &source.replace("before", "after"));
    let reply = send(addr, "GET", "/check", &[]);
    assert_eq!(reply.status, 200, "{reply} {}", server.stderr());
    assert!(reply.body.contains("after"));
    assert_eq!(send(addr, "GET", "/nestedlib", &[]).status, 200);
}

#[test]
fn main_replay_finishes_imports_inside_the_listener() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    let dir = server.dir.path();
    std::fs::write(
        dir.join("factory.tnt"),
        r#"
import { text } from "std/http/server"
export fn health(req) { text("factory-ready") }
"#,
    )
    .unwrap();
    edit_app(
        &dir.join("fixture.tnt"),
        r#"
fn factory() {
    import { health } from "./factory.tnt"
    return health
}
server 0 { GET /health -> factory() }
new_server()
"#,
    );
    let reply = send(addr, "GET", "/health", &[]);
    assert_eq!(reply.status, 200, "{}", server.stderr());
    assert!(reply.body.contains("factory-ready"));
}

#[test]
fn development_reload_replaces_server_block_handler_body() {
    let mut server = fixture::Fixture::start(PUBLIC_RELOAD_APP, &["run"], &[("NTNT_WORKERS", "1")]);
    let addr = server.ready();
    // Bootstrap with JSON readiness, then switch the running app to block routing.
    edit_app(&server.dir.path().join("fixture.tnt"), SERVER_BLOCK_APP);
    let reply = send(addr, "GET", "/health", &[]);
    assert_eq!(reply.status, 200, "{reply}");
    assert!(reply.body.contains("ready-v1"), "{reply}");

    edit_app(
        &server.dir.path().join("fixture.tnt"),
        &SERVER_BLOCK_APP.replace("ready-v1", "ready-v2"),
    );
    let reply = send(addr, "GET", "/health", &[]);
    assert_eq!(
        reply.status,
        200,
        "the reload must keep the route findable: {reply}\n{}",
        server.stderr()
    );
    assert!(
        reply.body.contains("ready-v2"),
        "the reload must run the new handler body: {reply}"
    );
}
