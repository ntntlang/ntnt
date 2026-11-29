#[path = "support/sqlite_fixture.rs"]
mod sqlite_fixture;
use serde_json::Value;
use sqlite_fixture::Fixture;

#[test]
fn progress_uses_stderr_not_the_plan_or_sql_payload() {
    let f = Fixture::new();
    f.sql(
        "0001_initial.sql",
        "CREATE TABLE t(v TEXT DEFAULT 'private-value-123');",
    );
    let output = f
        .process("plan")
        .env("NTNT_DB_PROGRESS", "1")
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["outcome"], "pass", "{report}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|e| e["phase"] == "scratch_replay"
                && e["source"] == "0001_initial.sql"
                && e["completed_migrations"] == 0
                && e["total_migrations"] == 1),
        "missing scratch progress: {stderr}"
    );
    for secret in [
        "private-value-123",
        "CREATE TABLE",
        f.root.path().to_str().unwrap(),
    ] {
        assert!(!stderr.contains(secret));
    }
}

#[test]
fn completed_failure_report_needs_no_synchronous_stderr_write() {
    let f = Fixture::new();
    f.sql("0001_initial.sql", "CREATE TABLE t(id);");
    f.plan("run.json");
    let out = f
        .process("migrate")
        .args(["--plan", "run.json"])
        .env("NTNT_DB_PROGRESS", "1")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["diagnostics"][0]["code"], "DB_APPROVAL_REQUIRED");
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "redundant synchronous stderr diagnostic"
    );
}

#[cfg(unix)]
#[path = "support/operator_process.rs"]
mod operator_process;

// Count the product without materializing it. Scratch with populated seed
// cannot finish this query, while the same plan on an empty seed is cheap.
#[cfg(unix)]
fn product() -> String {
    let from = (0..32)
        .map(|i| format!("seed s{i}"))
        .collect::<Vec<_>>()
        .join(",");
    format!("INSERT INTO counts SELECT count(*) FROM {from};")
}

#[cfg(unix)]
#[test]
fn sigint_target_preserves_committed_prefix_and_exact_approval() {
    let f = Fixture::new();
    f.sql(
        "0001_seed.sql",
        "CREATE TABLE seed(x); CREATE TABLE counts(n);",
    );
    let first = f.plan("first.json");
    assert_eq!(
        f.apply("first.json", first["plan_digest"].as_str())["outcome"],
        "pass"
    );
    f.target()
        .execute_batch("INSERT INTO seed VALUES(1),(2),(3),(4),(5),(6),(7),(8)")
        .unwrap();
    f.sql("0002_prefix.sql", "INSERT INTO counts VALUES(42);");
    f.sql(
        "0003_product.sql",
        &format!("CREATE TABLE intermediate(id); {}", product()),
    );
    f.sql("0004_suffix.sql", "CREATE TABLE suffix(id);");
    let plan = f.plan("run.json");
    let approval = plan["plan_digest"].as_str().unwrap();
    let mut child = operator_process::Run::start(
        f.process("migrate")
            .args(["--plan", "run.json"])
            .env("DB_APPROVAL", approval),
    );
    child.until(|e| e["source"] == "0003_product.sql" && e["statement"] == 2);
    child.interrupt();
    let report = child.cancelled();
    assert_eq!(report["reconciliation"]["outcome"], "pass", "{report}");
    assert_eq!(report["progress"][1]["state"], "committed");
    assert_eq!(report["progress"][2]["reconciled"], true);
    assert_eq!(report["progress"][3]["state"], "not_run");
    let snapshot = || {
        f.target().query_row("SELECT (SELECT count(*) FROM _ntnt_schema_migrations_v2), (SELECT count(*) FROM counts), (SELECT count(*) FROM sqlite_schema WHERE name IN ('intermediate','suffix')), (SELECT count(*) FROM counts WHERE n=42)",[],|r|Ok((r.get::<_, i64>(0)?,r.get::<_, i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?))).unwrap()
    };
    assert_eq!(snapshot(), (2, 1, 0, 1));
    f.target().execute_batch("DELETE FROM seed").unwrap();
    let again = f.apply("run.json", Some(approval));
    assert_eq!(again["outcome"], "pass", "{again}");
    assert_eq!(snapshot(), (4, 2, 2, 1));
}

#[cfg(unix)]
#[test]
fn sigint_scratch_rolls_back_without_touching_target() {
    let f = Fixture::new();
    f.sql("0001_seed.sql", "CREATE TABLE seed(x); INSERT INTO seed VALUES(1),(2),(3),(4),(5),(6),(7),(8); CREATE TABLE counts(n);");
    f.sql("0002_count.sql", &product());
    let mut child = operator_process::Run::start(&mut f.process("plan"));
    child.until(|e| e["phase"] == "scratch_replay" && e["source"] == "0002_count.sql");
    child.interrupt();
    let report = child.cancelled();
    assert_eq!(report["scratch"]["cleanup"], "pass", "{report}");
    for path in [&f.target_path, &f.scratch_path] {
        let c =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
