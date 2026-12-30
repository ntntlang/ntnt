//! SQLite's untyped columns expose the actual bound value, without a cast on write.
#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;
use std::process::Command;

fn sqlite(body: &str, expected: &[&str]) {
    let app = r#"import { connect, execute, query, query_one } from "std/db/sqlite"
let db = unwrap(connect(":memory:"))
let _create = unwrap(execute(db, "CREATE TABLE sample (n, flag, note)", []))
"#;
    for mode in ["warn", "strict"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.tnt"), format!("{app}{body}")).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .current_dir(dir.path())
            .args(["run", "app.tnt"])
            .env("NTNT_TYPE_MODE", mode)
            .bounded_output();
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {err}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            stdout.lines().collect::<Vec<_>>(),
            expected,
            "{mode}: {err}"
        );
    }
}

#[test]
fn sqlite_binds_the_value_inside_options_and_results() {
    sqlite(
        r#"
let _add = unwrap(execute(db, "INSERT INTO sample VALUES (?, ?, ?)", [Some(Ok(5)), Ok(false), Ok(None)]))
let row = unwrap(query_one(db, "SELECT typeof(n) AS kind, flag, note IS NULL AS missing FROM sample WHERE n = ?", [5]))
print([row["kind"], row["flag"], row["missing"]])
let rows = unwrap(query(db, "SELECT typeof(?) AS kind FROM sample WHERE n = ?", [Ok(2.5), Some(5)]))
print(rows[0]["kind"])
"#,
        &["[integer, 0, 1]", "real"],
    );
}

#[test]
fn sqlite_rejects_bad_parameters_before_the_statement_runs() {
    sqlite(
        r#"
for bad in [Some(Err("unavailable")), [Err("nested")], map { "x": Err("nested") }, db] {
    let result = execute(db, "INSERT INTO sample VALUES (1, ?, ?)", [true, bad])
    match result { Ok(_) => print("wrote row"), Err(e) => print(e) }
}
let row = unwrap(query_one(db, "SELECT count(*) AS n FROM sample", []))
print(row["n"])
"#,
        &[
            "Parameter 2 is an Err; handle it before the query",
            "Parameter 2 cannot bind Array to SQLite",
            "Parameter 2 cannot bind Map to SQLite",
            "Parameter 2 cannot bind Map to SQLite",
            "0",
        ],
    );
}
