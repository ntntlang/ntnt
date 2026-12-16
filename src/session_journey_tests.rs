//! Exercise the real Journey child, including login and readback. These cases
//! are about the eight HTTP steps, not how quickly a CLI can start the app.
//! The normal CLI (including --case, JSON and -vv) is exercised separately
//! in tests/intent_journey.rs.
use crate::intent::{journey, IntentFile};
use crate::native_test::write_transport;
use bounded_output::BoundedOutput;
use serde_json::Value;
use std::process::Command;

#[path = "../tests/support/bounded_output.rs"]
mod bounded_output;

const APP: &str = include_str!("../examples/session_journey/server.tnt");
const SUITE: &str = include_str!("../examples/session_journey/server.intent");
const CASE: &str = "Send a message";
static CHILD: std::sync::OnceLock<()> = std::sync::OnceLock::new();

pub(crate) fn in_child() -> bool {
    CHILD.get().is_some()
}

// Re-executing the library test binary keeps the isolated database, actual
// listener acknowledgement and child teardown without a second startup timer.
fn session_child(dir: std::path::PathBuf) {
    CHILD.set(()).unwrap();
    crate::stdlib::capture_host_policy();
    journey::run_child(&dir.join("request.json"), &dir.join("response.json")).unwrap();
    crate::stdlib::shutdown_runtimes();
}

fn exercise(app: &str, suite: &str, pass: bool) -> Value {
    let parsed = IntentFile::parse_content(suite, "server.intent".into()).unwrap();
    let mut matching = parsed
        .features
        .iter()
        .flat_map(|f| &f.scenarios)
        .filter(|s| s.name == CASE);
    let plan = matching.next().unwrap().journey.as_ref().unwrap();
    assert!(matching.next().is_none());
    let dir = tempfile::Builder::new()
        .prefix("ntnt-session-")
        .tempdir()
        .unwrap();
    let root = std::path::absolute(dir.path()).unwrap();
    let cwd = root.join("work");
    std::fs::create_dir(&cwd).unwrap();
    let source = root.join("server.tnt");
    std::fs::write(&source, app).unwrap();
    write_transport(&root.join("request.json"), &(source, plan)).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.env_clear();
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            child.env(key, value);
        }
    }
    let out = child
        .current_dir(cwd)
        .args([
            "--exact",
            "session_journey_tests::example_checks_one_named_journey_and_reads_the_write_back",
            "--nocapture",
        ])
        .env("NTNT_SESSION_TEST_DIR", &root)
        .env("RUST_MIN_STACK", "8388608")
        .env("NTNT_JOURNEY_DB", root.join("fixture.sqlite"))
        .bounded_output();
    assert!(out.status.success(), "{out:?}");
    assert!(root.join("bound").is_file(), "child did not bind");
    let bytes = std::fs::read(root.join("response.json")).unwrap();
    let report: journey::Report = serde_json::from_slice(&bytes).unwrap();
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(report.passed(), pass, "{report:?}");
    let json = std::str::from_utf8(&bytes).unwrap();
    assert!(!json.contains("only-for-this-fixture") && !json.contains("PRIVATE_"));
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn example_checks_one_named_journey_and_reads_the_write_back() {
    if let Some(dir) = std::env::var_os("NTNT_SESSION_TEST_DIR") {
        return session_child(dir.into());
    }
    let data = exercise(APP, SUITE, true);
    let steps = data["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 8);
    assert!(steps.iter().all(|s| s["outcome"] == "pass"), "{data}");
    assert!(
        steps
            .iter()
            .map(|s| s["passed_assertions"].as_u64().unwrap())
            .sum::<u64>()
            >= 13
    );
}

#[test]
fn a_success_response_without_the_insert_fails_at_readback() {
    let broken = APP
        .lines()
        .filter(|line| !line.contains("INSERT INTO messages"))
        .collect::<Vec<_>>()
        .join("\n");
    let data = exercise(&broken, SUITE, false);
    let steps = &data["steps"];
    assert_eq!(steps[4]["status"], 200, "{data}");
    assert_eq!(steps[4]["outcome"], "pass");
    assert_eq!(steps[5]["status"], 404);
    assert_eq!(steps[5]["failure"], "assertion");
    assert_eq!(steps[6]["outcome"], "blocked");
    assert_eq!(steps[7]["outcome"], "blocked");
}

#[test]
fn failed_capture_and_bad_csrf_stop_the_journey() {
    let missing = SUITE.replace("form compose _csrf", "form compose missing");
    let bad = SUITE.replace("field _csrf = $csrf", "field _csrf = \"PRIVATE_bad\"");
    for (suite, ix, why) in [(missing, 2usize, "capture"), (bad, 4, "assertion")] {
        let data = exercise(APP, &suite, false);
        let steps = &data["steps"];
        assert_eq!(steps[ix]["failure"], why, "{data}");
        if ix == 4 {
            assert_eq!(steps[ix]["status"], 403);
        }
        assert_eq!(steps[ix + 1]["outcome"], "blocked");
    }
}
