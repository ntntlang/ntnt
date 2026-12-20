use std::fs;
use std::process::Command;
#[cfg(unix)]
use std::time::Instant;
#[path = "support/process_gate.rs"]
mod process_gate;
use process_gate::Gate;

#[cfg(unix)]
#[path = "support/system_fixture.rs"]
mod system_fixture;

/// A private directory with an unpredictable name, removed on drop. Fixture
/// files inside it cannot be planted or replaced by another local user.
fn private_fixture_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("create private fixture directory")
}

fn run_ntnt(code: &str, allowlist: &str) -> (String, String, i32) {
    let directory = private_fixture_dir("ntnt-process-language-");
    let source = directory.path().join("main.tnt");
    fs::write(&source, code).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .arg("run")
        .arg(&source)
        .env("NTNT_PROCESS_ENABLE", "1")
        .env("NTNT_PROCESS_ALLOW", allowlist)
        .output()
        .expect("run NTNT process fixture");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

fn program_literal(path: &str) -> String {
    serde_json::to_string(path).unwrap()
}

#[test]
fn process_run_and_lifecycle_work_through_language_api() {
    let fixture = std::env::current_exe().unwrap();
    let fixture_text = fixture.to_string_lossy();
    let program = program_literal(&fixture_text);
    let gate = Gate::new();
    let root = program_literal(gate.path());
    let code = format!(
        r#"
import {{ run, start, try_wait, wait, terminate }} from "std/process"

match run({program}, ["--exact", "process_fixture_print_args", "--ignored", "--nocapture", "--", "semi;colon", "$(literal)"]) {{
    Ok(result) => {{
        print(result["success"])
        print(result["stdout"])
    }},
    Err(error) => print("run-error:" + error)
}}

match start({program}, ["--exact", "process_fixture_hold_lock", "--ignored", "--nocapture", "--", {root}], map {{
    "stdout": map {{ "mode": "capture" }},
    "stderr": map {{ "mode": "capture" }},
    "termination_grace_ms": 20
}}) {{
    Ok(child) => {{
        let ready = unwrap(run({program}, ["--exact", "process_fixture_ready", "--ignored", "--nocapture", "--", {root}]))
        assert(ready["success"])
        match try_wait(child) {{
            Ok(None) => print("pending"),
            Ok(Some(_)) => print("finished-early"),
            Err(error) => print("try-error:" + error)
        }}
        match terminate(child) {{
            Ok(value) => print(value),
            Err(error) => print("terminate-error:" + error)
        }}
        match wait(child) {{
            Ok(result) => print(result["success"]),
            Err(error) => print("wait-error:" + error)
        }}
    }},
    Err(error) => print("start-error:" + error)
}}
"#
    );

    let (stdout, stderr, exit) = run_ntnt(&code, &fixture_text);
    assert_eq!(exit, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("semi;colon"), "stdout={stdout}");
    assert!(stdout.contains("$(literal)"), "stdout={stdout}");
    assert!(
        stdout
            .lines()
            .collect::<Vec<_>>()
            .windows(3)
            .any(|lines| lines == ["pending", "true", "false"]),
        "stdout={stdout}"
    );
    process_gate::wait_exit(
        &fs::File::open(std::path::Path::new(gate.path()).join("live")).unwrap(),
    );
    assert!(!stdout.contains("-error:"), "stdout={stdout}");
}

#[test]
fn process_language_api_rejects_executable_outside_allowlist() {
    let fixture = std::env::current_exe().unwrap();
    let fixture_text = fixture.to_string_lossy();
    let ntnt = program_literal(env!("CARGO_BIN_EXE_ntnt"));
    let code = format!(
        r#"
import {{ run }} from "std/process"
match run({ntnt}, ["--version"]) {{
    Ok(_) => print("unexpected"),
    Err(error) => print(error)
}}
"#
    );
    let (stdout, stderr, exit) = run_ntnt(&code, &fixture_text);
    assert_eq!(exit, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("is not allowed"), "stdout={stdout}");
}

#[cfg(unix)]
#[test]
fn direct_exit_commands_shutdown_started_processes() {
    let fixture = std::env::current_exe().unwrap();
    let fixture_text = fixture.to_string_lossy();
    let program = program_literal(&fixture_text);
    let gate = Gate::new();
    let directory = private_fixture_dir("ntnt-process-direct-exit-");
    let source = directory.path().join("server.tnt");
    let store = directory.path().join("jobs.db");
    // Inspection opens an existing database. Exercise the missing-job exit,
    // not a setup failure before the inspection runs.
    ntnt::stdlib::kv::SQLiteKV::new(store.to_str().unwrap()).unwrap();
    let code = format!(
        r#"
import {{ run, start }} from "std/process"
import {{ configure_queue }} from "std/jobs"

match start({program}, ["--exact", "process_fixture_hold_lock", "--ignored", "--nocapture", "--", {root}], map {{
    "stdout": map {{ "mode": "null" }},
    "stderr": map {{ "mode": "null" }}
}}) {{
    Ok(_) => {{}},
    Err(error) => print(error)
}}
let ready = unwrap(run({program}, ["--exact", "process_fixture_ready", "--ignored", "--nocapture", "--", {root}]))
assert(ready["success"])
configure_queue(map {{ "store": {store} }})
"#,
        root = program_literal(gate.path()),
        store = program_literal(&format!("sqlite:{}", store.to_string_lossy())),
    );
    fs::write(&source, code).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["jobs", "inspect"])
        .arg(&source)
        .arg("definitely-missing")
        .env("NTNT_PROCESS_ENABLE", "1")
        .env("NTNT_PROCESS_ALLOW", &*fixture_text)
        .output()
        .expect("run jobs inspect fixture");

    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("not found"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    process_gate::wait_exit(
        &fs::File::open(std::path::Path::new(gate.path()).join("live")).unwrap(),
    );
}

#[cfg(unix)]
#[test]
fn sigint_shutdowns_started_processes() {
    let gate = Gate::new();
    let fixture = std::env::current_exe().unwrap();
    let program = fixture.to_string_lossy();
    let code = format!(
        r#"
import {{ start }} from "std/process"
import {{ sleep_ms }} from "std/concurrent"
let child = unwrap(start({}, ["--exact", "process_fixture_hold_lock", "--ignored", "--nocapture", "--", {}], map {{
    "stdout": map {{ "mode": "null" }},
    "stderr": map {{ "mode": "null" }}
}}))
print("registered")
while true {{ sleep_ms(1000) }}
"#,
        program_literal(&program),
        program_literal(gate.path())
    );
    let mut run = system_fixture::Fixture::start(
        &code,
        &["run"],
        &[
            ("NTNT_PROCESS_ENABLE", "1"),
            ("NTNT_PROCESS_ALLOW", &program),
        ],
    );
    let deadline = Instant::now() + process_gate::HANG_GUARD;
    while !run.stdout().lines().any(|line| line == "registered") {
        assert!(
            run.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "fixture failed to start: {} {}",
            run.stdout(),
            run.stderr()
        );
        std::thread::yield_now();
    }
    let live = process_gate::ready(gate.path());
    // SAFETY: the CLI is our unreaped child, so its PID cannot be reused.
    assert_eq!(
        unsafe { libc::kill(run.child.id().try_into().unwrap(), libc::SIGINT) },
        0
    );
    assert_eq!(run.wait().code(), Some(130), "{}", run.stderr());
    process_gate::wait_exit(&live);
}

#[test]
#[ignore]
fn process_fixture_hold_lock() {
    process_gate::hold(std::path::Path::new(
        &std::env::args_os().next_back().unwrap(),
    ));
}

#[test]
#[ignore]
fn process_fixture_ready() {
    process_gate::ready(std::path::Path::new(
        &std::env::args_os().next_back().unwrap(),
    ));
}

#[test]
#[ignore]
fn process_fixture_print_args() {
    for argument in std::env::args()
        .skip_while(|argument| argument != "--")
        .skip(1)
    {
        println!("{argument}");
    }
}
