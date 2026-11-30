use super::{
    db_proxy::{Fault, Proxy},
    operator_process::{Run, HANG_GUARD},
    Fixture,
};
use std::time::Instant;

fn observed<T>(mut inspect: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        if let Some(value) = inspect() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "database did not reach the controlled boundary"
        );
    }
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn sigint_scratch_stops_server_work_and_cleans_committed_replay() {
    let mut f = Fixture::new();
    f.sql("0001_seed.sql", "CREATE TABLE app.seed(id int); INSERT INTO app.seed VALUES (1),(2),(3),(4),(5),(6),(7),(8);");
    let from = (0..32)
        .map(|i| format!("app.seed s{i}"))
        .collect::<Vec<_>>()
        .join(" CROSS JOIN ");
    f.sql(
        "0002_product.sql",
        &format!("CREATE TABLE app.counts AS SELECT count(*) AS n FROM {from};"),
    );
    let mut child = Run::start(&mut f.process("plan"));
    child.until(|e| e["phase"] == "postgres_script" && e["source"] == "0002_product.sql");
    let pid: i32 = observed(|| f.admin.query_opt("SELECT pid FROM pg_stat_activity WHERE datname=$1 AND state='active' AND query LIKE 'CREATE TABLE app.counts%'", &[&f.scratch]).unwrap()).get(0);
    child.interrupt();
    let r = child.cancelled();
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    observed(|| {
        f.admin
            .query_opt(
                "SELECT 1 WHERE NOT EXISTS(SELECT FROM pg_stat_activity WHERE pid=$1)",
                &[&pid],
            )
            .unwrap()
    });
    let mut scratch = postgres::Client::connect(&f.scratch_url, postgres::NoTls).unwrap();
    assert!(scratch
        .query_one(
            "SELECT to_regnamespace('_ntnt_replay') IS NULL AND to_regnamespace('app') IS NULL",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
    assert!(f
        .target()
        .query_one(
            "SELECT to_regnamespace('_ntnt') IS NULL AND to_regclass('app.seed') IS NULL",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
}

#[test]
#[ignore = "requires disposable PostgreSQL and Docker; mandatory CI execution lane"]
fn sigint_before_outside_snapshot_leaves_drift_unknown() {
    let f = Fixture::new();
    f.sql(
        "0001_tables.sql",
        "CREATE TABLE app.t(id int); CREATE TABLE public.audit(id int);",
    );
    super::migrate_all(&f, "initial.json");
    f.sql(
        "0002_idx.sql",
        "CREATE INDEX CONCURRENTLY t_idx ON app.t(id);",
    );

    let cancelled = {
        let scratch = super::native_scratch::NativeScratch::new(&f);
        let mut holder = scratch.observer();
        holder
            .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
            .unwrap();
        let locker: i32 = holder
            .query_one("SELECT pg_backend_pid(), pg_current_snapshot()::text", &[])
            .unwrap()
            .get(0);
        let mut observer = scratch.observer();
        let mut child = Run::start(&mut scratch.process(&f, "plan"));
        // The applied prefix (including public.audit) has been replayed. The
        // pending build cannot finish, or start the second target read, until
        // this old snapshot ends.
        observed(|| {
            observer.query_opt(
                "SELECT 1 FROM pg_stat_progress_create_index WHERE index_relid=to_regclass('app.t_idx')
                 AND phase='waiting for old snapshots' AND current_locker_pid=$1::int4",
                &[&locker],
            ).unwrap()
        });
        child.interrupt();
        child.cancelled()
    };
    let outside = "public.relation:audit";
    assert_eq!(
        cancelled["drift"]["outcome"], "unknown",
        "{}",
        cancelled["drift"]
    );
    assert_eq!(cancelled["drift"]["differences"], serde_json::json!([]));
    assert_eq!(cancelled["outcome"], "unknown");
    assert_eq!(
        super::native_scratch::diagnostic_codes(&cancelled),
        ["DB_CANCELLED"]
    );
    assert_eq!(cancelled["history"]["covered_count"], 1);
    assert!(cancelled["catalog"]["objects"].get("relation:t").is_some());
    assert!(cancelled["target"].get("outside_objects").is_none());
    assert_eq!(cancelled["scratch"]["cleanup"], "external");
    assert_eq!(cancelled["plan"]["classification"], "blocked");
    assert!(cancelled["plan"]["execution"]["prefix_fingerprints"][1].is_string());
    assert_eq!(
        cancelled["plan"]["execution"]["outside_objects"],
        serde_json::json!([outside])
    );

    // Same history, no interrupt: the expanded snapshot finds the table.
    let complete = f.isolated_command("plan", &[]);
    assert_eq!(complete["outcome"], "pass", "{}", complete["diagnostics"]);
    assert_eq!(complete["drift"]["outcome"], "pass");
    assert!(complete["catalog"]["objects"].get(outside).is_some());
    assert_eq!(super::ledger_rows(&f), 1);
    assert_eq!(super::index_state(&f, "t_idx"), None);

    f.target()
        .batch_execute("ALTER TABLE public.audit ADD COLUMN extra int")
        .unwrap();
    let changed = f.command("verify");
    assert!(super::code(&changed, "DB_DRIFT"));
    assert_eq!(
        changed["drift"]["differences"][0]["object"],
        "public.column:audit.extra"
    );
    assert_eq!(changed["drift"]["differences"][0]["change"], "unexpected");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn sigint_waiting_for_commit_ack_reads_the_committed_prefix() {
    let f = Fixture::new();
    f.sql(
        "0001_initial.sql",
        "CREATE TABLE app.events(id int PRIMARY KEY);",
    );
    f.sql("0002_insert.sql", "INSERT INTO app.events VALUES (17);");
    f.sql("0003_suffix.sql", "INSERT INTO app.events VALUES (18);");
    let plan = f.plan("run.json");
    let proxy = Proxy::new(Fault::HoldCommitAck, 2);
    let approval = plan["plan_digest"].as_str().unwrap();
    let via_proxy = f
        .target_url
        .replace(&std::env::var("NTNT_DB_TEST_HOST").unwrap(), proxy.host());
    let mut child = Run::start(
        f.process("migrate")
            .args(["--plan", "run.json"])
            .env("DB_APPROVAL", approval)
            .env("DB_TARGET", via_proxy),
    );
    child.until(|e| e["phase"] == "commit" && e["source"] == "0002_insert.sql");
    let mut reader = f.target();
    observed(|| {
        (reader
            .query_one("SELECT count(*) FROM app.events", &[])
            .unwrap()
            .get::<_, i64>(0)
            == 1)
            .then_some(())
    });
    child.interrupt();
    let r = child.cancelled();
    assert_eq!(r["progress"][1]["state"], "committed", "{r}");
    assert_eq!(r["progress"][1]["reconciled"], true);
    assert_eq!(r["progress"][2]["state"], "not_run");
    assert_eq!(super::ledger_rows(&f), 2);
    let again = f.apply("run.json", Some(approval));
    assert_eq!(again["outcome"], "pass", "{again}");
    assert_eq!(again["progress"][1]["state"], "already_applied");
    assert_eq!(super::ledger_rows(&f), 3);
    assert_eq!(
        f.target()
            .query_one("SELECT count(*) FROM app.events", &[])
            .unwrap()
            .get::<_, i64>(0),
        2
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL and Docker; mandatory CI execution lane"]
fn sigint_native_index_build_leaves_a_reconcilable_attempt() {
    let mut f = Fixture::new();
    f.sql("0001_initial.sql", "CREATE TABLE app.t(id int);");
    let initial = f.plan("initial.json");
    assert_eq!(
        f.apply("initial.json", initial["plan_digest"].as_str())["outcome"],
        "pass"
    );
    f.sql(
        "0002_build.sql",
        "CREATE INDEX CONCURRENTLY t_idx ON app.t(id);",
    );
    let plan = f.isolated_plan("upgrade.json");
    let mut writer = f.target();
    writer
        .batch_execute("BEGIN; INSERT INTO app.t VALUES(3)")
        .unwrap();
    let locker = writer
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get::<_, i32>(0);
    let approval = plan["plan_digest"].as_str().unwrap();
    let mut child = Run::start(
        f.process("migrate")
            .args(["--plan", "upgrade.json"])
            .env("DB_APPROVAL", approval),
    );
    let pid: i32 = observed(|| f.admin.query_opt("SELECT pid FROM pg_stat_progress_create_index WHERE datname=$1 AND current_locker_pid=$2::int4 AND phase='waiting for writers before build'", &[&f.target, &locker]).unwrap()).get(0);
    child.interrupt();
    let r = child.cancelled();
    assert_eq!(r["progress"][1]["state"], "unknown", "{r}");
    observed(|| {
        f.admin
            .query_opt(
                "SELECT 1 WHERE NOT EXISTS(SELECT FROM pg_stat_activity WHERE pid=$1)",
                &[&pid],
            )
            .unwrap()
    });
    assert_eq!(super::attempt_state(&f).as_deref(), Some("running"));
    assert_eq!(super::index_state(&f, "t_idx"), Some(false));
    writer.batch_execute("COMMIT").unwrap();
    let resolved = super::reconcile(&f, &plan);
    assert_eq!(
        resolved["reconciliation"]["resolution"], "rolled_back",
        "{resolved}"
    );
    assert_eq!(super::index_state(&f, "t_idx"), None);
    assert_eq!(super::ledger_rows(&f), 1);
    assert_eq!(f.apply("upgrade.json", Some(approval))["outcome"], "pass");
    assert_eq!(super::index_state(&f, "t_idx"), Some(true));
    assert_eq!(super::ledger_rows(&f), 2);
}
