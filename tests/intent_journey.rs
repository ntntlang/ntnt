//! End-to-end, through the public lint/check commands and the real fixture server.
#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;
use serde_json::Value;
use std::process::{Command, Output};

fn invoke(suite: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["intent", "check"])
        .arg(suite)
        .args(args)
        .env("NTNT_JOURNEY_DB", "not-an-owned-database")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "")
        .bounded_output()
}

fn report(output: Output, pass: bool) -> Value {
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("only-for-this-fixture") && !text.contains("PRIVATE_"),
            "{text}"
        );
    }
    let data: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
    assert_eq!(output.status.success(), pass, "{data}");
    assert_eq!(data["passed"], pass, "{data}");
    data
}

#[test]
fn example_checks_one_named_journey_and_reads_the_write_back() {
    let suite = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/session_journey/server.intent");
    let data = report(
        invoke(&suite, &["--case", "Send a message", "--json"]),
        true,
    );
    assert_eq!(data["summary"]["total_scenarios"], 1);
    assert!(data["total_assertions"].as_u64().unwrap() >= 13);
    let steps = data["features"][0]["scenarios"][0]["journey"]["steps"]
        .as_array()
        .unwrap();
    assert_eq!(steps.len(), 8);
    assert!(steps.iter().all(|s| s["outcome"] == "pass"));
}
const APP: &str = include_str!("../examples/session_journey/server.tnt");
const SUITE: &str = include_str!("../examples/session_journey/server.intent");
const ONE: &str = "Feature: Fixture\n  Journey: Ready\n    GET /\n      → status 200\n";

fn fixture(app: &str, suite: &str, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("case.intent");
    std::fs::write(&path, suite).unwrap();
    std::fs::write(path.with_extension("tnt"), app).unwrap();
    invoke(&path, args)
}
fn journey(data: &Value) -> &Value {
    &data["features"][0]["scenarios"][0]["journey"]
}

#[test]
fn a_success_response_without_the_insert_fails_at_readback() {
    let broken = APP
        .lines()
        .filter(|line| !line.contains("INSERT INTO messages"))
        .collect::<Vec<_>>()
        .join("\n");
    let data = report(
        fixture(&broken, SUITE, &["--case", "Send a message", "--json"]),
        false,
    );
    let steps = &journey(&data)["steps"];
    assert_eq!(steps[4]["status"], 200, "{data}");
    assert_eq!(steps[4]["outcome"], "pass");
    assert_eq!(steps[5]["status"], 404);
    assert_eq!(steps[5]["failure"], "assertion");
    assert_eq!(steps[6]["outcome"], "blocked");
    assert_eq!(steps[7]["outcome"], "blocked");
    let output = fixture(&broken, SUITE, &["--case", "Send a message", "-vv"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        !output.status.success()
            && text.contains("Step 6")
            && text.contains("HTTP 404")
            && text.contains("Blocked")
            && !text.contains("only-for-this-fixture"),
        "{text}"
    );
}

#[test]
fn failed_capture_and_bad_csrf_stop_the_journey() {
    let missing = SUITE.replace("form compose _csrf", "form compose missing");
    let bad = SUITE.replace("field _csrf = $csrf", "field _csrf = \"PRIVATE_bad\"");
    for (suite, ix, why) in [(missing, 2usize, "capture"), (bad, 4, "assertion")] {
        let data = report(
            fixture(APP, &suite, &["--case", "Send a message", "--json"]),
            false,
        );
        let steps = &journey(&data)["steps"];
        assert_eq!(steps[ix]["failure"], why, "{data}");
        if ix == 4 {
            assert_eq!(steps[ix]["status"], 403);
        }
        assert_eq!(steps[ix + 1]["outcome"], "blocked");
    }
}

#[test]
fn fresh_client_and_next_case_do_not_inherit_login_or_sqlite() {
    // Exercise session persistence without paying for password provisioning on
    // each launch. Reusing the DB fails CREATE TABLE; reusing the jar sends
    // the first session's cookie even if a fresh store would reject it.
    let app = r#"
import { get_env } from "std/env"
import { connect, execute } from "std/db/sqlite"
import { enable_auth, sign_in_session, current_user } from "std/auth"
import { get_cookie, text, status } from "std/http/server"
let path = unwrap(get_env("NTNT_JOURNEY_DB"))
let db = unwrap(connect(path))
unwrap(execute(db, "CREATE TABLE fixture (id INTEGER PRIMARY KEY)", []))
enable_auth([], map {
    "session_store": "sqlite:#{path}",
    "session_secret": "synthetic-session-isolation-test-key",
    "cookie_secure": false
})
post("/start", fn(req) {
    return sign_in_session(text("started"), req, map { "subject_id": "reader", "email": "reader@example.test" })
})
get("/session", fn(req) {
    if is_none(get_cookie(req, "ntnt_session")) { return status(401, "no cookie") }
    if is_none(current_user(req)) { return status(403, "stale cookie") }
    return text("signed in")
})
listen(0)
"#;
    let suite = r#"Feature: Isolation
  Journey: Keep the default client signed in
    POST /start
      → status 200
    GET /session
      → status 200
    GET /session as visitor
      → status 401
    GET /session
      → status 200
  Journey: A fresh app and client
    GET /session
      → status 401
"#;
    let data = report(fixture(app, suite, &["--json"]), true);
    assert_eq!(data["summary"]["passing_scenarios"], 2);
    assert_eq!(data["passed_assertions"], 5);
}

#[test]
fn rejects_invalid_plans_before_execution() {
    for plan in [
        "",
        "GET /",
        "GET //outside\n→ status 200",
        "GET /../outside\n→ status 200",
        "GET /{unknown}\n→ status 200",
        "POST /\nfield x = $unknown\n→ status 200",
        "GET /\n→ status 200\n→ unsupported PRIVATE_binding",
        "GET /\n→ status 200\ncapture x from json /id\ncapture x from json /id",
    ] {
        let data = report(
            fixture(
                "print(\"PRIVATE_started\")",
                &format!("Feature: Fixture\nJourney: Plan\n{plan}"),
                &["--json"],
            ),
            false,
        );
        assert!(data["parse_error"].is_string(), "{data}");
    }
}

#[test]
fn app_output_cannot_establish_readiness_or_replace_results() {
    let app = r#"print("NTNT_READY {\"host\":\"127.0.0.1\",\"port\":1}")
print("PRIVATE_startup")"#;
    let data = report(fixture(app, ONE, &["--json"]), false);
    assert_eq!(journey(&data)["failure"], "startup");
    assert_eq!(data["total_assertions"], 0);
    let app = r#"import { text } from "std/http/server"
get("/", fn(req) { return text("PRIVATE_body") })
listen(0)
print("PRIVATE_teardown")
assert(false)"#;
    let data = report(fixture(app, ONE, &["--json"]), false);
    assert_eq!(journey(&data)["failure"], "teardown", "{data}");
    assert_eq!(data["passed_assertions"], 1);
}

#[test]
fn native_selection_never_starts_the_journey_app() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("mixed.intent");
    let marker = dir.path().join("started");
    std::fs::write(
        &suite,
        format!(
            "{}\n{ONE}",
            include_str!("../examples/native_testing/library.intent")
        ),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("domain.tnt"),
        include_str!("../examples/native_testing/domain.tnt"),
    )
    .unwrap();
    std::fs::write(
        suite.with_extension("tnt"),
        format!(
            "import {{ write_file }} from \"std/fs\"\nwrite_file({}, \"started\")",
            serde_json::to_string(&marker).unwrap()
        ),
    )
    .unwrap();
    let data = report(
        invoke(&suite, &["--json", "--case", "Normalize a title directly"]),
        true,
    );
    assert_eq!(data["summary"]["total_scenarios"], 1);
    assert!(!marker.exists());
    let data = report(invoke(&suite, &["--json", "--case", "Ready"]), false);
    assert_eq!(journey(&data)["failure"], "startup");
    assert!(data.get("glossary").is_none(), "{data}");
    assert!(marker.exists());
}
#[test]
fn cancellation_reaps_the_child_and_removes_the_owned_fixture() {
    use ntnt::intent::{
        self,
        journey::{Failure, Fixture},
        IntentFile,
    };
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("fixture.tnt");
    let db_record = dir.path().join("db-record");
    let ready = dir.path().join("entered");
    // The child acknowledges setup only after recording the actual path. It
    // cannot complete normally, and the supervisor cancels on acknowledgement.
    std::fs::write(
        &app,
        format!(
            r#"import {{ write_file }} from "std/fs"
import {{ get_env }} from "std/env"
import {{ sleep_ms }} from "std/concurrent"
write_file({}, unwrap(get_env("NTNT_JOURNEY_DB")))
write_file({}, "entered")
while true {{ sleep_ms(1000) }}"#,
            serde_json::to_string(&db_record).unwrap(),
            serde_json::to_string(&ready).unwrap()
        ),
    )
    .unwrap();
    let fixture = Fixture {
        executable: env!("CARGO_BIN_EXE_ntnt").into(),
        app: Some(app),
        interrupted: Box::new(move || ready.exists()),
    };
    let suite = IntentFile::parse_content(ONE, "fixture.intent".into()).unwrap();
    let result =
        intent::run_selected_tests(&suite, 0, &[], Some(&fixture.executable), Some(&fixture));
    assert!(!result.passed());
    let report = result.features[0].scenarios[0].journey.as_ref().unwrap();
    assert_eq!(report.failure, Some(Failure::Interrupted), "{report:?}");
    let db = std::path::PathBuf::from(std::fs::read_to_string(db_record).unwrap());
    assert!(db.is_absolute() && !db.parent().unwrap().exists());
}

#[test]
fn journey_example_is_discoverable_and_lints() {
    let help = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["intent", "check", "--help"])
        .bounded_output();
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout)
        .unwrap()
        .contains("examples/session_journey/server.intent"));
    let lint = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args([
            "intent",
            "lint",
            "examples/session_journey/server.intent",
            "--json",
        ])
        .bounded_output();
    assert!(lint.status.success(), "{lint:?}");
    let data: Value = serde_json::from_slice(&lint.stdout).unwrap();
    assert_eq!(data["scenarios_checked"], 2, "{data}");
}
#[test]
fn shutdown_and_markdown_cannot_mask_a_failure() {
    let app = r#"import { text } from "std/http/server"
get("/",fn(req){return text("ok")})
listen(0)"#;
    let failing = app.replace("listen(0)", "on_shutdown(fn(){assert(false)})\nlisten(0)");
    let data = report(fixture(&failing, ONE, &["--json"]), false);
    assert_eq!(data["passed_assertions"], 1);
    assert_eq!(journey(&data)["failure"], "teardown");
    for heading in [
        "## Check logout",
        "## Glossary checks",
        "## Glossary [Technical Bindings]",
        "## Glossary [Technical Bindings]\n### Check logout:",
    ] {
        let suite = format!("{ONE}{heading}\n GET /missing\n → status 200\n");
        let data = report(fixture(app, &suite, &["--json"]), false);
        assert_eq!(journey(&data)["steps"][1]["status"], 404);
    }
}

#[test]
fn repeated_cookie_fields_are_checked_individually() {
    let app = r#"
import { text, with_cookie } from "std/http/server"
get("/", fn(req) {
    let page = with_cookie(text("ready"), "login_csrf", "one")
    return with_cookie(page, "login_flow", "two")
})
listen(0)
"#;
    let plan = format!(
        r#"{ONE}      → header "Set-Cookie" contains "login_csrf="
      → header "set-cookie" contains "login_flow="
"#
    );
    let data = report(fixture(app, &plan, &["--json"]), true);
    assert_eq!(data["passed_assertions"], 3);
}

#[test]
fn studio_refuses_to_start_an_unisolated_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("app.intent");
    let marker = dir.path().join("started");
    std::fs::write(&suite, ONE).unwrap();
    std::fs::write(
        suite.with_extension("tnt"),
        format!(
            "import {{ write_file }} from \"std/fs\"\nwrite_file({}, \"started\")",
            serde_json::to_string(&marker).unwrap()
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["intent", "studio", "--no-open"])
        .arg(suite)
        .bounded_output();
    assert!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("ntnt intent check"),
        "{output:?}"
    );
    assert!(!marker.exists());
}
#[test]
fn both_table_spellings_end_the_plan() {
    for name in ["Test Cases", "Test Data"] {
        let text = format!("{ONE}{name}: Inputs\nid: rows\n| name |\n|------|\n| test |\n");
        let parsed = ntnt::intent::IntentFile::parse_content(&text, "table.intent".into()).unwrap();
        assert!(parsed.has_journeys());
        assert_eq!(parsed.test_data.len(), 1);
        assert_eq!(parsed.test_data[0].rows.len(), 1);
    }
}
#[test]
fn mixed_suite_cancels_a_running_native_case() {
    use ntnt::intent::{self, journey::Fixture, IntentFile};
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("case.intent");
    let app = dir.path().join("case.tnt");
    let gate = dir.path().join("entered");
    std::fs::write(
        &app,
        r#"import {text} from "std/http/server"
get("/",fn(req){return text("ok")})
listen(0)"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("helper.tnt"),
        format!(
            r#"import {{ write_file }} from "std/fs"
import {{ sleep_ms }} from "std/concurrent"
fn wait_here() {{
    write_file({}, "entered")
    while true {{ sleep_ms(1000) }}
}}"#,
            serde_json::to_string(&gate).unwrap()
        ),
    )
    .unwrap();
    let text=format!("## Glossary\n\n| Term | Means |\n|------|-------|\n| checking cancel | call: wait_here(), source: helper.tnt |\n\n{ONE} Scenario: Waiting\n  When checking cancel\n  → native assertions pass\n");
    let parsed = IntentFile::parse_content(&text, suite.to_str().unwrap().into()).unwrap();
    let fixture = Fixture {
        executable: env!("CARGO_BIN_EXE_ntnt").into(),
        app: Some(app),
        interrupted: Box::new(move || gate.exists()),
    };
    let results =
        intent::run_selected_tests(&parsed, 0, &[], Some(&fixture.executable), Some(&fixture));
    assert!(results.interrupted && !results.passed());
    assert_eq!(results.features[0].scenarios[0].status, "pass");
    assert_eq!(results.native_failures[0].observation.kind, "interrupted");
}

#[test]
fn journey_files_never_launch_the_ordinary_http_app() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("mixed.intent");
    let marker = dir.path().join("started");
    let glossary =
        "## Glossary\n\n| Term | Means |\n|------|-------|\n| checking health | GET /health |\n\n";
    let ordinary = "  Scenario: Health\n    When checking health\n    → status: 200\n";
    std::fs::write(&suite, format!("{glossary}{ONE}{ordinary}")).unwrap();
    std::fs::write(
        suite.with_extension("tnt"),
        format!(
            r#"import {{ write_file }} from "std/fs"
import {{ get_env }} from "std/env"
import {{ text }} from "std/http/server"
write_file({}, "started")
assert(unwrap(get_env("NTNT_JOURNEY_DB")) != "not-an-owned-database")
get("/", fn(req) {{return text("ok")}})
listen(0)"#,
            serde_json::to_string(&marker).unwrap()
        ),
    )
    .unwrap();
    for args in [&["--json"][..], &["--json", "--case", "Health"]] {
        let output = invoke(&suite, args);
        assert!(!marker.exists(), "the paired app started before refusal");
        let data = report(output, false);
        assert_eq!(data["total_assertions"], 0);
        assert!(data["selection_error"]
            .as_str()
            .unwrap()
            .contains("separate"));
    }
    let lint = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["intent", "lint", "--json"])
        .arg(&suite)
        .bounded_output();
    assert!(!lint.status.success());
    let diagnostics: Value = serde_json::from_slice(&lint.stdout).unwrap();
    assert_eq!(diagnostics["errors"][0]["kind"], "mixed_http_journey");
    assert!(!marker.exists());
    for suffix in [
        "  test:\n    - request: GET /health\n      assert:\n        - status: 200\n".to_owned(),
        format!("Component: Service\n{ordinary}"),
    ] {
        std::fs::write(&suite, format!("{glossary}{ONE}{suffix}")).unwrap();
        let output = invoke(&suite, &[]);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("separate"),
            "{output:?}"
        );
        assert!(!marker.exists());
    }
    let data = report(invoke(&suite, &["--json", "--case", "Ready"]), true);
    assert_eq!(data["passed_assertions"], 1);
    assert!(marker.exists());
}

#[test]
fn trailing_glossary_resolves_a_native_case_after_a_journey() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("mixed.intent");
    std::fs::write(
        &suite,
        format!(
            r#"{ONE}
## Glossary

| Term | Means |
|------|-------|
| checking a helper | call: value(), source: helper.tnt |

Feature: Native
  Scenario: Helper
    When checking a helper
    → result is 7
"#
        ),
    )
    .unwrap();
    std::fs::write(
        suite.with_extension("tnt"),
        r#"import {text} from "std/http/server"
get("/",fn(req){ return text("ready") })
listen(0)"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("helper.tnt"), "fn value() { return 7 }").unwrap();
    let data = report(invoke(&suite, &["--json"]), true);
    assert_eq!(data["summary"]["passing_scenarios"], 2);
    assert_eq!(data["passed_assertions"], 2);
    let lint = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["intent", "lint", "--json"])
        .arg(&suite)
        .bounded_output();
    assert!(lint.status.success(), "{lint:?}");
    let diagnostics: Value = serde_json::from_slice(&lint.stdout).unwrap();
    assert_eq!(diagnostics["terms_checked"], 1);
    assert_eq!(diagnostics["scenarios_checked"], 2);
}

#[test]
fn glossary_cannot_silently_discard_the_rest_of_a_journey() {
    let table = "## Glossary\n| Term | Means |\n|------|-------|\n| ready | status: 200 |\n";
    for leftover in [
        "GET /missing\n → status 200",
        "POST /write",
        "→ status 401",
        "-> status 403",
        "field password = \"PRIVATE_value\"",
        "capture token from json /token",
    ] {
        let suite = format!("{ONE}{table}{leftover}\n");
        let parsed = ntnt::intent::IntentFile::parse_content(&suite, "mixed.intent".into());
        let error = parsed.expect_err("request or assertion lost after a glossary");
        assert!(error.to_string().contains("Journey:"));
        assert!(!error.to_string().contains("PRIVATE_value"));
    }
}

#[test]
fn technical_binding_names_can_start_with_journey_keywords() {
    use ntnt::intent::IntentFile;
    for name in [
        "capture succeeds",
        "field validates",
        "GET health",
        "POST message",
    ] {
        let content = format!(
            r#"## Glossary
| Term | Means |
|------|-------|
| {name} | status: 200 |

{ONE}## Glossary [Technical Bindings]
{name}:
  action: GET /health
"#
        );
        let parsed = IntentFile::parse_content(&content, "bindings.intent".into()).unwrap();
        let term = parsed.glossary.as_ref().unwrap().get(name).unwrap();
        assert_eq!(
            term.binding.as_ref().unwrap().action.as_deref(),
            Some("GET /health")
        );
        let stray = format!("{content}GET /missing\n→ status 200\n");
        assert!(IntentFile::parse_content(&stray, "bindings.intent".into()).is_err());
    }
}
