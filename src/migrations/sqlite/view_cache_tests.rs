use super::{Access, Sqlite};
use crate::interpreter::SecretValue;
use rusqlite::Connection;
use serde_json::json;

async fn fixture() -> (tempfile::TempDir, Connection, Sqlite) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("views.sqlite");
    let writer = Connection::open(&path).unwrap();
    let secret = SecretValue::new("FIXTURE", path.to_str().unwrap().to_owned()).unwrap();
    let inspect = Sqlite::connect(&secret, Access::Inspect).await.unwrap();
    (dir, writer, inspect)
}

#[tokio::test]
async fn view_chain_retains_linear_read_edges() {
    let (_dir, writer, inspect) = fixture().await;
    writer.execute_batch("CREATE TABLE v0(x INTEGER)").unwrap();
    let mut sizes = Vec::new();
    for i in 1..=32 {
        writer
            .execute_batch(&format!("CREATE VIEW v{i} AS SELECT x FROM v{}", i - 1))
            .unwrap();
        assert!(inspect.coverage().await.unwrap().is_empty());
        if [8, 16, 32].contains(&i) {
            sizes.push((i, inspect.state.lock().unwrap().cache.retained_read_edges()));
        }
    }
    for &(n, (forward, reverse)) in &sizes {
        // One direct source per view, plus at most one entry for itself per group.
        assert!(forward <= 2 * n + 1 && reverse <= 2 * n + 1, "{sizes:?}");
    }
}

#[tokio::test]
async fn view_dependents_match_fresh_inspection_after_a_base_change() {
    let (_dir, writer, inspect) = fixture().await;
    writer
        .execute_batch(
            "CREATE TABLE base(x INTEGER); CREATE VIEW middle AS SELECT x FROM base;
        CREATE VIEW lhs AS SELECT x FROM middle; CREATE VIEW rhs AS SELECT x FROM middle;
        CREATE VIEW tip AS SELECT x FROM lhs UNION ALL SELECT x FROM rhs;
        CREATE VIEW top AS SELECT x FROM tip;
        CREATE VIEW independent AS SELECT 1 AS x;
        CREATE TABLE consumer(y INTEGER);
        CREATE TRIGGER observe_top AFTER INSERT ON consumer BEGIN SELECT x FROM top; END;",
        )
        .unwrap();
    assert!(inspect.coverage().await.unwrap().is_empty());
    let previous = inspect.stats().await.unwrap();
    writer.execute_batch("DROP TABLE base").unwrap();
    let cached = inspect.catalog().await.unwrap();
    assert_eq!(json!(cached), json!(inspect.fresh_catalog().await.unwrap()));
    assert_eq!(
        cached.uncovered,
        [
            "table:\"consumer\"",
            "view:\"lhs\"",
            "view:\"middle\"",
            "view:\"rhs\"",
            "view:\"tip\"",
            "view:\"top\""
        ]
    );
    // Five view programs and six programs for the table with the trigger.
    // The independent view was not recompiled.
    assert_eq!(
        inspect.stats().await.unwrap().programs_compiled - previous.programs_compiled,
        11
    );
    writer
        .execute_batch("CREATE TABLE base(x INTEGER)")
        .unwrap();
    let repaired = inspect.catalog().await.unwrap();
    assert!(repaired.uncovered.is_empty());
    assert_eq!(
        json!(repaired),
        json!(inspect.fresh_catalog().await.unwrap())
    );
}
