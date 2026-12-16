//! `ntnt jobs status` through the real binary on a persistent SQLite store.
//! Due work, lag and expired claims are reported without changing any job.
use std::path::{Path, PathBuf};
use std::process::Command;

/// Stored in a job payload; the status output must never contain it.
const CANARY: &str = "payload-canary-7f3a";

struct Store {
    _dir: tempfile::TempDir,
    app: PathBuf,
    db: PathBuf,
}

fn store() -> Store {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app.tnt");
    let db = dir.path().join("jobs.db");
    let path = serde_json::to_string(db.to_str().unwrap()).unwrap();
    let source = format!(
        r#"import {{ configure_queue }} from "std/jobs"
unwrap(configure_queue(map {{ "store": {path} }}))
job Noop on default {{
    perform() {{ 1 }}
}}
"#
    );
    std::fs::write(&app, source).unwrap();
    Store { _dir: dir, app, db }
}

fn status(app: &Path) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .current_dir(app.parent().unwrap())
        .env_remove("NTNT_STRICT")
        .env("NO_COLOR", "1")
        .args(["jobs", "status"])
        .arg(app)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(!stdout.contains(CANARY), "{stdout}");
    assert!(!stderr.contains(CANARY), "{stderr}");
    stdout.lines().map(str::to_owned).collect()
}

type Row = (String, String, String, Option<i64>);

fn rows(db: &Path) -> Vec<Row> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut rows = conn
        .prepare("SELECT key, value, type, expires_at FROM _kv ORDER BY key")
        .unwrap();
    rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn put(db: &Path, key: &str, value: &str, kind: &str) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO _kv (key, value, type) VALUES (?1, ?2, ?3)",
            [key, value, kind],
        )
        .unwrap();
}

fn job(db: &Path, id: &str, fields: serde_json::Value) {
    let mut data = serde_json::json!({
        "id": id,
        "type": "Noop",
        "queue": "default",
        "attempts": 0,
        "created_at": "00000000000000000001",
        "payload": { "token": CANARY },
    });
    data.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    put(db, &format!("jobs:data:{id}"), &data.to_string(), "map");
}

/// A worker's lease and its due-index entry, as the runtime stores them.
fn lease(db: &Path, id: &str, token: &str, phase: &str, deadline_ms: i64) {
    let lease = serde_json::json!({
        "owner": "worker",
        "token": token,
        "phase": phase,
        "deadline_ms": deadline_ms,
        "pending_key": format!("jobs:pending:50:00000000000000000002:{id}"),
        "ready_status": "pending",
    });
    put(db, &format!("jobs:lease:{id}"), &lease.to_string(), "map");
    let member = format!("jobs:lease_due:{deadline_ms:020}:{id}:{token}");
    put(db, &member, id, "string");
}

fn owned(token: &str, status: &str) -> serde_json::Value {
    serde_json::json!({
        "status": status,
        "claim_token": token,
        "worker_id": "worker",
        "pending_key": "jobs:pending:50:00000000000000000002:owned",
    })
}

fn section(lines: &[String], title: &str) -> Vec<String> {
    let start = lines
        .iter()
        .position(|line| line == title)
        .unwrap_or_else(|| panic!("no {title} section in {lines:#?}"));
    lines[start + 2..]
        .iter()
        .take_while(|line| !line.is_empty())
        .cloned()
        .collect()
}

/// "Oldest due: 20437d 5h since eligible" for a job eligible in 1970.
fn assert_days_and_hours(line: &str, prefix: &str) {
    let wait = line
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(" since eligible"))
        .unwrap_or_else(|| panic!("unexpected wait line: {line}"));
    let (days, hours) = wait.split_once(' ').unwrap();
    let number = |part: &str, unit: char| {
        part.strip_suffix(unit)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    assert!(number(days, 'd') && number(hours, 'h'), "{line}");
}

#[test]
fn status_reports_due_work_lag_and_expired_claims_without_changes() {
    let store = store();
    // An empty store: the first run also creates it.
    let empty = status(&store.app);
    assert_eq!(
        section(&empty, "Job Queue Status").last().unwrap(),
        "  Total:      0"
    );
    assert_eq!(
        section(&empty, "Due Work"),
        [
            "  Due now:    0",
            "  Oldest due: none",
            "  Recovery:   0 expired claims awaiting recovery",
        ]
    );

    // Eligible since 1970, created at the same time.
    let ready = "jobs:pending:50:00000000000000000001:due";
    job(
        &store.db,
        "due",
        serde_json::json!({ "status": "pending", "pending_key": ready }),
    );
    put(&store.db, ready, "due", "string");
    // Scheduled far in the future.
    let future = "99999999999999999999";
    let later = format!("jobs:pending:50:{future}:future");
    job(
        &store.db,
        "future",
        serde_json::json!({ "status": "scheduled", "scheduled_at": future, "pending_key": later }),
    );
    put(&store.db, &later, "future", "string");
    // A dead worker's claim and execution, both expired in 1970 and not yet
    // recovered, and an execution whose lease runs until 2100.
    job(&store.db, "claimed", owned("token-a", "claimed"));
    lease(&store.db, "claimed", "token-a", "claimed", 1);
    job(&store.db, "running", owned("token-b", "active"));
    lease(&store.db, "running", "token-b", "executing", 1);
    job(&store.db, "live", owned("token-c", "active"));
    lease(&store.db, "live", "token-c", "executing", 4_102_444_800_000);

    let before = rows(&store.db);
    let output = status(&store.app);
    assert_eq!(rows(&store.db), before, "jobs status changed the store");
    assert_eq!(
        section(&output, "Job Queue Status"),
        [
            "  Pending:    1",
            "  Scheduled:  1",
            "  Claimed:    1",
            "  Active:     2",
            "  Unknown:    0 (needs reconciliation)",
            "  Completed:  0",
            "  Retrying:   0",
            "  Dead:       0",
            "  Cancelled:  0",
            "  Expired:    0",
            "  ────────────────",
            "  Total:      5",
        ]
    );
    let due = section(&output, "Due Work");
    assert_eq!(due.len(), 3, "{due:#?}");
    assert_eq!(due[0], "  Due now:    1");
    assert_days_and_hours(&due[1], "  Oldest due: ");
    assert_eq!(
        due[2],
        "  Recovery:   2 expired claims awaiting recovery \
         (1 unstarted, 1 will need reconciliation)"
    );

    // Unreadable records and lease entries turn counts into lower bounds.
    put(&store.db, "jobs:data:corrupt", "{", "map");
    put(
        &store.db,
        &format!("jobs:lease_due:{:020}:broken:token", 1),
        "broken",
        "string",
    );
    put(&store.db, "jobs:lease:broken", "not a lease", "string");
    let before = rows(&store.db);
    let output = status(&store.app);
    assert_eq!(rows(&store.db), before, "jobs status changed the store");
    let counts = section(&output, "Job Queue Status");
    assert_eq!(
        counts[counts.len() - 2..],
        ["  Total:      6", "  Unreadable: 1 (in total only)"]
    );
    let due = section(&output, "Due Work");
    assert_eq!(
        due[0],
        "  Due now:    at least 1 (1 job record could not be classified)"
    );
    assert_days_and_hours(&due[1], "  Oldest due: at least ");
    assert_eq!(
        due[2],
        "  Recovery:   at least 2 expired claims awaiting recovery \
         (1 unstarted, 1 will need reconciliation; 1 lease entry unreadable)"
    );
}
