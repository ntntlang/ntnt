use super::*;
use crate::interpreter::SecretValue;
use rusqlite::trace::{TraceEvent, TraceEventCodes};

fn migration(id: u64, name: &str, sql: &str) -> Migration {
    Migration {
        id,
        name: name.into(),
        sql: sql.into(),
        checksum: super::super::inventory::migration_checksum(name, sql.as_bytes(), None),
        metadata: None,
        intent_ids: Default::default(),
        requires: Default::default(),
        ensures: Default::default(),
        sqlite_rebuild: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Between,
    InStatement,
    InForeignKeys,
}

#[tokio::test(start_paused = true)]
async fn budget_between_two_short_statements() {
    exercise(Event::Between, false).await;
}
#[tokio::test(start_paused = true)]
async fn budget_during_native_foreign_key_check() {
    exercise(Event::InForeignKeys, false).await;
}
#[tokio::test(start_paused = true)]
async fn budget_during_native_statement() {
    exercise(Event::InStatement, false).await;
    exercise(Event::InStatement, true).await;
}

async fn exercise(event: Event, replay: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().canonicalize().unwrap().join(name);
    let file = |name: &str| {
        let path = path(name);
        std::fs::File::create_new(&path).unwrap();
        SecretValue::new(name, path.to_str().unwrap().to_owned()).unwrap()
    };
    let target = file("TARGET");
    let scratch = file("SCRATCH");
    let identity = Sqlite::connect(&target, Access::Inspect)
        .await
        .unwrap()
        .identity()
        .await
        .unwrap();
    let bound = serde_json::to_value(&identity).unwrap();
    let seconds = if replay { 5 } else { 2 };
    let db = if replay {
        let db = Sqlite::connect(&scratch, Access::Scratch(bound))
            .await
            .unwrap();
        db.prepare_scratch(&identity).await.unwrap();
        db
    } else {
        // Use migrate's manifest-to-session path; only the file secret is
        // supplied directly so concurrent tests need no process-wide env.
        std::fs::create_dir(path("migrations")).unwrap();
        let manifest = path("ntnt.toml");
        std::fs::write(
            &manifest,
            r#"
[databases.app]
engine = "sqlite"
schema = "main"
migrations_dir = "migrations"
[databases.app.targets.test]
connection_secret = "TARGET"
[databases.app.limits]
statement_seconds = 2
[secrets.TARGET]
"#,
        )
        .unwrap();
        let inputs =
            super::super::inventory::CapturedInputs::load(&manifest, "test", None).unwrap();
        let saved = json!({"plan":{"binding":{"target":bound}}});
        let super::super::adapter::Adapter::Sqlite(db) =
            super::super::execution::connect_target(&inputs, &saved, &target)
                .await
                .unwrap()
        else {
            panic!("expected SQLite target");
        };
        db.begin_migration().await.unwrap();
        db
    };
    let seed = migration(1, "0001_seed.sql", "CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(pid INTEGER REFERENCES p(id)); CREATE TABLE marker(n INTEGER); INSERT INTO p VALUES (7); WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1024) INSERT INTO c SELECT 7 FROM n;");
    let frozen = Instant::now();
    db.execute_with_clock(&seed, move || frozen).await.unwrap();
    if !replay {
        db.record_migration(&seed, 1, "app", false).await.unwrap();
        db.commit().await.unwrap();
        db.begin_migration().await.unwrap();
    }
    const FIRST: &str = "INSERT INTO marker VALUES (11);";
    let second = if event == Event::InStatement {
        "INSERT INTO marker SELECT pid FROM main.c;"
    } else {
        "INSERT INTO marker VALUES (22);"
    };
    let step = migration(2, "0002_append.sql", &format!("{FIRST} {second}"));
    let fired = Arc::new(AtomicBool::new(false));
    let began_second = Arc::new(AtomicBool::new(false));
    let (expire, second_seen) = (fired.clone(), began_second.clone());
    db.state
        .lock()
        .unwrap()
        .conn
        .trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT | TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(move |e: TraceEvent<'_>| {
                let at_event = match e {
                    TraceEvent::Stmt(_, sql) if sql.trim() == second => {
                        second_seen.store(true, Ordering::Release);
                        event == Event::InStatement
                    }
                    TraceEvent::Stmt(_, sql) => {
                        event == Event::InForeignKeys && sql == "PRAGMA main.foreign_key_check"
                    }
                    TraceEvent::Profile(stmt, _) => {
                        event == Event::Between && stmt.sql().trim() == FIRST
                    }
                    _ => false,
                };
                if at_event {
                    expire.store(true, Ordering::Release);
                }
            }),
        )
        .unwrap();
    // Only SQLite's trace event moves this clock. No elapsed time or VM speed
    // determines which statement runs or whether the budget is exhausted.
    let start = Instant::now();
    let seen = fired.clone();
    let d = db
        .execute_with_clock(&step, move || {
            if seen.load(Ordering::Acquire) {
                start + Duration::from_secs(seconds)
            } else {
                start
            }
        })
        .await
        .unwrap_err();
    assert!(fired.load(Ordering::Acquire));
    assert_eq!(
        began_second.load(Ordering::Acquire),
        event != Event::Between
    );
    assert_eq!(d.code, "DB_STATEMENT_LIMIT", "{d:?}");
    assert_eq!(d.source.as_deref(), Some("0002_append.sql"));
    let phase = match event {
        Event::Between => "after statement 1",
        Event::InStatement => "during statement 2",
        Event::InForeignKeys => "foreign-key check",
    };
    assert!(
        d.message.contains("migration") && d.message.contains(phase),
        "{d:?}"
    );
    assert!(d.message.contains(&format!("{seconds}-second")), "{d:?}");
    assert!(d.next_action.contains("migration"));
    assert_eq!(d.next_action.contains("raise `statement_seconds`"), !replay);
    db.rollback().await.unwrap();
    if !replay {
        db.begin_migration().await.unwrap();
        fired.store(false, Ordering::Release);
        let seen = fired.clone();
        db.execute_with_clock(&step, move || {
            if seen.load(Ordering::Acquire) {
                start + Duration::from_secs(seconds) - Duration::from_nanos(1)
            } else {
                start
            }
        })
        .await
        .unwrap();
        assert!(fired.load(Ordering::Acquire));
        let expected = if event == Event::InStatement { 1025 } else { 2 };
        assert_eq!(
            integer(
                &db.state.lock().unwrap().conn,
                "SELECT count(*) FROM main.marker"
            )
            .unwrap(),
            expected
        );
        db.rollback().await.unwrap();
    }
    let observe =
        Connection::open_with_flags(path("TARGET"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    if replay {
        assert_eq!(
            integer(&observe, "SELECT count(*) FROM sqlite_schema").unwrap(),
            0
        );
        let scratch =
            Connection::open_with_flags(path("SCRATCH"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(
            integer(&scratch, "SELECT count(*) FROM sqlite_schema").unwrap(),
            0
        );
    } else {
        assert_eq!(
            integer(&observe, "SELECT count(*) FROM main.marker").unwrap(),
            0
        );
        assert_eq!(
            integer(&observe, "SELECT count(*) FROM main.c WHERE pid=7").unwrap(),
            1024
        );
        assert_eq!(
            integer(
                &observe,
                "SELECT position FROM main._ntnt_schema_migrations_v2"
            )
            .unwrap(),
            1
        );
        assert_eq!(
            integer(
                &observe,
                "SELECT count(*) FROM main._ntnt_schema_migrations_v2"
            )
            .unwrap(),
            1
        );
    }
}
