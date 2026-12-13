use super::*;
use crate::interpreter::SecretValue;
use rusqlite::trace::{TraceEvent, TraceEventCodes};

#[tokio::test(start_paused = true)]
async fn sqlite_busy_writer_is_bounded_and_cleanup_allows_retry() {
    exercise_writer_conflict(false).await;
}

#[tokio::test(start_paused = true)]
async fn sqlite_unacknowledged_begin_discards_the_session() {
    exercise_writer_conflict(true).await;
}

async fn exercise_writer_conflict(discard: bool) {
    use std::sync::mpsc;
    const HANG_GUARD: Duration = Duration::from_secs(60);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("writer.sqlite");
    let writer = Connection::open(&path).unwrap();
    let secret = SecretValue::new("TARGET", path.to_str().unwrap().to_owned()).unwrap();
    let reader = Sqlite::connect(&secret, Access::Inspect).await.unwrap();
    let target = json!(reader.identity().await.unwrap());
    drop(reader);
    let connect = || {
        Sqlite::connect(
            &secret,
            Access::Execute {
                target: target.clone(),
                statement_limit: Duration::from_secs(90),
            },
        )
    };
    let db = connect().await.unwrap();
    let (completed, native_result) = mpsc::channel();
    let (release, held) = mpsc::channel();
    {
        let mut state = db.state.lock().unwrap();
        assert_eq!(integer(&state.conn, "PRAGMA busy_timeout").unwrap(), 2_000);
        // SQLite has finished BEGIN but the worker has not returned its result.
        // Keep the writer locked and move only the caller's clock at this boundary.
        state
            .conn
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_PROFILE,
                Some(move |event: TraceEvent<'_>| {
                    if let TraceEvent::Profile(stmt, _) = event {
                        if stmt.sql().trim() == "BEGIN IMMEDIATE" && completed.send(()).is_ok() {
                            let _ = held.recv_timeout(HANG_GUARD);
                        }
                    }
                }),
            )
            .unwrap();
    }
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    {
        let begin = db.begin_migration();
        tokio::pin!(begin);
        tokio::select! {
            biased;
            result = &mut begin => panic!("BEGIN returned before its native boundary: {result:?}"),
            () = std::future::ready(()) => {}
        }
        native_result
            .recv_timeout(HANG_GUARD)
            .expect("no native BEGIN result");
        let advance = if discard {
            IO_TIMEOUT + DISCARD_GRACE
        } else {
            BUSY_TIMEOUT
        };
        tokio::time::advance(advance + Duration::from_secs(1)).await;
        let observed = tokio::select! {
            biased;
            result = &mut begin => Some(result),
            () = std::future::ready(()) => None,
        };
        release.send(()).unwrap();
        if discard {
            let error = observed
                .expect("stalled BEGIN should time out")
                .unwrap_err();
            assert_eq!(error.code, "DB_TIMEOUT", "{error:?}");
            assert!(error.message.contains("session discarded"), "{error:?}");
        } else {
            assert!(observed.is_none(), "premature discard: {observed:?}");
            let error = begin.await.unwrap_err();
            assert_eq!(error.code, "DB_BUSY", "{error:?}");
            assert!(error.message.contains("SQLITE_BUSY"), "{error:?}");
        }
    }
    // Wait for the native worker to leave the connection before inspecting it.
    assert!(db.state.lock().unwrap().conn.is_autocommit());
    if discard {
        assert_eq!(db.begin_migration().await.unwrap_err().code, "DB_CANCELLED");
    }
    drop(db);
    writer.execute_batch("ROLLBACK").unwrap();
    let inspect = || Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        integer(&inspect(), "SELECT count(*) FROM sqlite_schema").unwrap(),
        0
    );
    let retry = connect().await.unwrap();
    retry.begin_migration().await.unwrap();
    let step = migration(
        1,
        "0001_initial.sql",
        "CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (17);",
    );
    let frozen = Instant::now();
    retry
        .execute_with_clock(&step, move || frozen)
        .await
        .unwrap();
    retry
        .record_migration(&step, 1, "app", false)
        .await
        .unwrap();
    retry.commit().await.unwrap();
    let reader = inspect();
    assert_eq!(integer(&reader, "SELECT id FROM t").unwrap(), 17);
    assert_eq!(
        integer(&reader, "SELECT count(*) FROM _ntnt_schema_migrations_v2").unwrap(),
        1
    );
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BudgetCase {
    LegacyExplicit,
    LegacyDefault,
    OperatorDefault,
    OperatorExplicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Between,
    InStatement,
    InForeignKeys,
}

#[tokio::test(start_paused = true)]
async fn budget_between_two_short_statements() {
    exercise(Event::Between, false, BudgetCase::LegacyExplicit).await;
}
#[tokio::test(start_paused = true)]
async fn budget_during_native_foreign_key_check() {
    exercise(Event::InForeignKeys, false, BudgetCase::LegacyExplicit).await;
}
#[tokio::test(start_paused = true)]
async fn budget_during_native_statement() {
    exercise(Event::InStatement, false, BudgetCase::LegacyExplicit).await;
    exercise(Event::InStatement, true, BudgetCase::LegacyExplicit).await;
}

#[tokio::test(start_paused = true)]
async fn default_policy_target_at_native_statement() {
    for case in [BudgetCase::LegacyDefault, BudgetCase::OperatorDefault] {
        exercise(Event::InStatement, false, case).await;
    }
}

#[tokio::test(start_paused = true)]
async fn default_policy_scratch_at_native_foreign_key_check() {
    for case in [BudgetCase::LegacyDefault, BudgetCase::OperatorDefault] {
        exercise(Event::InForeignKeys, true, case).await;
    }
}

#[tokio::test(start_paused = true)]
async fn operator_explicit_budget_includes_scratch_and_target() {
    for replay in [true, false] {
        for event in [Event::Between, Event::InStatement, Event::InForeignKeys] {
            exercise(event, replay, BudgetCase::OperatorExplicit).await;
        }
    }
}

async fn exercise(event: Event, replay: bool, case: BudgetCase) {
    let work = async {
        if matches!(
            case,
            BudgetCase::LegacyDefault | BudgetCase::OperatorDefault
        ) {
            run_case(event, replay, case, true).await;
        }
        run_case(event, replay, case, false).await;
    };
    match case {
        BudgetCase::LegacyExplicit | BudgetCase::LegacyDefault => work.await,
        BudgetCase::OperatorDefault => WorkPolicy::Operator(None).scope(work).await,
        BudgetCase::OperatorExplicit => {
            WorkPolicy::Operator(Some(Duration::from_secs(2)))
                .scope(work)
                .await
        }
    }
}

async fn run_case(event: Event, replay: bool, case: BudgetCase, inside: bool) {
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
    let configured = matches!(
        case,
        BudgetCase::LegacyExplicit | BudgetCase::OperatorExplicit
    );
    let seconds = if replay && case != BudgetCase::OperatorExplicit {
        5
    } else if configured {
        2
    } else {
        90
    };
    let advanced = if inside {
        Duration::from_secs(seconds) - Duration::from_nanos(1)
    } else {
        Duration::from_secs(if configured { seconds } else { 91 })
    };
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
            format!(
                r#"
[databases.app]
engine = "sqlite"
schema = "main"
migrations_dir = "migrations"
[databases.app.targets.test]
connection_secret = "TARGET"
{}
[secrets.TARGET]
"#,
                if configured {
                    "[databases.app.limits]\nstatement_seconds = 2"
                } else {
                    ""
                }
            ),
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
    let at = |elapsed| {
        let seen = seen.clone();
        move || {
            if seen.load(Ordering::Acquire) {
                start + elapsed
            } else {
                start
            }
        }
    };
    let result = db.execute_with_clock(&step, at(advanced)).await;
    assert!(fired.load(Ordering::Acquire));
    let expires = !inside && case != BudgetCase::OperatorDefault;
    assert_eq!(
        began_second.load(Ordering::Acquire),
        !expires || event != Event::Between
    );
    let expected = if event == Event::InStatement { 1025 } else { 2 };
    if expires {
        let d = result.unwrap_err();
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
        assert_eq!(
            d.next_action.contains("legacy plan"),
            replay && case != BudgetCase::OperatorExplicit
        );
        assert_eq!(
            d.next_action.contains("raise `statement_seconds`"),
            !replay || case == BudgetCase::OperatorExplicit
        );
        db.rollback().await.unwrap();
        observe(&dir, replay, 0);
        if replay {
            db.prepare_scratch(&identity).await.unwrap();
            db.execute_with_clock(&seed, move || frozen).await.unwrap();
        } else {
            db.begin_migration().await.unwrap();
        }
        // Same captured script, same SQLite trace, one tick inside the limit.
        fired.store(false, Ordering::Release);
        db.execute_with_clock(
            &step,
            at(Duration::from_secs(seconds) - Duration::from_nanos(1)),
        )
        .await
        .unwrap();
        assert!(fired.load(Ordering::Acquire));
    } else {
        result.unwrap();
    }
    assert_eq!(
        integer(
            &db.state.lock().unwrap().conn,
            "SELECT count(*) FROM main.marker"
        )
        .unwrap(),
        expected
    );
    if replay {
        db.rollback().await.unwrap();
        observe(&dir, true, 0);
    } else {
        db.record_migration(&step, 2, "app", true).await.unwrap();
        db.commit().await.unwrap();
        observe(&dir, false, expected);
    }
    eprintln!(
        "{case:?} {} {event:?} +{advanced:?}: {}",
        if replay { "scratch" } else { "target" },
        if expires {
            "DB_STATEMENT_LIMIT; fresh read verified rollback; retry verified"
        } else {
            "completed; fresh read verified"
        }
    );
}

// Pause only after connection setup. Hold a bounded, real contract at its native
// STMT event, so a slow machine cannot move the boundary being tested.
#[tokio::test]
async fn authored_check_uses_operator_work_policy() {
    for (policy, advance, expires) in [
        (WorkPolicy::Legacy, 96, true),
        (WorkPolicy::Operator(None), 96, false),
        (WorkPolicy::Operator(Some(Duration::from_secs(2))), 8, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("check.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE evidence(n INTEGER)")
            .unwrap();
        let secret = SecretValue::new("TARGET", path.to_str().unwrap().to_owned()).unwrap();
        let db = Sqlite::connect(&secret, Access::Inspect).await.unwrap();
        const CHECK: &str = "SELECT count(*) = 0 FROM main.evidence";
        let (entered, executing) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let mut entered = Some(entered);
        db.state
            .lock()
            .unwrap()
            .conn
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |e: TraceEvent<'_>| {
                    if matches!(e, TraceEvent::Stmt(_, sql) if sql == CHECK) {
                        entered.take().unwrap().send(()).unwrap();
                        let _ = held.recv();
                    }
                }),
            )
            .unwrap();
        tokio::time::pause();
        let check = policy.scope(db.check(CHECK));
        tokio::pin!(check);
        tokio::select! {
            result = &mut check => panic!("check returned before native execution: {result:?}"),
            entered = executing => entered.unwrap(),
        }
        tokio::time::advance(Duration::from_secs(advance)).await;
        let observed = tokio::select! {
            biased;
            result = &mut check => Some(result),
            () = std::future::ready(()) => None,
        };
        tokio::time::resume();
        release.send(()).unwrap();
        if expires {
            assert_eq!(
                observed.expect("bounded check").unwrap_err().code,
                "DB_TIMEOUT"
            );
        } else {
            assert!(
                observed.is_none(),
                "unbounded check was discarded: {observed:?}"
            );
            check.await.unwrap();
        }
    }
}

fn observe(dir: &tempfile::TempDir, replay: bool, committed: i64) {
    let reader = |name| {
        Connection::open_with_flags(dir.path().join(name), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
    };
    let target = reader("TARGET");
    if replay {
        for db in [target, reader("SCRATCH")] {
            assert_eq!(
                integer(&db, "SELECT count(*) FROM sqlite_schema").unwrap(),
                0
            );
        }
    } else {
        assert_eq!(
            integer(&target, "SELECT count(*) FROM main.marker").unwrap(),
            committed
        );
        assert_eq!(
            integer(&target, "SELECT count(*) FROM main.c WHERE pid=7").unwrap(),
            1024
        );
        let entries = if committed == 0 { 1 } else { 2 };
        assert_eq!(
            integer(
                &target,
                "SELECT max(position) FROM main._ntnt_schema_migrations_v2"
            )
            .unwrap(),
            entries
        );
        assert_eq!(
            integer(
                &target,
                "SELECT count(*) FROM main._ntnt_schema_migrations_v2"
            )
            .unwrap(),
            entries
        );
    }
}
