//! Real PostgreSQL contracts. Ignored locally unless explicitly selected; CI runs all
//! with a dedicated admin URL. Never use production credentials for this fixture.
use postgres::{Client, NoTls};
use serde_json::Value;
use std::process::Command;

#[path = "support/db_fixture.rs"]
mod db_fixture;
use db_fixture::Fixture;

/// Longest a test waits for a spawned `ntnt db` process to block on a
/// test-held lock.
const LOCK_WAIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// `config` bounded at the transport, as every admin session of this file
/// is: connecting, data the server does not acknowledge (tcp_user_timeout)
/// and a peer that stops answering keepalives each give up within about 10
/// seconds, so a probe of a server that stopped answering fails instead of
/// blocking the test.
fn bounded(mut config: postgres::Config) -> postgres::Config {
    let limit = std::time::Duration::from_secs(10);
    config
        .connect_timeout(limit)
        .tcp_user_timeout(limit)
        .keepalives(true)
        .keepalives_idle(std::time::Duration::from_secs(5))
        .keepalives_interval(std::time::Duration::from_secs(1))
        .keepalives_retries(5);
    config
}

/// The fixture's admin connection (`NTNT_DB_TEST_ADMIN`), `bounded`.
fn admin_config() -> postgres::Config {
    bounded(
        std::env::var("NTNT_DB_TEST_ADMIN")
            .expect("explicit disposable PostgreSQL fixture URL required")
            .parse()
            .unwrap(),
    )
}

/// A superuser session on `f`'s scratch database on a thread of its own,
/// for the probes of a hang guard (#458 review): each probe is waited for
/// only until the guard's deadline, so a server that stops answering fails
/// the test with the probe's context instead of blocking it.
struct Probe {
    ask: std::sync::mpsc::Sender<String>,
    answer: std::sync::mpsc::Receiver<Result<bool, String>>,
}

impl Probe {
    fn new(f: &Fixture) -> Self {
        let mut config = admin_config();
        config.dbname(&f.scratch);
        let (ask, questions) = std::sync::mpsc::channel::<String>();
        let (tell, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut c = match config.connect(NoTls) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tell.send(Err(format!("could not connect: {e}")));
                    return;
                }
            };
            for query in questions {
                let _ = tell.send(
                    c.query_one(query.as_str(), &[])
                        .map(|r| r.get::<_, bool>(0))
                        .map_err(|e| e.to_string()),
                );
            }
        });
        Self { ask, answer }
    }

    /// Whether `query` (one boolean) holds, as answered by `deadline`.
    fn holds(&self, query: &str, deadline: std::time::Instant) -> Result<bool, String> {
        if self.ask.send(query.to_owned()).is_err() {
            return Err(match self.answer.try_recv() {
                Ok(Err(e)) => e,
                _ => "the probe's session ended".to_owned(),
            });
        }
        match self
            .answer
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        {
            Ok(answer) => answer.map_err(|e| format!("probe `{query}` failed: {e}")),
            Err(_) => Err(format!(
                "probe `{query}` got no answer within {LOCK_WAIT_DEADLINE:?}"
            )),
        }
    }

    /// Wait until `query` holds; `what` names the wait in a failure.
    fn wait(&self, query: &str, what: &str) {
        let deadline = std::time::Instant::now() + LOCK_WAIT_DEADLINE;
        loop {
            match self.holds(query, deadline) {
                Ok(true) => return,
                Ok(false) => assert!(
                    std::time::Instant::now() < deadline,
                    "{what}: not within {LOCK_WAIT_DEADLINE:?}"
                ),
                Err(e) => panic!("{what}: {e}"),
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn logical_database_and_target_selection_are_bound_into_plans() {
    let f = Fixture::new();
    f.sql("0001_initial.sql", "CREATE TABLE app.t(id INTEGER);");
    let implicit = f.command("plan");
    let explicit = f.command_args("plan", &["--database", "app"]);
    assert_eq!(implicit["outcome"], "pass");
    assert_eq!(implicit["plan_digest"], explicit["plan_digest"]);
    assert_eq!(explicit["database"], "app");
    assert_eq!(explicit["binding"]["database"], "app");
    assert_eq!(explicit["binding"]["target_name"], "test");

    let manifest_path = f.root.path().join("ntnt.toml");
    let mut manifest: toml::Value = std::fs::read_to_string(&manifest_path)
        .unwrap()
        .parse()
        .unwrap();
    let alias = manifest["databases"]["app"].clone();
    manifest["databases"]
        .as_table_mut()
        .unwrap()
        .insert("alias".into(), alias);
    std::fs::write(manifest_path, toml::to_string(&manifest).unwrap()).unwrap();
    let app = f.command_args("plan", &["--database", "app", "--out", "app-plan.json"]);
    let alias = f.command_args("plan", &["--database", "alias"]);
    assert_eq!(app["outcome"], "pass");
    assert_eq!(alias["outcome"], "pass");
    assert_eq!(app["target"]["identity"], alias["target"]["identity"]);
    assert_ne!(app["plan_digest"], alias["plan_digest"]);
    let wrong = f.command_args(
        "verify",
        &["--database", "alias", "--against", "app-plan.json"],
    );
    assert_eq!(wrong["plan_validation"]["outcome"], "fail");
    let matching = f.command_args(
        "verify",
        &["--database", "app", "--against", "app-plan.json"],
    );
    assert_eq!(matching["plan_validation"]["outcome"], "pass");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn multiple_databases_have_independent_connections_migrations_and_scratch() {
    let app = Fixture::new();
    let analytics = Fixture::new();
    app.sql("0001_app.sql", "CREATE TABLE app.accounts(id INTEGER);");
    analytics
        .target()
        .batch_execute("CREATE SCHEMA analytics")
        .unwrap();
    let directory = app.root.path().join("analytics-migrations");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(
        directory.join("0001_analytics.sql"),
        "CREATE TABLE analytics.events(id BIGINT);",
    )
    .unwrap();
    let manifest_path = app.root.path().join("ntnt.toml");
    let mut manifest: toml::Value = std::fs::read_to_string(&manifest_path)
        .unwrap()
        .parse()
        .unwrap();
    let other: toml::Value = std::fs::read_to_string(analytics.root.path().join("ntnt.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let mut definition = other["databases"]["app"].clone();
    definition["schema"] = "analytics".into();
    definition["migrations_dir"] = "analytics-migrations".into();
    definition["targets"]["test"]["connection_secret"] = "ANALYTICS_TARGET".into();
    definition["scratch"]["connection_secret"] = "ANALYTICS_SCRATCH".into();
    manifest["databases"]
        .as_table_mut()
        .unwrap()
        .insert("analytics".into(), definition);
    for secret in ["ANALYTICS_TARGET", "ANALYTICS_SCRATCH"] {
        manifest["secrets"]
            .as_table_mut()
            .unwrap()
            .insert(secret.into(), toml::Value::Table(Default::default()));
    }
    std::fs::write(manifest_path, toml::to_string(&manifest).unwrap()).unwrap();
    let run = |database: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args([
                "db",
                "plan",
                "--database",
                database,
                "--target",
                "test",
                "--json",
            ])
            .env_remove("DB_TARGET")
            .env_remove("DB_SCRATCH")
            .env_remove("ANALYTICS_TARGET")
            .env_remove("ANALYTICS_SCRATCH")
            .env(
                if database == "app" {
                    "DB_TARGET"
                } else {
                    "ANALYTICS_TARGET"
                },
                if database == "app" {
                    &app.target_url
                } else {
                    &analytics.target_url
                },
            )
            .env(
                if database == "app" {
                    "DB_SCRATCH"
                } else {
                    "ANALYTICS_SCRATCH"
                },
                if database == "app" {
                    &app.scratch_url
                } else {
                    &analytics.scratch_url
                },
            )
            .env("NTNT_ENV", "development")
            .env("NTNT_SECRETS_PROVIDER", "env")
            .current_dir(app.root.path())
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{}", report["diagnostics"]);
        report
    };
    let first = run("app");
    let second = run("analytics");
    assert_eq!(first["target"]["identity"]["database"], app.target);
    assert_eq!(second["target"]["identity"]["database"], analytics.target);
    assert_eq!(first["scratch"]["identity"]["database"], app.scratch);
    assert_eq!(second["scratch"]["identity"]["database"], analytics.scratch);
    assert_eq!(first["source"]["migrations"][0]["source"], "0001_app.sql");
    assert_eq!(
        second["source"]["migrations"][0]["source"],
        "0001_analytics.sql"
    );
    assert_eq!(second["target"]["schema"], "analytics");
    assert_ne!(first["plan_digest"], second["plan_digest"]);
    // A damaged unselected history must not be read while planning app.
    std::fs::write(directory.join("0001_analytics.toml"), "unsupported = true").unwrap();
    assert_eq!(run("app")["plan_digest"], first["plan_digest"]);
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn unknown_ledger_namespace_never_masquerades_as_known_history() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.t (id INTEGER PRIMARY KEY);");
    f.target()
        .batch_execute("CREATE FUNCTION _ntnt.extra() RETURNS integer LANGUAGE SQL AS 'SELECT 1'")
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["outcome"], "unknown", "{r}");
    assert!(
        r["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "DB_LEDGER_UNKNOWN"),
        "{r}"
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn human_view_renders_catalog_coverage_and_pending_hazards() {
    let f = Fixture::new();
    f.sql(
        "0001_initial.sql",
        "CREATE TABLE app.t(id INTEGER); CREATE INDEX id_idx ON app.t(id);",
    );
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["db", "plan", "--target", "test"])
        .env("DB_TARGET", &f.target_url)
        .env("DB_SCRATCH", &f.scratch_url)
        .env("NTNT_SECRETS_PROVIDER", "env")
        .env("NTNT_ENV", "development")
        .current_dir(f.root.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Catalog coverage"));
    assert!(text.contains("0001_initial.sql"));
    assert!(text.contains("INDEX_BUILD_LOCK_SCAN"));
    assert!(text.contains("not_run (0 executed)"));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn catalog_reports_fingerprint_sql_literals_without_disclosing_them() {
    let f = Fixture::new();
    f.target().batch_execute("CREATE VIEW app.secret_definition AS SELECT 'postgres://hidden:very_private@localhost/db'::text AS connection").unwrap();
    let r = f.command("status");
    assert!(!r.to_string().contains("very_private"));
    assert!(r["catalog"]["objects"]["view:secret_definition"]["definition"]["sha256"].is_string());
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn quoted_object_components_cannot_collide_in_catalog_keys() {
    let f = Fixture::new();
    f.seed_first(r#"CREATE TABLE app."a.b" (c INTEGER); CREATE TABLE app.a ("b.c" INTEGER);"#);
    f.target()
        .batch_execute(r#"ALTER TABLE app.a ALTER COLUMN "b.c" TYPE TEXT"#)
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["drift"]["outcome"], "fail");
    assert_eq!(
        r["catalog"]["objects"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("column:"))
            .count(),
        2
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn plan_identity_changes_when_role_authority_changes() {
    let mut f = Fixture::new();
    let before = f.command("plan");
    assert_eq!(before["outcome"], "pass");
    f.admin
        .batch_execute(&format!("ALTER ROLE {} CREATEDB", f.target))
        .unwrap();
    let after = f.command("plan");
    assert_ne!(before["plan_digest"], after["plan_digest"]);
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn unqualified_plain_sql_replays_in_managed_scope_with_builtin_resolution() {
    let f = Fixture::new();
    f.sql("0001_initial.sql","CREATE TABLE accounts (id INTEGER PRIMARY KEY, label TEXT); CREATE INDEX label_idx ON accounts(label); ALTER TABLE accounts ADD COLUMN active BOOLEAN DEFAULT true;");
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn plan_binding_rejects_changed_source_and_wrong_target() {
    let f = Fixture::new();
    f.sql("0001_initial.sql", "CREATE TABLE app.t (id INTEGER);");
    let plan = f.command_args("plan", &["--out", "review.json"]);
    let fresh = f.command_args("verify", &["--against", "review.json"]);
    assert_eq!(fresh["plan_validation"]["outcome"], "pass", "{fresh}");
    f.sql("0001_initial.sql", "CREATE TABLE app.t (id BIGINT);");
    let changed = f.command_args("verify", &["--against", "review.json"]);
    assert_eq!(changed["plan_validation"]["outcome"], "fail", "{changed}");
    assert_ne!(plan["plan_digest"], f.command("plan")["plan_digest"]);
    assert_eq!(changed["outcome"], "fail");
    let other = Fixture::new();
    other.sql("0001_initial.sql", "CREATE TABLE app.t (id INTEGER);");
    std::fs::copy(
        f.root.path().join("review.json"),
        other.root.path().join("review.json"),
    )
    .unwrap();
    let wrong = other.command_args("verify", &["--against", "review.json"]);
    assert_eq!(wrong["plan_validation"]["outcome"], "fail", "{wrong}");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn empty_target_replays_pending_without_mutating_either_database() {
    let f = Fixture::new();
    f.sql("0001_tables.sql", "CREATE TABLE app.accounts (id INTEGER PRIMARY KEY, label TEXT NOT NULL DEFAULT 'quoted; value');");
    let r = f.command("plan");
    assert_eq!(r["history"]["applied_count"], 0, "{r}");
    assert_eq!(r["history"]["pending_count"], 1, "{r}");
    assert_eq!(r["drift"]["outcome"], "pass", "{r}");
    assert_eq!(r["plan"]["candidate"]["outcome"], "pass", "{r}");
    assert_eq!(r["assertions"]["outcome"], "not_run");
    assert_eq!(r["plan"]["authorized"], false);
    let mut target = f.target();
    assert!(!target
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname='_ntnt')",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
    assert!(!target.query_one("SELECT EXISTS (SELECT 1 FROM pg_class c JOIN pg_namespace n ON c.relnamespace=n.oid WHERE n.nspname='app')",&[]).unwrap().get::<_,bool>(0));
    let mut scratch = Client::connect(&f.scratch_url, NoTls).unwrap();
    assert!(!scratch
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname='app')",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
}

fn has_code(r: &Value, code: &str) -> bool {
    r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == code)
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn pending_is_not_drift_but_live_schema_change_is() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.t (id INTEGER PRIMARY KEY, quantity INTEGER CONSTRAINT positive CHECK (quantity>0)); CREATE INDEX quantity_idx ON app.t(quantity);");
    f.sql(
        "0002_add.sql",
        "ALTER TABLE app.t ADD COLUMN label TEXT DEFAULT 'pending';",
    );
    let clean = f.command("plan");
    assert_eq!(
        clean["drift"]["outcome"], "pass",
        "{}",
        clean["diagnostics"]
    );
    assert_eq!(clean["history"]["applied_count"], 1);
    assert_eq!(clean["history"]["pending_count"], 1);
    assert_eq!(clean["plan_digest"], f.command("plan")["plan_digest"]);
    f.target().batch_execute("ALTER TABLE app.t DROP CONSTRAINT positive; ALTER TABLE app.t ADD CONSTRAINT positive CHECK(quantity>0) NOT VALID; GRANT SELECT ON app.t TO PUBLIC").unwrap();
    let drift = f.command("verify");
    assert_eq!(
        drift["drift"]["outcome"], "fail",
        "{}",
        drift["diagnostics"]
    );
    assert_eq!(
        drift["catalog"]["objects"]["constraint:t.positive"]["validated"],
        false
    );
    let diff = drift["drift"]["differences"].as_array().unwrap();
    assert!(diff.iter().any(|d| d["object"] == "constraint:t.positive"));
    assert!(diff.iter().any(|d| d["object"] == "relation:t"));
    assert!(!diff.iter().any(|d| d["object"] == "column:t.label"));
    let filtered = f.command_args("verify", &["--object", "not_present"]);
    assert_eq!(filtered["catalog"]["objects"].as_object().unwrap().len(), 0);
    assert_eq!(filtered["binding"], drift["binding"]);
    assert_eq!(filtered["outcome"], "fail");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn failed_concurrent_index_is_inventoried_as_invalid() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.t (id INTEGER); CREATE UNIQUE INDEX id_unique ON app.t(id);");
    let mut c = f.target();
    c.batch_execute("DROP INDEX app.id_unique; INSERT INTO app.t VALUES(1),(1)")
        .unwrap();
    assert!(c
        .batch_execute("CREATE UNIQUE INDEX CONCURRENTLY id_unique ON app.t(id)")
        .is_err());
    let r = f.command("verify");
    assert_eq!(r["drift"]["outcome"], "fail", "{}", r["diagnostics"]);
    assert_eq!(r["catalog"]["objects"]["index:id_unique"]["valid"], false);
    assert!(r["catalog"]["objects"]["relation:id_unique"]["grants"].is_null());
    assert!(r["drift"]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["object"] == "index:id_unique"));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn materialized_view_catalog_compares_definition_storage_authority_and_indexes() {
    let f = Fixture::new();
    let ddl = "CREATE TABLE app.source(id integer); INSERT INTO app.source VALUES (1);\n               CREATE MATERIALIZED VIEW app.summary WITH (fillfactor=80) AS\n                 SELECT id FROM app.source WHERE id > 0;\n               CREATE UNIQUE INDEX summary_id ON app.summary(id);";
    f.sql("0001_summary.sql", ddl);
    let plan = f.command_args("plan", &["--out", "plan.json"]);
    assert_eq!(plan["outcome"], "pass", "{}", plan["diagnostics"]);
    let applied = f.apply("plan.json", plan["plan_digest"].as_str());
    assert_eq!(applied["outcome"], "pass", "{}", applied["diagnostics"]);
    let clean = f.command("verify");
    assert_eq!(clean["outcome"], "pass", "{}", clean["diagnostics"]);
    let objects = &clean["catalog"]["objects"];
    assert_eq!(objects["relation:summary"]["kind"], "m");
    assert_eq!(objects["relation:summary"]["owner"]["managed_role"], true);
    assert!(objects["view:summary"]["definition"]["sha256"].is_string());
    assert_eq!(objects["column:summary.id"]["type"], "integer");
    assert_eq!(objects["index:summary_id"]["unique"], true);
    let mut target = f.target();
    // Catalog equality is not a comparison of cached rows or freshness.
    target
        .batch_execute("INSERT INTO app.source VALUES (2); REFRESH MATERIALIZED VIEW app.summary")
        .unwrap();
    assert_eq!(f.command("verify")["outcome"], "pass");
    target
        .batch_execute("REFRESH MATERIALIZED VIEW app.summary WITH NO DATA")
        .unwrap();
    assert_eq!(f.command("verify")["outcome"], "pass");
    let mut before = clean;
    for (change, key) in [
        ("ALTER MATERIALIZED VIEW app.summary SET (fillfactor=90)", "relation:summary"),
        ("GRANT SELECT ON app.summary TO PUBLIC", "relation:summary"),
        ("DROP INDEX app.summary_id", "index:summary_id"),
        ("DROP MATERIALIZED VIEW app.summary; CREATE MATERIALIZED VIEW app.summary AS SELECT id FROM app.source WHERE id < 0 WITH NO DATA", "view:summary"),
    ] {
        target.batch_execute(change).unwrap();
        let after = f.command("verify");
        assert_eq!(after["drift"]["outcome"], "fail", "{change}: {}", after["diagnostics"]);
        assert_ne!(before["catalog"]["objects"][key], after["catalog"]["objects"][key], "{change}: {key}");
        before = after;
    }
    let mut admin = admin_config().dbname(&f.target).connect(NoTls).unwrap();
    admin
        .batch_execute("ALTER MATERIALIZED VIEW app.summary OWNER TO postgres")
        .unwrap();
    let after = f.command("verify");
    assert_eq!(after["drift"]["outcome"], "fail");
    assert_eq!(
        after["catalog"]["objects"]["relation:summary"]["owner"],
        "postgres"
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn materialized_view_first_refresh_preserves_verification_and_approval() {
    let f = Fixture::new();
    f.sql(
        "0001_summary.sql",
        "CREATE MATERIALIZED VIEW app.summary AS SELECT 1 AS id WITH NO DATA;",
    );
    migrate_and_verify(&f);
    f.sql("0002_refresh.sql", "REFRESH MATERIALIZED VIEW app.summary;");
    let saved = f.plan("refresh.json");
    f.target()
        .batch_execute("REFRESH MATERIALIZED VIEW app.summary")
        .unwrap();
    let verified = f.command("verify");
    let next = f.command("plan");
    assert_eq!(
        verified["outcome"], "pass",
        "verify: {}; next plan: {}",
        verified["drift"], next["plan"]["classification"]
    );
    assert_eq!(next["plan"]["classification"], "requires_review");
    assert_eq!(next["plan_digest"], saved["plan_digest"]);
    let against = f.command_args("verify", &["--against", "refresh.json"]);
    assert_eq!(
        against["plan_validation"]["outcome"], "pass",
        "{}",
        against["diagnostics"]
    );
    let applied = f.apply("refresh.json", saved["plan_digest"].as_str());
    assert_eq!(applied["outcome"], "pass", "{}", applied["diagnostics"]);
    assert_eq!(f.command("verify")["outcome"], "pass");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn materialized_view_dependencies_are_compared_only_within_coverage() {
    let f = Fixture::new();
    // A relation the history creates in public and its columns are in scope.
    f.seed_first("CREATE TABLE public.input (n integer PRIMARY KEY); CREATE MATERIALIZED VIEW app.summary AS SELECT n FROM public.input;");
    assert_eq!(f.command("verify")["outcome"], "pass");
    let mut target = f.target();
    // DEPENDS ON EXTENSION changes what a DROP EXTENSION will drop, not the SELECT.
    target
        .batch_execute("ALTER MATERIALIZED VIEW app.summary DEPENDS ON EXTENSION plpgsql")
        .unwrap();
    let changed = f.command("verify");
    assert_eq!(
        changed["drift"]["outcome"], "fail",
        "{}",
        changed["diagnostics"]
    );
    assert!(changed["drift"]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["object"] == "view:summary"));
    target.batch_execute("CREATE SCHEMA outside; CREATE DOMAIN outside.amount AS integer; CREATE FUNCTION outside.same(integer,integer) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT $1 = $2'; CREATE OPERATOR outside.=== (FUNCTION=outside.same,LEFTARG=integer,RIGHTARG=integer); CREATE TABLE outside.input(n integer)").unwrap();
    // A partial index records its predicate's operator, not its implementation function.
    target
        .batch_execute(
            "CREATE INDEX summary_part ON app.summary(n) WHERE n OPERATOR(outside.===) 1",
        )
        .unwrap();
    let index = f.command("verify");
    assert!(names(&index["catalog"]["uncovered"]).contains(&"index:summary_part"));
    for select in [
        "SELECT n FROM outside.input",
        "SELECT n FROM public.input WHERE outside.same(n, 1)",
        "SELECT n FROM public.input WHERE n OPERATOR(outside.===) 1",
        "SELECT n FROM public.input WHERE n::outside.amount > 1",
    ] {
        target.batch_execute(&format!("DROP MATERIALIZED VIEW app.summary; CREATE MATERIALIZED VIEW app.summary AS {select} WITH NO DATA")).unwrap();
        let r = f.command("verify");
        assert_eq!(
            r["drift"]["outcome"], "unknown",
            "{select}: {}",
            r["diagnostics"]
        );
        assert!(
            names(&r["catalog"]["uncovered"]).contains(&"view:summary"),
            "{select}: {}",
            r["catalog"]["uncovered"]
        );
    }
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn catalog_detects_disabled_foreign_key_enforcement() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.parents (id INTEGER PRIMARY KEY); CREATE TABLE app.children (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES app.parents(id));");
    assert_eq!(f.command("verify")["outcome"], "pass");
    let mut config = admin_config();
    config.dbname(&f.target);
    let mut admin = config.connect(NoTls).unwrap();
    admin
        .batch_execute("ALTER TABLE app.children DISABLE TRIGGER ALL")
        .unwrap();
    // Prove this is an enforcement change, not just cosmetic catalog metadata.
    f.target()
        .batch_execute("INSERT INTO app.children VALUES (1, 99)")
        .unwrap();
    let report = f.command("verify");
    assert_eq!(
        report["drift"]["outcome"], "fail",
        "disabled foreign-key enforcement was not detected as drift: {report}"
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn catalog_detects_inheritance_children_outside_managed_scope() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.parent (id INTEGER);");
    assert_eq!(f.command("verify")["outcome"], "pass");
    let mut target = f.target();
    target
        .batch_execute("CREATE SCHEMA external_data; CREATE TABLE external_data.child () INHERITS (app.parent); INSERT INTO external_data.child VALUES (42)")
        .unwrap();
    assert_eq!(
        target
            .query_one("SELECT count(*) FROM app.parent", &[])
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    let report = f.command("verify");
    assert_eq!(
        report["drift"]["outcome"], "unknown",
        "unsupported inheritance was not exposed: {report}"
    );
    assert!(report["catalog"]["uncovered"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("relation:parent")));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn history_rejects_edited_missing_divergent_and_dirty_prefixes() {
    let f = Fixture::new();
    let original = "CREATE TABLE app.t (id INTEGER);";
    f.seed_first(original);
    f.sql("0001_initial.sql", &(original.to_owned() + " -- edited"));
    assert!(has_code(&f.command("status"), "DB_HISTORY_EDITED"));
    f.sql("0001_initial.sql", original);
    std::fs::write(
        f.root.path().join("migrations/0001_initial.toml"),
        "intent_ids = [] # new metadata",
    )
    .unwrap();
    assert!(has_code(&f.command("status"), "DB_HISTORY_EDITED"));
    std::fs::remove_file(f.root.path().join("migrations/0001_initial.toml")).unwrap();
    std::fs::remove_file(f.root.path().join("migrations/0001_initial.sql")).unwrap();
    assert!(has_code(&f.command("status"), "DB_HISTORY_MISSING"));
    f.sql("0002_other.sql", original);
    assert!(has_code(&f.command("status"), "DB_HISTORY_DIVERGENT"));
    std::fs::remove_file(f.root.path().join("migrations/0002_other.sql")).unwrap();
    f.sql("0001_initial.sql", original);
    f.target()
        .batch_execute("UPDATE _ntnt.schema_migrations_v1 SET state='running'")
        .unwrap();
    assert!(has_code(&f.command("status"), "DB_HISTORY_DIRTY"));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn scratch_actual_identity_collision_is_rejected_without_mutation() {
    let mut f = Fixture::new();
    f.sql("0001_initial.sql", "CREATE TABLE app.t (id INTEGER);");
    let path = f.root.path().join("ntnt.toml");
    let manifest = std::fs::read_to_string(&path)
        .unwrap()
        .replace(&f.scratch, &f.target);
    std::fs::write(path, manifest).unwrap();
    f.scratch_url = format!("{} application_name=different_url_spelling", f.target_url);
    let r = f.command("plan");
    assert!(has_code(&r, "DB_SCRATCH_COLLISION"), "{}", r["diagnostics"]);
    assert_eq!(r["outcome"], "unknown");
    assert_eq!(f.target().query_one("SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='app'",&[]).unwrap().get::<_,i64>(0),0);
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn scratch_requires_matching_engine_settings_empty_scope_and_low_privilege() {
    let mut f = Fixture::new();
    f.sql("0001_initial.sql", "CREATE TABLE app.t (id INTEGER);");
    f.admin
        .batch_execute(&format!(
            "ALTER DATABASE {} SET timezone='Europe/Paris'",
            f.scratch
        ))
        .unwrap();
    assert!(has_code(&f.command("plan"), "DB_SCRATCH_MISMATCH"));
    f.admin
        .batch_execute(&format!("ALTER DATABASE {} RESET timezone", f.scratch))
        .unwrap();
    let mut scratch = Client::connect(&f.scratch_url, NoTls).unwrap();
    scratch
        .batch_execute("CREATE TABLE public.canary(id int)")
        .unwrap();
    assert!(has_code(&f.command("plan"), "DB_SCRATCH_NOT_EMPTY"));
    assert!(scratch
        .query_one("SELECT to_regclass('public.canary') IS NOT NULL", &[])
        .unwrap()
        .get::<_, bool>(0));
    scratch.batch_execute("DROP TABLE public.canary").unwrap();
    f.admin
        .batch_execute(&format!("ALTER ROLE {} CREATEDB", f.scratch))
        .unwrap();
    assert!(has_code(&f.command("plan"), "DB_SCRATCH_NOT_EMPTY"));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn unsupported_pending_routines_never_run_and_do_not_hide_applied_verification() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.t(id INTEGER);");
    for (sql, expected) in [
        (
            "CREATE INDEX CONCURRENTLY ON app.t(id)",
            "DB_REPLAY_UNSUPPORTED",
        ),
        ("COMMIT; DROP TABLE app.t", "DB_REPLAY_UNSUPPORTED"),
        ("SET ROLE postgres", "DB_REPLAY_UNSUPPORTED"),
        // Replayed in scratch; the failure is reported without server text.
        (
            "DO $$ BEGIN RAISE EXCEPTION 'secret_payload'; END $$;",
            "DB_POSTGRES",
        ),
    ] {
        f.sql("0002_bad.sql", sql);
        let r = f.command("plan");
        assert!(has_code(&r, expected), "{sql}: {}", r["diagnostics"]);
        assert_eq!(r["drift"]["outcome"], "pass");
        // The DO ran and PostgreSQL raised an exception. The other candidates
        // were never run, so we have no engine verdict about their SQL.
        assert_eq!(
            r["plan"]["candidate"]["outcome"],
            if expected == "DB_POSTGRES" {
                "fail"
            } else {
                "unknown"
            }
        );
        assert_eq!(f.command("verify")["outcome"], "pass");
        assert!(!r.to_string().contains("secret_payload"));
    }
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn ledger_views_rls_and_missing_privileges_are_never_executed_as_history() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.t(id INTEGER);");
    let mut c = f.target();
    c.batch_execute("ALTER TABLE _ntnt.schema_migrations_v1 ENABLE ROW LEVEL SECURITY; CREATE POLICY hidden ON _ntnt.schema_migrations_v1 USING(false)").unwrap();
    assert!(has_code(&f.command("verify"), "DB_LEDGER_UNKNOWN"));
    c.batch_execute("ALTER TABLE _ntnt.schema_migrations_v1 DISABLE ROW LEVEL SECURITY; DROP POLICY hidden ON _ntnt.schema_migrations_v1").unwrap();
    c.batch_execute(&format!(
        "REVOKE SELECT ON _ntnt.schema_migrations_v1 FROM {}",
        f.target
    ))
    .unwrap();
    assert!(has_code(&f.command("verify"), "DB_LEDGER_UNKNOWN"));
    // A view in the ledger's place, with the ledger's columns, so verify's own
    // history read would parse and run against it. Every execution scans
    // public.ledger_reads, which nothing else reads, and the server counts
    // each scan.
    c.batch_execute(
        "DROP TABLE _ntnt.schema_migrations_v1; \
         CREATE TABLE public.ledger_reads(position bigint, id text, name text, checksum text, state text); \
         CREATE VIEW _ntnt.schema_migrations_v1 AS SELECT position, id, name, checksum, state FROM public.ledger_reads",
    )
    .unwrap();
    let scans = |c: &mut Client| -> i64 {
        c.query_one(
            "SELECT pg_stat_get_numscans('public.ledger_reads'::regclass)",
            &[],
        )
        .unwrap()
        .get(0)
    };
    let before = scans(&mut c);
    // Control: the history read, in verify's transaction and as its role,
    // executes the view once. Forcing the flush publishes the count before
    // this batch returns.
    f.target()
        .batch_execute(&format!(
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL search_path=pg_catalog; \
             SET LOCAL row_security=off; {HISTORY_READ}; COMMIT; SELECT pg_stat_force_next_flush()"
        ))
        .unwrap();
    assert_eq!(scans(&mut c), before + 1, "a read of the view is counted");
    let r = f.command("verify");
    assert!(has_code(&r, "DB_LEDGER_UNKNOWN"), "{r}");
    // A backend publishes its counts as it exits, before it leaves
    // pg_stat_activity: once verify's sessions are gone, so are pending counts.
    let own: i32 = c.query_one("SELECT pg_backend_pid()", &[]).unwrap().get(0);
    Probe::new(&f).wait(
        &format!(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = '{}' \
             AND backend_type = 'client backend' AND pid <> {own})",
            f.target
        ),
        "verify's target sessions to end",
    );
    assert_eq!(
        scans(&mut c),
        before + 1,
        "verify read the ledger view: {r}"
    );
}

/// The ledger read in `history` (src/migrations/postgres.rs), for v1.
const HISTORY_READ: &str = "SELECT position,pg_catalog.left(id,21),pg_catalog.left(name,256),pg_catalog.left(checksum,65),pg_catalog.left(state,32),octet_length(id)<=20 AND octet_length(name)<=255 AND octet_length(checksum)=64 AND octet_length(state)<=31 FROM ONLY _ntnt.schema_migrations_v1 ORDER BY position LIMIT 10001";

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn partial_catalog_coverage_and_nonempty_unadopted_scope_are_not_passes() {
    let f = Fixture::new();
    f.target()
        .batch_execute("CREATE TABLE app.legacy(id integer)")
        .unwrap();
    let r = f.command("status");
    assert!(has_code(&r, "DB_UNRECOGNIZED_HISTORY"));
    assert_eq!(r["outcome"], "fail");
    f.target().batch_execute("DROP TABLE app.legacy").unwrap();
    f.seed_first("CREATE TABLE app.t(id INTEGER);");
    f.target()
        .batch_execute("CREATE TABLE public.untracked(id int); CREATE MATERIALIZED VIEW app.slow AS SELECT id FROM public.untracked")
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["drift"]["outcome"], "unknown");
    assert!(has_code(&r, "DB_COVERAGE_INCOMPLETE"));
    assert!(r["catalog"]["uncovered"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("view:slow")));
    // The diagnostic itself names the uncovered target objects.
    let coverage = r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "DB_COVERAGE_INCOMPLETE")
        .unwrap();
    assert_eq!(coverage["objects"], r["catalog"]["uncovered"], "{r}");
    // A plain view is compared by definition: unexpected, never "unknown".
    f.target()
        .batch_execute("DROP MATERIALIZED VIEW app.slow; CREATE VIEW app.slow AS SELECT 1 AS sleeper FROM pg_sleep(30)")
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["drift"]["outcome"], "fail", "{r}");
    assert!(has_code(&r, "DB_DRIFT"));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn target_lock_wait_is_bounded_and_session_is_discarded() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.t(id INTEGER);");
    // Control: the same ledger verifies while nothing holds it.
    let r = f.command("verify");
    assert_eq!(r["outcome"], "pass", "{r}");
    let mut locker = f.target();
    let locker_pid: i32 = locker
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    locker
        .batch_execute("BEGIN; LOCK TABLE _ntnt.schema_migrations_v1 IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    // The lock is held until verify has returned, so only verify's own
    // limits can end its wait.
    let verify = f
        .process("verify")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let r = report_within(verify, "verify of a locked ledger");
    // The server ended the blocked ledger read and the session then took
    // verify's ROLLBACK. Had only a client deadline ended the wait, the read
    // would still be queued for the lock, the ROLLBACK behind it would time
    // out too, and verify would report DB_TIMEOUT.
    assert_eq!(r["outcome"], "unknown", "{r}");
    let codes: Vec<&str> = r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, ["DB_LEDGER_UNKNOWN"], "{r}");
    // Every session verify opened on the target ends while the lock is
    // still held: none stays queued for it.
    Probe::new(&f).wait(
        &format!(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = '{}' \
             AND backend_type = 'client backend' AND pid <> {locker_pid})",
            f.target
        ),
        "verify's target sessions to end while the ledger is locked",
    );
    locker.batch_execute("ROLLBACK").unwrap();
    // An independent session takes the lock and changes the ledger; the
    // lock timeout only bounds a hang.
    f.target()
        .batch_execute(&format!(
            "BEGIN; SET LOCAL lock_timeout = '{}s'; \
             LOCK TABLE _ntnt.schema_migrations_v1 IN ACCESS EXCLUSIVE MODE; \
             ALTER TABLE _ntnt.schema_migrations_v1 ADD COLUMN canary integer; COMMIT",
            LOCK_WAIT_DEADLINE.as_secs()
        ))
        .unwrap();
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn replay_consumes_captured_files_even_if_paths_are_replaced_during_inspection() {
    let mut f = Fixture::new();
    f.seed_first("CREATE TABLE app.t (id INTEGER);");
    f.sql("0002_add.sql", "ALTER TABLE app.t ADD COLUMN label TEXT;");
    let expected = f.command("plan");
    assert_eq!(expected["outcome"], "pass");
    let mut locker = f.target();
    locker
        .batch_execute("BEGIN; LOCK TABLE _ntnt.schema_migrations_v1 IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["db", "plan", "--target", "test", "--json"])
        .env("DB_TARGET", &f.target_url)
        .env("DB_SCRATCH", &f.scratch_url)
        .env("NTNT_SECRETS_PROVIDER", "env")
        .env("NTNT_ENV", "development")
        .current_dir(f.root.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    loop {
        let waiting: i64 = f
            .admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE usename=$1 AND wait_event_type='Lock'",
                &[&f.target],
            )
            .unwrap()
            .get(0);
        if waiting > 0 {
            break;
        }
        // The child must reach the lock: fail fast (with its output) if it
        // exits first. The deadline only bounds a hang; a loaded CI runner can
        // take well over 10 s to start, inspect the target and connect.
        if let Some(status) = child.try_wait().unwrap() {
            let output = child.wait_with_output().unwrap();
            panic!(
                "inspector did not reach the history lock: exited with {status}\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        if start.elapsed() > LOCK_WAIT_DEADLINE {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "inspector did not reach the history lock within {LOCK_WAIT_DEADLINE:?}\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::fs::remove_file(f.root.path().join("migrations/0002_add.sql")).unwrap();
    f.sql("0002_add.sql", "SELECT pg_sleep(30);");
    std::fs::write(f.root.path().join("ntnt.toml"), "database='replacement'").unwrap();
    locker.batch_execute("ROLLBACK").unwrap();
    let output = child.wait_with_output().unwrap();
    let r: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(r["outcome"], "pass", "{}", r["diagnostics"]);
    assert_eq!(r["plan_digest"], expected["plan_digest"]);
    assert!(f.target().query_one("SELECT NOT EXISTS(SELECT 1 FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='app' AND c.relname='t' AND a.attname='label')",&[]).unwrap().get::<_,bool>(0));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn review_target_snapshot_is_released_before_scratch_replay() {
    let mut f = Fixture::new();
    let target_oid: u32 = f
        .admin
        .query_one(
            "SELECT oid FROM pg_database WHERE datname = $1",
            &[&f.target],
        )
        .unwrap()
        .get(0);
    // A running transaction holds its virtual XID lock. The scratch role can
    // see that lock and the session's database without reading target rows.
    f.sql(
        "0001_initial.sql",
        &format!(
            "DO $$ BEGIN
                IF EXISTS (
                    SELECT 1 FROM pg_catalog.pg_locks AS l
                    JOIN pg_catalog.pg_stat_activity AS a USING (pid)
                    WHERE a.datid = {target_oid}::oid
                      AND l.locktype = 'virtualxid' AND l.granted
                ) THEN RAISE division_by_zero; END IF;
             END $$;
             CREATE TABLE app.t(id INTEGER);"
        ),
    );

    // Positive control: the replay must detect a target snapshot held for the
    // entire command, not merely succeed because its lock query saw nothing.
    let mut target = f.target();
    target
        .batch_execute("BEGIN READ ONLY; SET LOCAL idle_in_transaction_session_timeout = 0; SELECT 1 FROM pg_catalog.pg_namespace LIMIT 1")
        .unwrap();
    let blocked = f.command("plan");
    assert_ne!(blocked["outcome"], "pass", "{blocked}");
    assert!(
        blocked["diagnostics"].as_array().unwrap().iter().any(|d| {
            d["source"] == "0001_initial.sql"
                && d["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("SQLSTATE 22012")
        }),
        "scratch did not see the held target snapshot: {blocked}"
    );
    target.batch_execute("ROLLBACK").unwrap();

    let report = f.command("plan");
    assert_eq!(report["outcome"], "pass", "{report}");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn review_large_report_saves_a_reopenable_plan() {
    let f = Fixture::new();
    f.sql("0001_initial.sql", "CREATE TABLE app.t(id INTEGER);");
    let ids: Vec<_> = (0..6000)
        .map(|i| format!("requirement.{i:05}.{}", "x".repeat(80)))
        .collect();
    std::fs::write(
        f.root.path().join("migrations/0001_initial.toml"),
        format!("intent_ids = {ids:?}"),
    )
    .unwrap();
    let report = f.command_args("plan", &["--out", "large-plan.json"]);
    assert_eq!(report["outcome"], "pass");
    assert!(
        serde_json::to_vec_pretty(&report).unwrap().len() > 1_048_576,
        "fixture must reproduce a full report larger than the input bound"
    );
    let fresh = f.command_args("verify", &["--against", "large-plan.json"]);
    assert_eq!(
        fresh["plan_validation"]["outcome"], "pass",
        "a successfully saved plan must be readable without changing its source/target binding"
    );
    assert!(
        std::fs::metadata(f.root.path().join("large-plan.json"))
            .unwrap()
            .len()
            <= 1_048_576
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn review_external_extension_does_not_masquerade_as_corrupt_history() {
    let f = Fixture::new();
    f.seed_first("CREATE TABLE app.t(id INTEGER);");
    f.target()
        .batch_execute("CREATE EXTENSION pgcrypto WITH SCHEMA public")
        .unwrap();
    let report = f.command("verify");
    assert_eq!(
        report["history"]["outcome"], "pass",
        "external catalog coverage is not ledger corruption"
    );
    assert_eq!(report["history"]["applied_count"], 1);
    assert_eq!(report["outcome"], "unknown");
    assert!(has_code(&report, "DB_COVERAGE_INCOMPLETE"));
    assert!(!has_code(&report, "DB_LEDGER_UNKNOWN"));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn sql_errors_and_unrecognized_ledger_values_do_not_leak_literals() {
    let f = Fixture::new();
    f.sql(
        "0001_bad.sql",
        "CREATE TABLE app.t(id INTEGER DEFAULT 'ntnt245_private_literal');",
    );
    let r = f.command("plan");
    assert!(has_code(&r, "DB_POSTGRES"));
    assert!(!r.to_string().contains("ntnt245_private_literal"));
    std::fs::remove_file(f.root.path().join("migrations/0001_bad.sql")).unwrap();
    f.seed_first("CREATE TABLE app.t(id INTEGER);");
    f.target()
        .batch_execute("UPDATE _ntnt.schema_migrations_v1 SET name='ntnt245_private_ledger'")
        .unwrap();
    let r = f.command("status");
    assert!(has_code(&r, "DB_HISTORY_DIVERGENT"));
    assert!(!r.to_string().contains("ntnt245_private_ledger"));
}

fn diagnostic<'a>(r: &'a Value, code: &str) -> Option<&'a Value> {
    r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == code)
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// #420: a schema the migration history creates belongs to the managed scope.
/// An out-of-band change there is drift on the named object, exactly as in
/// the managed schema, never a pass.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn objects_in_a_schema_the_history_creates_are_inspected() {
    let f = Fixture::new();
    f.sql(
        "0001_initial.sql",
        "CREATE TABLE app.accounts (id int PRIMARY KEY);\nCREATE SCHEMA audit;\nCREATE TABLE audit.log (id int PRIMARY KEY, msg text);\n",
    );
    let plan = f.plan("plan.json");
    let applied = f.apply("plan.json", plan["plan_digest"].as_str());
    assert_eq!(applied["outcome"], "pass", "{applied}");
    let clean = f.command("verify");
    assert_eq!(clean["outcome"], "pass", "{clean}");
    for (change, object) in [
        (
            "ALTER TABLE audit.log DROP COLUMN msg",
            "audit.column:log.msg",
        ),
        ("DROP TABLE audit.log", "audit.relation:log"),
    ] {
        f.target().batch_execute(change).unwrap();
        let r = f.command("verify");
        assert_eq!(r["outcome"], "fail", "{change}: {r}");
        assert!(has_code(&r, "DB_DRIFT"), "{change}: {r}");
        assert!(
            r["drift"]["differences"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["object"] == object && d["change"] == "missing"),
            "{change}: {}",
            r["drift"]["differences"]
        );
    }
    // Keys in a created schema are qualified; the managed schema's are not.
    let objects = clean["catalog"]["objects"].as_object().unwrap();
    for key in [
        "schema:app",
        "schema:audit",
        "relation:accounts",
        "audit.relation:log",
        "audit.column:log.msg",
        "audit.index:log_pkey",
    ] {
        assert!(objects.contains_key(key), "{key}: {:?}", objects.keys());
    }
    assert_eq!(
        clean["target"]["history_schemas"],
        serde_json::json!(["audit"])
    );
}

/// Coverage and privileges apply in a created schema as in the managed one.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn uncovered_objects_and_grants_in_a_created_schema_are_reported() {
    let f = Fixture::new();
    f.seed_first("CREATE SCHEMA audit; CREATE TABLE audit.log (id int);");
    assert_eq!(f.command("verify")["outcome"], "pass");
    f.target()
        .batch_execute("GRANT SELECT ON audit.log TO PUBLIC")
        .unwrap();
    let granted = f.command("verify");
    assert_eq!(granted["drift"]["outcome"], "fail", "{granted}");
    assert!(
        granted["drift"]["differences"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["object"] == "audit.relation:log" && d["change"] == "changed"),
        "{}",
        granted["drift"]["differences"]
    );
    f.target()
        .batch_execute("REVOKE SELECT ON audit.log FROM PUBLIC")
        .unwrap();
    assert_eq!(f.command("verify")["outcome"], "pass");
    f.target()
        .batch_execute("CREATE TABLE public.untracked(n int); CREATE MATERIALIZED VIEW audit.summary AS SELECT n FROM public.untracked")
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["drift"]["outcome"], "unknown", "{r}");
    let coverage = diagnostic(&r, "DB_COVERAGE_INCOMPLETE").unwrap_or_else(|| panic!("{r}"));
    assert!(
        names(&coverage["objects"]).contains(&"audit.view:summary"),
        "{coverage}"
    );
    assert!(
        names(&r["catalog"]["uncovered"]).contains(&"audit.view:summary"),
        "{r}"
    );
}

/// Managed objects may refer to a schema the history creates: such foreign
/// keys, defaults, triggers and views are covered, a change in what they refer
/// to is drift, and same-named objects in both schemas keep distinct keys.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn references_between_schemas_of_the_scope_are_covered() {
    let f = Fixture::new();
    f.seed_first(
        "CREATE SCHEMA audit;
CREATE TABLE audit.log (id int PRIMARY KEY);
CREATE TABLE app.log (id int PRIMARY KEY);
CREATE FUNCTION audit.stamp() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE FUNCTION audit.next_id() RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE TABLE app.entries (id int DEFAULT audit.next_id(), log int REFERENCES audit.log (id));
CREATE TRIGGER entries_stamp BEFORE INSERT ON app.entries FOR EACH ROW EXECUTE FUNCTION audit.stamp();
CREATE VIEW app.logged AS SELECT e.id FROM app.entries e JOIN audit.log l ON l.id = e.log;",
    );
    let r = f.command("verify");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["catalog"]["uncovered"], serde_json::json!([]), "{r}");
    let objects = r["catalog"]["objects"].as_object().unwrap();
    for key in [
        "relation:log",
        "audit.relation:log",
        "constraint:entries.entries_log_fkey",
        "trigger:entries.entries_stamp",
        "view:logged",
    ] {
        assert!(objects.contains_key(key), "{key}: {:?}", objects.keys());
    }
    f.target()
        .batch_execute(
            "CREATE OR REPLACE FUNCTION audit.next_id() RETURNS int LANGUAGE sql AS 'SELECT 2'",
        )
        .unwrap();
    let d = f.command("verify");
    assert_eq!(d["outcome"], "fail", "{d}");
    assert!(
        d["drift"]["differences"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["object"] == "audit.routine:next_id()" && x["change"] == "changed"),
        "{}",
        d["drift"]
    );
}

/// Josh's decision on #420 (2026-11-21): statements that create, change,
/// drop, grant, revoke or comment on schemas or objects outside the managed
/// scope run as they did before #420. None is refused, whether it names the
/// other schema, reaches it through search_path or a DO block, or is SQL
/// NTNT does not parse, and planning never touches the target.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn statements_outside_the_managed_scope_are_not_refused() {
    let f = Fixture::new();
    // A shared schema and a table in public that exist on the target only.
    f.target()
        .batch_execute("CREATE SCHEMA shared; CREATE TABLE public.legacy (id int)")
        .unwrap();
    for sql in [
        "CREATE TABLE public.leak (id int);",
        // No-ops in scratch; on the target they act on public.legacy.
        "DROP TABLE IF EXISTS public.legacy;",
        "ALTER TABLE IF EXISTS public.legacy ADD COLUMN note text;",
        "GRANT SELECT ON ALL TABLES IN SCHEMA public TO PUBLIC;",
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC;",
        "GRANT USAGE ON SCHEMA public TO PUBLIC;",
        "COMMENT ON SCHEMA public IS 'shared';",
        "CREATE TABLE public.leak (id int); TRUNCATE public.leak; DROP TABLE public.leak;",
        "DO $$ BEGIN CREATE TABLE public.leak (id int); END $$;",
        "DO $$ BEGIN GRANT CREATE ON SCHEMA public TO PUBLIC; END $$;",
        "SET LOCAL search_path = public; CREATE TABLE leak (id int);",
        "SELECT pg_catalog.set_config('search_path', 'public', true); DROP TABLE IF EXISTS legacy;",
        // SQL sqlparser does not parse.
        "ALTER SEQUENCE IF EXISTS public.s RESTART WITH 5;",
        "DROP ROUTINE IF EXISTS public.cleanup();",
    ] {
        f.sql(
            "0001_initial.sql",
            &format!("CREATE TABLE app.t (id int);\n{sql}\n"),
        );
        let r = f.command("plan");
        assert_eq!(r["outcome"], "pass", "{sql}: {}", r["diagnostics"]);
        assert!(!has_code(&r, "DB_OUTSIDE_SCOPE"), "{sql}: {r}");
    }
    // A schema that exists only on the target is no refusal either: replay
    // fails for lack of it in scratch, as it did before #420.
    f.sql(
        "0001_initial.sql",
        "CREATE TABLE app.t (id int);\nCREATE TABLE shared.leak (id int);\n",
    );
    let r = f.command("plan");
    assert!(has_code(&r, "DB_POSTGRES"), "{r}");
    assert!(!has_code(&r, "DB_OUTSIDE_SCOPE"), "{r}");
    // Planning never touched the target's objects outside the scope.
    assert!(f
        .target()
        .query_one("SELECT to_regclass('public.legacy') IS NOT NULL AND to_regclass('public.leak') IS NULL AND to_regclass('shared.leak') IS NULL AND (SELECT count(*) FROM pg_attribute WHERE attrelid = 'public.legacy'::regclass AND attnum > 0) = 1", &[])
        .unwrap()
        .get::<_, bool>(0));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn return_definition_and_evaluated_search_paths() {
    let f = Fixture::new();
    f.sql(
        "0001_paths.sql",
        "CREATE FUNCTION app.saved_path() RETURNS text LANGUAGE SQL
             RETURN pg_catalog.set_config('search_path', 'public', true);
         CREATE TABLE app.observed (step integer, path text);
         INSERT INTO app.observed VALUES (1, current_schema());
         INSERT INTO app.observed VALUES (2, app.saved_path());
         SELECT pg_catalog.set_config('search_path', 'app' || '_reports', true);
         INSERT INTO app.observed VALUES (3, current_setting('search_path'));
         SELECT pg_catalog.set_config('search_path', 'reporting', true);
         CREATE FUNCTION app.return(label text) RETURNS text LANGUAGE sql RETURN label;
         INSERT INTO app.observed VALUES (4, app.return(pg_catalog.set_config(
             'search_path', 'runtime_' || lower('REPORTS'), true)));
         CREATE FUNCTION app.unused_path() RETURNS text LANGUAGE sql RETURN
             pg_catalog.set_config('search_path', '_ntnt', true);",
    );
    let plan = f.plan("paths.json");
    assert_eq!(
        plan["plan"]["pending"][0]["analysis"]["outside_scope"],
        serde_json::json!([
            {"statement": 5, "schema": "app_reports", "via": "search_path"},
            {"statement": 7, "schema": "reporting", "via": "search_path"}
        ])
    );
    let applied = f.apply("paths.json", plan["plan_digest"].as_str());
    assert_eq!(applied["outcome"], "pass", "{}", applied["diagnostics"]);
    let verify = f.command("verify");
    assert_eq!(verify["outcome"], "pass", "{}", verify["diagnostics"]);
    let paths: Vec<String> = f
        .target()
        .query("SELECT path FROM app.observed ORDER BY step", &[])
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(paths, ["app", "public", "app_reports", "runtime_reports"]);

    // The same setting in a later evaluated statement is still refused.
    f.sql(
        "0002_path.sql",
        "SELECT pg_catalog.set_config('search_path', '_ntnt'::text, true)",
    );
    let refused = f.command("plan");
    assert!(
        has_code(&refused, "DB_OUTSIDE_SCOPE"),
        "{}",
        refused["diagnostics"]
    );
}

/// What would break NTNT's own guarantees stays refused: changes to `_ntnt`,
/// the schema that holds NTNT's ledger, and to PostgreSQL's system schemas.
/// Each statement is a no-op or fails in scratch, which has no `_ntnt` and
/// whose unprivileged role cannot change system schemas, yet would act on a
/// target, so it is refused by name before it runs; replay catches a `_ntnt`
/// that a DO block creates.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn changes_to_the_ledger_schema_and_system_schemas_are_refused() {
    let f = Fixture::new();
    for (sql, object) in [
        ("CREATE SCHEMA IF NOT EXISTS _ntnt;", "_ntnt"),
        (
            "DROP TABLE IF EXISTS _ntnt.schema_migrations_v2;",
            "_ntnt.schema_migrations_v2",
        ),
        (
            "ALTER TABLE IF EXISTS _ntnt.schema_migrations_v2 ADD COLUMN note text;",
            "_ntnt.schema_migrations_v2",
        ),
        // Unqualified names that resolve in _ntnt.
        (
            "SET LOCAL search_path TO _ntnt; ALTER TABLE IF EXISTS schema_migrations_v2 ADD COLUMN note text;",
            "_ntnt",
        ),
        (
            "SELECT set_config('search_path', '_ntnt', true); ALTER TABLE IF EXISTS schema_migrations_v2 ADD COLUMN note text;",
            "_ntnt",
        ),
        // SQL sqlparser does not parse.
        (
            "ALTER SEQUENCE IF EXISTS _ntnt.positions RESTART WITH 5;",
            "_ntnt.positions",
        ),
        ("GRANT USAGE ON SCHEMA pg_catalog TO PUBLIC;", "pg_catalog"),
        (
            "REVOKE SELECT ON ALL TABLES IN SCHEMA information_schema FROM PUBLIC;",
            "information_schema",
        ),
        // Statement text the analysis cannot see into: replay observes it.
        ("DO $$ BEGIN CREATE SCHEMA _ntnt; END $$;", "schema:_ntnt"),
    ] {
        f.sql(
            "0001_initial.sql",
            &format!("CREATE TABLE app.t (id int);\n{sql}\n"),
        );
        let r = f.command("plan");
        assert_ne!(r["outcome"], "pass", "{sql}: {r}");
        assert_eq!(r["plan"]["candidate"]["outcome"], "unknown", "{sql}: {r}");
        let refused = diagnostic(&r, "DB_OUTSIDE_SCOPE")
            .unwrap_or_else(|| panic!("{sql}: {}", r["diagnostics"]));
        assert_eq!(refused["source"], "0001_initial.sql", "{refused}");
        assert!(
            names(&refused["objects"]).contains(&object),
            "{sql}: {refused}"
        );
    }
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn protected_target_refusals_list_and_name_the_same_first_hundred() {
    let f = Fixture::new();
    for count in [100, 101] {
        let sql = (0..count)
            .map(|index| format!("DROP TABLE _ntnt.t{index}"))
            .collect::<Vec<_>>()
            .join(";\n");
        f.sql("0001_guard.sql", &sql);
        let report = f.command("plan");
        let d = diagnostic(&report, "DB_OUTSIDE_SCOPE").unwrap();
        let objects = names(&d["objects"]);
        let message = d["message"].as_str().unwrap();
        assert_eq!(objects.len(), 100);
        assert_eq!(objects[0], "_ntnt.t0");
        assert_eq!(objects[99], "_ntnt.t99");
        assert!(message.contains("statement 100 names _ntnt.t99"));
        assert!(!message.contains("_ntnt.t100"));
        assert_eq!(
            message.contains("The first 100 of 101 are listed."),
            count == 101
        );
    }
}

/// Managed objects may refer to objects the history creates outside the
/// managed scope, as they may to a created schema: such foreign keys,
/// defaults, checks, indexes, triggers, policies and views are covered, and a
/// change to what they refer to is drift on the outside object.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn references_to_objects_the_history_creates_outside_are_covered() {
    let f = Fixture::new();
    f.seed_first(
        "CREATE TABLE public.audit_log (id int PRIMARY KEY);
CREATE FUNCTION public.stamp() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE FUNCTION public.next_id() RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1';
CREATE TABLE app.entries (id int DEFAULT public.next_id() CHECK (public.next_id() > 0), log int REFERENCES public.audit_log (id));
CREATE INDEX entries_next ON app.entries ((id + public.next_id()));
CREATE TRIGGER entries_stamp BEFORE INSERT ON app.entries FOR EACH ROW EXECUTE FUNCTION public.stamp();
ALTER TABLE app.entries ENABLE ROW LEVEL SECURITY;
CREATE POLICY entries_all ON app.entries USING (public.next_id() = 1);
CREATE VIEW app.logged AS SELECT e.id FROM app.entries e JOIN public.audit_log l ON l.id = e.log;",
    );
    let r = f.command("verify");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["catalog"]["uncovered"], serde_json::json!([]), "{r}");
    assert_eq!(
        r["target"]["outside_objects"],
        serde_json::json!([
            "public.relation:audit_log",
            "public.routine:next_id()",
            "public.routine:stamp()"
        ]),
        "{r}"
    );
    let objects = r["catalog"]["objects"].as_object().unwrap();
    for key in [
        "public.relation:audit_log",
        "public.routine:next_id()",
        "public.routine:stamp()",
        "constraint:entries.entries_log_fkey",
        "index:entries_next",
        "trigger:entries.entries_stamp",
        "policy:entries.entries_all",
        "view:logged",
    ] {
        assert!(objects.contains_key(key), "{key}: {:?}", objects.keys());
    }
    f.target()
        .batch_execute(
            "CREATE OR REPLACE FUNCTION public.next_id() RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 2'",
        )
        .unwrap();
    let d = f.command("verify");
    assert_eq!(d["outcome"], "fail", "{d}");
    assert!(
        d["drift"]["differences"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["object"] == "public.routine:next_id()" && x["change"] == "changed"),
        "{}",
        d["drift"]
    );
}

/// An extension a migration installs outside the managed scope is not
/// covered, as before #420, and its members follow it: the diagnostic names
/// the extension, not each routine and type it put in public.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn an_extension_installed_outside_the_scope_is_uncovered_as_one_object() {
    let f = Fixture::new();
    f.sql(
        "0001_initial.sql",
        "CREATE TABLE app.t (id int);\nCREATE EXTENSION hstore WITH SCHEMA public;\n",
    );
    let r = f.command("plan");
    assert_eq!(r["plan"]["candidate"]["outcome"], "unknown", "{r}");
    let coverage = diagnostic(&r, "DB_COVERAGE_INCOMPLETE").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(coverage["source"], "0001_initial.sql", "{coverage}");
    assert_eq!(
        names(&coverage["objects"]),
        ["extension:hstore"],
        "{coverage}"
    );
    assert!(!has_code(&r, "DB_OUTSIDE_SCOPE"), "{r}");
}

/// Two migrations of a single-schema history. It reaches every catalog query
/// whose SQL #420 changed.
const SINGLE_SCHEMA_HISTORY: [(&str, &str); 2] = [
    (
        "0001_initial.sql",
        "CREATE TABLE app.accounts (id integer PRIMARY KEY, email text NOT NULL UNIQUE, parent integer REFERENCES app.accounts(id), CHECK (id > 0));
CREATE INDEX accounts_email_lower ON app.accounts (lower(email)) WHERE email <> '';
CREATE TABLE app.events (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, account integer NOT NULL REFERENCES app.accounts(id) ON DELETE CASCADE);
CREATE VIEW app.account_emails AS SELECT id, email FROM app.accounts;
CREATE SEQUENCE app.counter;
CREATE FUNCTION app.touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER accounts_touch BEFORE UPDATE ON app.accounts FOR EACH ROW EXECUTE FUNCTION app.touch();
ALTER TABLE app.accounts ENABLE ROW LEVEL SECURITY;
CREATE POLICY accounts_all ON app.accounts USING (true);
GRANT SELECT ON app.account_emails TO PUBLIC;
",
    ),
    (
        "0002_created.sql",
        "ALTER TABLE app.accounts ADD COLUMN created timestamp DEFAULT now();",
    ),
];

/// A history without CREATE SCHEMA keeps exactly the catalog it had before
/// #420, so plans saved by earlier releases keep validating. The
/// fingerprints were recorded with ntnt 0.6.4 before #420 (81a5ad0). They
/// differ between PostgreSQL major versions (for example the default table
/// privileges gained MAINTAIN in 17), never within one. #430 left them
/// unchanged too: it covers kinds of objects this history does not use.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn single_schema_catalog_fingerprints_are_unchanged() {
    let mut f = Fixture::new();
    for (name, sql) in SINGLE_SCHEMA_HISTORY {
        f.sql(name, sql);
    }
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    let major = f
        .admin
        .query_one(
            "SELECT current_setting('server_version_num')::int / 10000",
            &[],
        )
        .unwrap()
        .get::<_, i32>(0);
    let empty = "e0b5e359882940c7b4bc8008309032618468ec05ea2b92f0435e3d4ae3ec82d7";
    let expected = match major {
        16 => [
            empty,
            "fa27beb077d616c4dc1ba83c0f922432668c5f0a4501b2012a457eed579b878d",
            "91c98d8aac0941393b1983539e57a22461e93321e80f732059ae9b5e755f3615",
        ],
        17 => [
            empty,
            "ace2b9aae2336edacbe65862d184d70af85f9dc489ef785562e3c765807234a0",
            "10e838513cc36a4e69753c906b42a05152998f7e1d661ee321626edcdd849e5f",
        ],
        18 => [
            empty,
            "d47d0d362be207d3759c1947cdea743a9511573519bb83dae68f667990f482b3",
            "7f7835ca0326767f0776785a3ce3386a3ea435c79263524d13a11d4d258e7423",
        ],
        other => panic!("no recorded fingerprints for PostgreSQL {other}"),
    };
    assert_eq!(
        r["plan"]["execution"]["prefix_fingerprints"],
        serde_json::json!(expected),
        "PostgreSQL {major}"
    );
    // Its values are restore-stable as stored (#460): the plan records the
    // canonicalization earlier releases did.
    assert_eq!(r["plan"]["binding"]["canonicalization_version"], 1, "{r}");
    // Nor did the plan or its binding gain a field.
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(
        keys(&r["plan"]),
        [
            "authorized",
            "automatic_safe",
            "binding",
            "candidate",
            "classification",
            "data_checks",
            "executable",
            "execution",
            "pending",
            "required_authority"
        ]
    );
    assert_eq!(
        keys(&r["plan"]["binding"]),
        [
            "adapter",
            "applied_count",
            "base_catalog_digest",
            "base_history_digest",
            "canonicalization_version",
            "database",
            "expected_base_digest",
            "format_version",
            "input_digest",
            "managed_schema",
            "policy_digest",
            "target",
            "target_name"
        ]
    );
    assert!(
        r["target"].get("history_schemas").is_none(),
        "{}",
        r["target"]
    );
}

/// #434: a policy whose expression calls a routine outside pg_catalog and the
/// managed scope depends on code `ntnt db` does not inspect, so it is
/// uncovered. The coverage query compared the policy's dependency with the
/// routine's own OID (the inner alias shadowed the policy's), so every policy
/// read as covered.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_policy_calling_a_routine_outside_the_scope_is_uncovered() {
    let f = Fixture::new();
    f.sql(
        "0001_rls.sql",
        "CREATE TABLE app.t(id int PRIMARY KEY); ALTER TABLE app.t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY t_read ON app.t USING (information_schema._pg_numeric_precision(23, -1) IS NOT NULL);",
    );
    let r = f.command("plan");
    assert_ne!(r["outcome"], "pass", "{r}");
    let d = r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "DB_COVERAGE_INCOMPLETE")
        .unwrap_or_else(|| panic!("no DB_COVERAGE_INCOMPLETE in {r}"));
    assert!(
        d["objects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o.as_str().unwrap().contains("t_read")),
        "{d}"
    );
}

/// A difference of `change` on `object` in a verify report.
fn drifted(r: &Value, object: &str, change: &str) -> bool {
    r["drift"]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["object"] == object && d["change"] == change)
}

/// Plan, approve and migrate the history in `f`, then verify it.
fn migrate_and_verify(f: &Fixture) -> Value {
    let plan = f.plan("plan.json");
    let applied = f.apply("plan.json", plan["plan_digest"].as_str());
    assert_eq!(applied["outcome"], "pass", "{applied}");
    let clean = f.command("verify");
    assert_eq!(clean["outcome"], "pass", "{clean}");
    assert_eq!(
        clean["catalog"]["uncovered"],
        serde_json::json!([]),
        "{clean}"
    );
    clean
}

/// #430 (pg-05): enums, domains and composite types, in the managed schema
/// and in a schema the history creates, are compared by definition like
/// tables. A history that uses them plans, migrates and verifies, columns of
/// those types are covered, and an out-of-band change to a type is drift on
/// that type.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn enums_domains_and_composite_types_are_compared_by_definition() {
    let f = Fixture::new();
    f.sql(
        "0001_types.sql",
        "CREATE TYPE app.order_status AS ENUM ('pending', 'paid', 'shipped');
CREATE TABLE app.orders (id int PRIMARY KEY, status app.order_status NOT NULL DEFAULT 'pending', history app.order_status[]);
CREATE DOMAIN app.email AS text CHECK (VALUE ~ '@');
CREATE TABLE app.contacts (id int PRIMARY KEY, email app.email NOT NULL);
CREATE TYPE app.address AS (street text, city text);
CREATE TABLE app.places (id int PRIMARY KEY, addr app.address);
CREATE SCHEMA billing;
CREATE DOMAIN billing.cents AS bigint NOT NULL DEFAULT 0 CHECK (VALUE >= 0);
CREATE TABLE app.invoices (id int PRIMARY KEY, total billing.cents);
",
    );
    let clean = migrate_and_verify(&f);
    let objects = clean["catalog"]["objects"].as_object().unwrap();
    for key in [
        "type:order_status",
        "type:email",
        "relation:address",
        "column:address.street",
        "column:orders.status",
        "column:orders.history",
        "column:contacts.email",
        "column:places.addr",
        "billing.type:cents",
        "column:invoices.total",
    ] {
        assert!(objects.contains_key(key), "{key}: {:?}", objects.keys());
    }
    // Enum labels are literals: reported by digest, as definitions are.
    assert_eq!(
        objects["type:order_status"]["labels"]["redacted"], true,
        "{}",
        objects["type:order_status"]
    );
    for (change, object, how) in [
        (
            "ALTER TYPE app.order_status ADD VALUE 'refunded'",
            "type:order_status",
            "changed",
        ),
        (
            "ALTER DOMAIN app.email DROP CONSTRAINT email_check; ALTER DOMAIN app.email ADD CONSTRAINT email_check CHECK (VALUE ~ '@.')",
            "type:email",
            "changed",
        ),
        (
            "ALTER DOMAIN billing.cents SET DEFAULT 1",
            "billing.type:cents",
            "changed",
        ),
        (
            "ALTER TYPE app.address ADD ATTRIBUTE zip text",
            "column:address.zip",
            "unexpected",
        ),
        (
            "REVOKE USAGE ON TYPE app.address FROM PUBLIC",
            "relation:address",
            "changed",
        ),
    ] {
        f.target().batch_execute(change).unwrap();
        let r = f.command("verify");
        assert_eq!(r["outcome"], "fail", "{change}: {r}");
        assert!(drifted(&r, object, how), "{change}: {}", r["drift"]);
    }
}

/// #430 (pg-04): a trusted extension installed in the managed schema is
/// covered by its name and version, and so are its members: types,
/// operators, operator classes and families, aggregates and casts. Indexes
/// and columns that use them are covered, citext's implicit casts do not
/// stop later migrations, and changing the version out of band is drift.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn trusted_extensions_in_the_managed_schema_are_covered_by_version() {
    let f = Fixture::new();
    // The #430 repro, `SCHEMA` without `WITH` included.
    f.sql(
        "0001_trgm.sql",
        "CREATE EXTENSION pg_trgm SCHEMA app;
CREATE TABLE app.products (id int PRIMARY KEY, name text NOT NULL);
CREATE INDEX products_name_trgm ON app.products USING gin (name app.gin_trgm_ops);
",
    );
    f.sql(
        "0002_citext.sql",
        "CREATE EXTENSION citext WITH SCHEMA app VERSION '1.4';
CREATE TABLE app.users (id int PRIMARY KEY, email app.citext NOT NULL UNIQUE);
",
    );
    f.sql(
        "0003_nick.sql",
        "ALTER TABLE app.users ADD COLUMN nick app.citext;\n",
    );
    let clean = migrate_and_verify(&f);
    let objects = clean["catalog"]["objects"].as_object().unwrap();
    for key in [
        "extension:pg_trgm",
        "extension:citext",
        "type:gtrgm",
        "type:citext",
        "index:products_name_trgm",
        "index:users_email_key",
        "column:users.email",
        "column:users.nick",
        "routine:max(app.citext)",
        "other:operator.%(text,text)",
        "other:operator.=(app.citext,app.citext)",
        "other:operator_class.gin_trgm_ops USING gin",
        "other:operator_class.citext_ops USING btree",
        "other:operator_class.citext_ops USING hash",
        "other:operator_family.citext_ops USING btree",
        "other:operator_family.citext_ops USING hash",
    ] {
        assert!(objects.contains_key(key), "{key}: {:?}", objects.keys());
    }
    // The installer owns the members; the extension's version covers them.
    assert_eq!(objects["type:citext"]["extension"], "citext");
    assert!(objects["type:citext"]["owner"].is_null());
    f.target()
        .batch_execute("ALTER EXTENSION citext UPDATE TO '1.5'")
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["outcome"], "fail", "{r}");
    assert!(drifted(&r, "extension:citext", "changed"), "{}", r["drift"]);
}

/// #430 (pg-03): an operator is keyed with its argument types, as a routine
/// is, so overloads no longer collide. One whose function is covered is
/// covered, and dropping an overload out of band is drift on that overload.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn overloaded_operators_have_distinct_keys() {
    let f = Fixture::new();
    f.sql(
        "0001_ops.sql",
        "CREATE FUNCTION app.eqi(a int, b int) RETURNS boolean LANGUAGE sql IMMUTABLE AS $$ SELECT a = b $$;
CREATE FUNCTION app.eqt(a text, b text) RETURNS boolean LANGUAGE sql IMMUTABLE AS $$ SELECT a = b $$;
CREATE OPERATOR app.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = app.eqi);
CREATE OPERATOR app.=== (LEFTARG = text, RIGHTARG = text, FUNCTION = app.eqt);
",
    );
    let clean = migrate_and_verify(&f);
    let objects = clean["catalog"]["objects"].as_object().unwrap();
    for key in [
        "other:operator.===(integer,integer)",
        "other:operator.===(text,text)",
    ] {
        assert!(objects.contains_key(key), "{key}: {:?}", objects.keys());
    }
    f.target()
        .batch_execute("DROP OPERATOR app.=== (text, text)")
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["outcome"], "fail", "{r}");
    assert!(
        drifted(&r, "other:operator.===(text,text)", "missing"),
        "{}",
        r["drift"]
    );
    assert!(
        !drifted(&r, "other:operator.===(integer,integer)", "missing"),
        "{}",
        r["drift"]
    );
}

/// #430 (pg-03): objects that still share a catalog key (a database-wide
/// default privilege and one in the managed schema, for the same role and
/// object type) make inspection ambiguous. The diagnostic names the key and
/// the migration that made them.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn colliding_catalog_keys_name_the_key_and_the_migration() {
    let f = Fixture::new();
    f.sql(
        "0001_acl.sql",
        "CREATE TABLE app.t (id int);
ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC;
ALTER DEFAULT PRIVILEGES IN SCHEMA app GRANT SELECT ON TABLES TO PUBLIC;
",
    );
    let r = f.command("plan");
    assert_ne!(r["outcome"], "pass", "{r}");
    let d = diagnostic(&r, "DB_CATALOG_AMBIGUOUS").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(d["source"], "0001_acl.sql", "{d}");
    let key = format!("other:default_acl.{}.r", f.scratch);
    assert_eq!(names(&d["objects"]), [key.as_str()], "{d}");
    assert!(
        d["next_action"].as_str().unwrap().contains("objects field"),
        "{d}"
    );
}

/// #430 (pg-06): EXCLUDE constraints are covered, with built-in operator
/// classes and with an extension's (btree_gist) installed in the managed
/// schema, and dropping one out of band is drift.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn exclusion_constraints_are_covered() {
    let f = Fixture::new();
    f.sql(
        "0001_bookings.sql",
        "CREATE TABLE app.bookings (id int PRIMARY KEY, room int NOT NULL, during tstzrange NOT NULL,
  CONSTRAINT bookings_no_overlap EXCLUDE USING gist (during WITH &&));
CREATE EXTENSION btree_gist WITH SCHEMA app;
CREATE TABLE app.rooms (id int PRIMARY KEY, room int NOT NULL, during tstzrange NOT NULL,
  CONSTRAINT rooms_no_overlap EXCLUDE USING gist (room WITH =, during WITH &&));
",
    );
    let clean = migrate_and_verify(&f);
    let objects = clean["catalog"]["objects"].as_object().unwrap();
    for key in [
        "constraint:bookings.bookings_no_overlap",
        "constraint:rooms.rooms_no_overlap",
    ] {
        assert_eq!(objects[key]["kind"], "x", "{key}: {:?}", objects.keys());
    }
    f.target()
        .batch_execute("ALTER TABLE app.bookings DROP CONSTRAINT bookings_no_overlap")
        .unwrap();
    let r = f.command("verify");
    assert_eq!(r["outcome"], "fail", "{r}");
    assert!(
        drifted(&r, "constraint:bookings.bookings_no_overlap", "missing"),
        "{}",
        r["drift"]
    );
}

/// What #430 leaves outside coverage is still named, with the migration
/// that made it: a range type is uncovered, and a custom implicit cast that
/// is not an extension's stops the next migration by name.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn range_types_and_custom_casts_are_refused_by_name() {
    let f = Fixture::new();
    f.sql(
        "0001_span.sql",
        "CREATE TYPE app.span AS RANGE (subtype = int4);\n",
    );
    let r = f.command("plan");
    assert_ne!(r["outcome"], "pass", "{r}");
    let coverage = diagnostic(&r, "DB_COVERAGE_INCOMPLETE").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(coverage["source"], "0001_span.sql", "{coverage}");
    assert!(
        names(&coverage["objects"]).contains(&"type:span"),
        "{coverage}"
    );
    f.sql(
        "0001_span.sql",
        "CREATE TYPE app.mood AS ENUM ('ok');
CREATE FUNCTION app.mood_text(app.mood) RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT 'x' $$;
CREATE CAST (app.mood AS text) WITH FUNCTION app.mood_text(app.mood) AS IMPLICIT;
",
    );
    f.sql("0002_next.sql", "CREATE TABLE app.t (id int);\n");
    let r = f.command("plan");
    assert_ne!(r["outcome"], "pass", "{r}");
    let cast = diagnostic(&r, "DB_CHECK_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(cast["source"], "0002_next.sql", "{cast}");
    assert_eq!(names(&cast["objects"]), ["cast:app.mood AS text"], "{cast}");
}

/// The same history with `public` as the managed schema, as many
/// applications have. Recorded with the ntnt 0.6.4 release binary, before
/// #430 changed the catalog queries.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn single_schema_catalog_fingerprints_are_unchanged_in_public() {
    let mut f = Fixture::with_schema("public");
    for (name, sql) in SINGLE_SCHEMA_HISTORY {
        f.sql(name, &sql.replace("app.", "public."));
    }
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    let major = f
        .admin
        .query_one(
            "SELECT current_setting('server_version_num')::int / 10000",
            &[],
        )
        .unwrap()
        .get::<_, i32>(0);
    let empty = "66b18e7c326d3809ac2689e4e29d0f148deba1b3866af541cfdc416f8dbf7a1a";
    let expected = match major {
        16 => [
            empty,
            "84fc02b092c3138b2066703bfac35f3b192e87620b31b4ea43a5ec0abb8ac18c",
            "75550a7d9fe10d0b536fe0a2dc72fa76baf7421d8596ee132a0aa3b1a2c215ec",
        ],
        17 => [
            empty,
            "fdb8c30aaa50a087cb0c2d2071a79675b6afd733b83ec69e9aa075d3dd3edb98",
            "ebe510bef74dec28b5bd22bb3ba8db6ed07c9697992e4e3a4f410b6717b73db8",
        ],
        18 => [
            empty,
            "ac1a4983271ecb6d86b8593814d8e5ef5acb62dd945baf96498887ad501b6d8f",
            "8420a1d8f099ea3ffcddb15d476b40615991713e2b8d8206e791fb143724a329",
        ],
        other => panic!("no recorded fingerprints for PostgreSQL {other}"),
    };
    assert_eq!(
        r["plan"]["execution"]["prefix_fingerprints"],
        serde_json::json!(expected),
        "PostgreSQL {major}"
    );
}

/// #430: checks, adoption checks included, may read tables whose columns
/// use the types the history covers (an enum, a domain, a composite type,
/// an extension's type in the managed schema), while citext's casts exist.
/// They still run no routine the history wrote: comparing a domain's values
/// does not evaluate its constraint, which here would advance a sequence.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_read_tables_with_columns_of_covered_types() {
    let f = Fixture::new();
    f.sql(
        "0001_types.sql",
        "CREATE EXTENSION citext WITH SCHEMA app;
CREATE SEQUENCE app.calls;
CREATE FUNCTION app.valid(t text) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN PERFORM nextval('app.calls'); RETURN position('@' in t) > 0; END $$;
CREATE DOMAIN app.email AS text CHECK (app.valid(VALUE));
CREATE TYPE app.order_status AS ENUM ('pending', 'paid');
CREATE TYPE app.address AS (street text, city text);
CREATE TABLE app.orders (id int PRIMARY KEY, status app.order_status NOT NULL, contact app.email, login app.citext, addr app.address);
",
    );
    f.sql(
        "0002_seed.sql",
        "INSERT INTO app.orders VALUES (1, 'paid', 'a@b', 'A', ROW('x', 'y'));\n",
    );
    std::fs::write(
        f.root.path().join("migrations/0002_seed.toml"),
        "[ensures]\npaid = \"SELECT EXISTS (SELECT 1 FROM app.orders WHERE status = 'paid' AND contact = 'a@b' AND contact <> 'b' AND login IS NOT NULL AND addr IS NOT NULL)\"\n",
    )
    .unwrap();
    let plan = f.plan("plan.json");
    let r = f.apply("plan.json", plan["plan_digest"].as_str());
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["assertions"]["executed"], 1, "{r}");
    // Only the seed INSERT coerced a value into the domain.
    let calls: i64 = f
        .target()
        .query_one("SELECT last_value FROM app.calls", &[])
        .unwrap()
        .get(0);
    assert_eq!(calls, 1);
    assert_eq!(f.command("verify")["outcome"], "pass");
}

/// The first migration of a #456 check-purity case: an authored function
/// that also advances a sequence, and a domain whose constraint calls it. A
/// sequence advance survives the rollback a refusal causes, so `is_called`
/// shows whether the function ran.
const CALLS_DOMAIN: &str = "CREATE SEQUENCE app.calls;
CREATE FUNCTION app.valid(t text) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN PERFORM nextval('app.calls'); RETURN position('@' in t) > 0; END $$;
CREATE DOMAIN app.email AS text CHECK (app.valid(VALUE));
";

/// Migrates `setup` after `CALLS_DOMAIN`, then a second migration whose
/// `ensures` holds `checks`. Returns the migrate report and whether
/// `app.valid` ran.
fn migrate_checks(setup: &str, checks: &[(&str, &str)]) -> (Value, bool) {
    let f = Fixture::new();
    f.sql("0001_types.sql", &format!("{CALLS_DOMAIN}{setup}"));
    f.sql("0002_checked.sql", "CREATE TABLE app.marker (id int);\n");
    let ensures: String = checks
        .iter()
        .map(|(name, sql)| format!("{name} = {sql:?}\n"))
        .collect();
    std::fs::write(
        f.root.path().join("migrations/0002_checked.toml"),
        format!("[ensures]\n{ensures}"),
    )
    .unwrap();
    let plan = f.plan("plan.json");
    let r = f.apply("plan.json", plan["plan_digest"].as_str());
    let ran = f
        .target()
        .query_one("SELECT is_called FROM app.calls", &[])
        .unwrap()
        .get(0);
    (r, ran)
}

/// #456 review: `check` is refused by name before it runs, the message
/// holding each of `named`, and `app.valid` never ran.
fn assert_check_refused(setup: &str, check: &str, named: &[&str]) {
    let (r, ran) = migrate_checks(setup, &[("nested", check)]);
    let d = diagnostic(&r, "DB_CHECK_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
    let message = d["message"].as_str().unwrap();
    for name in named {
        assert!(message.contains(name), "{name}: {d}");
    }
    assert_eq!(r["progress"][0]["state"], "committed", "{r}");
    assert_eq!(r["progress"][1]["state"], "failed", "{r}");
    assert_eq!(r["assertions"]["executed"].as_u64().unwrap_or(0), 0, "{r}");
    assert!(!ran, "app.valid ran: {r}");
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn materialized_view_refresh_expressions_are_not_check_reads() {
    let setup = "CREATE MATERIALIZED VIEW app.cached AS SELECT 'a@b'::app.email AS email WITH NO DATA;\n                 CREATE VIEW app.cached_view AS SELECT * FROM app.cached;";
    // A materialization's refresh query must not run during inspection or a
    // check against another table. The sequence also catches a rolled-back call.
    let (r, ran) = migrate_checks(
        setup,
        &[("empty", "SELECT NOT EXISTS (SELECT 1 FROM app.marker)")],
    );
    assert_eq!(r["outcome"], "pass", "{}", r["diagnostics"]);
    assert_eq!(r["assertions"]["executed"], 1);
    assert!(!ran);
    // PostgreSQL does not take SHARE on the materialization, even when
    // LOCK TABLE succeeds on a wrapping view. Never silently weaken the lock.
    for table in ["cached", "cached_view"] {
        let (r, ran) = migrate_checks(
            setup,
            &[(
                "empty",
                &format!("SELECT NOT EXISTS (SELECT 1 FROM app.{table})"),
            )],
        );
        let d = diagnostic(&r, "DB_CHECK_UNSUPPORTED")
            .unwrap_or_else(|| panic!("{}", r["diagnostics"]));
        assert!(d["message"].as_str().unwrap().contains("SHARE"), "{d}");
        assert_eq!(r["assertions"]["executed"].as_u64().unwrap_or(0), 0);
        assert_eq!(r["progress"][1]["state"], "failed");
        assert!(!ran);
    }
}

/// #456 review: comparing a column with a literal converts the literal to
/// the column's type, and each element of an array goes through its type's
/// input, domain constraints included. So a check that can read an array of
/// a domain whose constraint calls a routine the history wrote is refused
/// by name; so is one through a domain over that array, a constraint that
/// calls a volatile builtin, and one that uses an operator the history
/// wrote.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_refuse_arrays_of_domains_whose_constraints_call_history_code() {
    assert_check_refused(
        "CREATE TABLE app.orders (id int, emails app.email[]);\n",
        "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE emails = '{a@b}')",
        &[
            "table app.orders has column emails of type app.email[]",
            "domain app.email",
            "app.valid(text) (a routine the history wrote)",
        ],
    );
    assert_check_refused(
        "CREATE DOMAIN app.emails AS app.email[];\nCREATE TABLE app.orders (id int, emails app.emails);\n",
        "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE emails = '{a@b}')",
        &["column emails of type app.emails", "domain app.email,"],
    );
    assert_check_refused(
        "CREATE DOMAIN app.ticket AS text CHECK (nextval('app.calls') > 0);\nCREATE TABLE app.orders (id int, tickets app.ticket[]);\n",
        "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE tickets = '{x}')",
        &["domain app.ticket", "nextval(regclass) (a volatile function)"],
    );
    assert_check_refused(
        "CREATE FUNCTION app.same(a int, b int) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN PERFORM nextval('app.calls'); RETURN a = b; END $$;
CREATE OPERATOR app.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = app.same);
CREATE DOMAIN app.three AS int CHECK (VALUE OPERATOR(app.===) 3);
CREATE TABLE app.orders (id int, threes app.three[]);
",
        "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE threes = '{3}')",
        &["domain app.three", "app.same(integer,integer)"],
    );
}

/// #456 review: a composite's attributes go through their types' input too.
/// In an array a composite meets a literal like any element; as a column's
/// top-level type it meets one as an anonymous record, which PostgreSQL
/// rejects before any input runs, but the gate counts it anyway.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_refuse_composites_with_domains_whose_constraints_call_history_code() {
    let contact = "CREATE TYPE app.contact AS (email app.email, name text);\n";
    assert_check_refused(
        &format!("{contact}CREATE TABLE app.orders (id int, contact app.contact);\n"),
        "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE contact IS NULL)",
        &[
            "column contact of type app.contact",
            "domain app.email",
            "app.valid(text)",
        ],
    );
    assert_check_refused(
        &format!("{contact}CREATE TABLE app.orders (id int, contacts app.contact[]);\n"),
        "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE contacts = '{\"(a@b,x)\"}')",
        &["column contacts of type app.contact[]", "domain app.email"],
    );
}

/// #456 review: a top-level domain over such a composite is refused too.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_refuse_domains_over_composites_with_such_domains() {
    assert_check_refused(
        "CREATE TYPE app.contact AS (email app.email, name text);
CREATE DOMAIN app.known_contact AS app.contact CHECK (VALUE IS NOT NULL);
CREATE TABLE app.orders (id int, contact app.known_contact);
",
        "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE contact IS NULL)",
        &[
            "column contact of type app.known_contact",
            "domain app.email",
        ],
    );
}

/// #456 review: reading a view runs its conversions and operators. A view
/// that converts values to a domain whose constraint calls a routine the
/// history wrote, or that uses an operator the history wrote, is refused
/// by name, though the view calls no such function itself.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_refuse_views_that_convert_to_such_domains_or_use_history_operators() {
    let orders = "CREATE TABLE app.orders (id int, email text);\nINSERT INTO app.orders VALUES (1, 'a@b');\n";
    assert_check_refused(
        &format!("{orders}CREATE VIEW app.contacts AS SELECT id, email::app.email AS email FROM app.orders;\n"),
        "SELECT EXISTS (SELECT 1 FROM app.contacts WHERE email IS NOT NULL)",
        &[
            "view app.contacts converts values to app.email",
            "app.valid(text)",
        ],
    );
    assert_check_refused(
        &format!("{orders}CREATE FUNCTION app.same(a int, b int) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN PERFORM nextval('app.calls'); RETURN a = b; END $$;
CREATE OPERATOR app.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = app.same);
CREATE VIEW app.firsts AS SELECT id FROM app.orders WHERE id OPERATOR(app.===) 1;
"),
        "SELECT EXISTS (SELECT 1 FROM app.firsts WHERE id IS NOT NULL)",
        &[
            "view app.firsts uses operator app.===(integer,integer)",
            "app.same(integer,integer) (a routine the history wrote)",
        ],
    );
    // The planner may put an operator's negator in its place.
    assert_check_refused(
        &format!("{orders}CREATE FUNCTION app.differ(a int, b int) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN PERFORM nextval('app.calls'); RETURN a <> b; END $$;
CREATE OPERATOR app.!== (LEFTARG = int, RIGHTARG = int, FUNCTION = app.differ);
CREATE OPERATOR app.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = int4eq, NEGATOR = !==);
CREATE VIEW app.others AS SELECT id FROM app.orders WHERE NOT (id OPERATOR(app.===) 2);
"),
        "SELECT EXISTS (SELECT 1 FROM app.others WHERE id IS NOT NULL)",
        &["which the planner may replace with app.!==(integer,integer)", "app.differ(integer,integer)"],
    );
    // Builtins that convert to a type given at run time record no
    // dependency on it.
    assert_check_refused(
        &format!("{orders}CREATE VIEW app.valid_emails AS SELECT id, pg_input_is_valid(email, 'app.email') AS ok FROM app.orders;\n"),
        "SELECT EXISTS (SELECT 1 FROM app.valid_emails WHERE ok)",
        &["view app.valid_emails calls pg_input_is_valid(text,text)"],
    );
    assert_check_refused(
        "CREATE TABLE app.people (id int, email app.email);
CREATE VIEW app.imports AS SELECT (json_populate_record(p, '{\"email\": \"a@b\"}')).email AS email FROM app.people p;
",
        "SELECT NOT EXISTS (SELECT 1 FROM app.imports WHERE email IS NULL)",
        &["view app.imports calls json_populate_record(anyelement,json,boolean)"],
    );
}

/// #456 review: what stays allowed. A literal compared with a column of a
/// domain, or of a domain over it, is converted to the base type, so the
/// constraint never runs, whatever it calls; a view may compare one too.
/// An array of a domain whose constraint uses only builtins (a regular
/// expression) is allowed: its elements' constraint runs and passes.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_run_with_plain_domains_and_builtin_only_nested_domains() {
    let (r, ran) = migrate_checks(
        "CREATE DOMAIN app.address AS text CHECK (VALUE ~ '@');
CREATE DOMAIN app.primary_email AS app.email;
CREATE TYPE app.copy AS (address app.address, name text);
CREATE TABLE app.orders (id int, contact app.email, backup app.primary_email, cc app.address[], copies app.copy[]);
CREATE VIEW app.recent AS SELECT id, contact FROM app.orders WHERE contact <> 'x';
",
        &[
            (
                "plain",
                "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE contact = 'a@b' OR backup = 'c@d')",
            ),
            (
                "regex",
                "SELECT NOT EXISTS (SELECT 1 FROM app.orders WHERE cc = '{a@b}' OR copies = '{\"(c@d,x)\"}')",
            ),
            (
                "view",
                "SELECT NOT EXISTS (SELECT 1 FROM app.recent WHERE contact = 'a@b')",
            ),
        ],
    );
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["assertions"]["executed"], 3, "{r}");
    assert!(!ran, "app.valid ran: {r}");
}

/// #456: the data of the tester's j3 case, a citext column holding
/// 'Admin@example.com', with a domain over citext, a citext array and an
/// enum beside it.
const CITEXT_USERS: &str = "CREATE EXTENSION citext WITH SCHEMA app;
CREATE DOMAIN app.email AS app.citext;
CREATE TYPE app.role AS ENUM ('admin', 'member');
CREATE TABLE app.users (id int PRIMARY KEY, email app.citext NOT NULL UNIQUE, contact app.email, aliases app.citext[], role app.role NOT NULL DEFAULT 'member');
INSERT INTO app.users VALUES (1, 'Admin@example.com', 'Admin@example.com', '{Admin@example.com}', 'admin');
";

/// Migrates `CITEXT_USERS` and `setup`, then a second migration whose
/// `ensures` holds `checks`. Returns the plan and the migrate report.
fn citext_checks(setup: &str, checks: &[(&str, &str)]) -> (Value, Value) {
    let f = Fixture::new();
    f.sql("0001_users.sql", &format!("{CITEXT_USERS}{setup}"));
    f.sql("0002_checked.sql", "CREATE TABLE app.marker (id int);\n");
    let ensures: String = checks
        .iter()
        .map(|(name, sql)| format!("{name} = {sql:?}\n"))
        .collect();
    std::fs::write(
        f.root.path().join("migrations/0002_checked.toml"),
        format!("[ensures]\n{ensures}"),
    )
    .unwrap();
    let plan = f.plan("plan.json");
    let r = f.apply("plan.json", plan["plan_digest"].as_str());
    (plan, r)
}

/// #456: checks resolve operators with search_path=pg_catalog, so on the
/// j3 data `email = 'admin@example.com'` compared case-sensitive text and
/// passed where the application's citext `=` finds the account. Such a
/// comparison is refused by name before any check runs, and `plan` warns:
/// on a citext column, through a domain over citext as a scalar
/// subquery's output, on an enum the history gave its own `=`, on an
/// integer column the history gave an `=(integer,integer)` (an application
/// whose path lists `app` first uses it), and on a table's whole row
/// (`users = users`) under an `=` the history wrote for its row type.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_refuse_comparisons_the_application_makes_with_another_operator() {
    for (setup, check, named) in [
        (
            "",
            "SELECT NOT EXISTS (SELECT 1 FROM app.users WHERE email = 'admin@example.com')",
            &[
                "Check no_admin_account ([ensures]) compares column email of app.users (type app.citext) with =",
                "app.=(app.citext,app.citext)",
                "search_path=pg_catalog",
            ][..],
        ),
        (
            "",
            "SELECT (SELECT contact FROM app.users WHERE id = 1) <> 'admin@example.com'",
            &[
                "compares column contact of app.users (type app.email, a domain over app.citext) with <>",
                "app.<>(app.citext,app.citext)",
            ][..],
        ),
        (
            "CREATE FUNCTION app.role_eq(app.role, app.role) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT $1::text = $2::text';
CREATE OPERATOR app.= (LEFTARG = app.role, RIGHTARG = app.role, FUNCTION = app.role_eq);
",
            "SELECT EXISTS (SELECT 1 FROM app.users WHERE role = 'admin')",
            &["compares column role of app.users (type app.role) with =", "app.=(app.role,app.role)"][..],
        ),
        (
            "CREATE FUNCTION app.int_eq(integer, integer) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT $1 <> $2';
CREATE OPERATOR app.= (LEFTARG = integer, RIGHTARG = integer, FUNCTION = app.int_eq);
",
            "SELECT EXISTS (SELECT 1 FROM app.users WHERE id = 1)",
            &["compares column id of app.users (type integer) with =", "app.=(integer,integer)"][..],
        ),
        // #457 review: a computed operand meets the operator too, by the
        // columns it is computed from and by what computes it.
        (
            "CREATE FUNCTION app.int_eq(integer, integer) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT $1 <> $2';
CREATE OPERATOR app.= (LEFTARG = integer, RIGHTARG = integer, FUNCTION = app.int_eq);
",
            "SELECT EXISTS (SELECT 1 FROM app.users WHERE id + 1 = 2)",
            &[
                "compares column id of app.users (type integer) with =",
                "compares id + ? over app.users with =, and pg_catalog's + can give it type integer, which app.=(integer,integer) takes",
            ][..],
        ),
        (
            "CREATE FUNCTION app.count_eq(bigint, integer) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT $1 <> $2';
CREATE OPERATOR app.= (LEFTARG = bigint, RIGHTARG = integer, FUNCTION = app.count_eq);
",
            "SELECT count(*) = 0 FROM app.users WHERE id < 0",
            &["compares count(*) over app.users with =, and count(*) can give it type bigint, which app.=(bigint,integer) takes"][..],
        ),
        (
            "CREATE FUNCTION app.users_eq(app.users, app.users) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT false';
CREATE OPERATOR app.= (LEFTARG = app.users, RIGHTARG = app.users, FUNCTION = app.users_eq);
",
            "SELECT NOT EXISTS (SELECT 1 FROM app.users WHERE NOT (users = users))",
            &["compares column users of app.users (type app.users) with =", "app.=(app.users,app.users)"][..],
        ),
    ] {
        let (plan, r) = citext_checks(setup, &[("no_admin_account", check)]);
        let warning = &plan["plan"]["check_warnings"][0];
        assert_eq!(warning["code"], "CHECK_OPERATOR_MISMATCH", "{plan}");
        assert_eq!(warning["source"], "0002_checked.sql", "{plan}");
        assert_eq!(warning["check"], "no_admin_account", "{plan}");
        assert_eq!(warning["relation"], "app.users", "{plan}");
        let d = diagnostic(&r, "DB_CHECK_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
        for name in named {
            assert!(d["message"].as_str().unwrap().contains(name), "{name}: {d}");
        }
        assert_eq!(d["objects"], serde_json::json!(["relation:users"]), "{d}");
        assert_eq!(d["source"], "0002_checked.sql", "{d}");
        assert!(
            d["next_action"].as_str().unwrap().contains("in a view that a migration creates"),
            "{d}"
        );
        assert_eq!(r["progress"][0]["state"], "committed", "{r}");
        assert_eq!(r["progress"][1]["state"], "failed", "{r}");
        assert_eq!(r["assertions"]["executed"].as_u64().unwrap_or(0), 0, "{r}");
    }
}

/// #457 review: a column whose type the history created outside the
/// managed scope, which inspection covers by its key, does not stop the
/// checks that read its table: an enum, an array of one and a composite
/// type in `public`.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_read_columns_of_types_the_history_created_outside_the_scope() {
    let (plan, r) = citext_checks(
        "CREATE TYPE public.mood AS ENUM ('ok', 'sad');
CREATE TYPE public.pair AS (a integer, b integer);
CREATE TABLE app.items (id integer, mood public.mood, moods public.mood[], pair public.pair);
",
        &[(
            "items_set",
            "SELECT NOT EXISTS (SELECT 1 FROM app.items WHERE mood IS NULL AND moods IS NULL AND pair IS NULL)",
        )],
    );
    assert!(plan["plan"]["check_warnings"].is_null(), "{plan}");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["assertions"]["executed"], 1, "{r}");
}

/// #456: a comparison on a builtin-typed column of a table that also has
/// citext columns, citext read with IS NULL, count(*) or GROUP BY, a citext
/// array (whose `=` compares elements with citext's default operator class
/// either way) and an enum compared with a literal all run, and pass.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_compare_builtin_columns_and_read_citext_without_comparing_it() {
    let (plan, r) = citext_checks(
        "",
        &[
            ("by_id", "SELECT EXISTS (SELECT 1 FROM app.users WHERE id = 1)"),
            ("no_null_email", "SELECT NOT EXISTS (SELECT 1 FROM app.users WHERE email IS NULL)"),
            ("one_user", "SELECT (SELECT count(*) FROM app.users) = 1"),
            (
                "unique_emails",
                "SELECT NOT EXISTS (SELECT email FROM app.users GROUP BY email HAVING count(*) > 1)",
            ),
            (
                "admin_alias",
                "SELECT EXISTS (SELECT 1 FROM app.users WHERE aliases = '{admin@example.com}')",
            ),
            ("has_admin", "SELECT EXISTS (SELECT 1 FROM app.users WHERE role = 'admin')"),
        ],
    );
    assert!(plan["plan"]["check_warnings"].is_null(), "{plan}");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["assertions"]["executed"], 6, "{r}");
}

/// #456: the documented way to compare a citext column. A view a migration
/// creates keeps citext's `=`, so a check of the view sees what the
/// application sees and fails on the j3 data.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_view_keeps_the_application_operator_for_checks() {
    let (plan, r) = citext_checks(
        "CREATE VIEW app.admin_accounts AS SELECT id FROM app.users WHERE email = 'admin@example.com';\n",
        &[("no_admin_account", "SELECT NOT EXISTS (SELECT 1 FROM app.admin_accounts)")],
    );
    assert!(plan["plan"]["check_warnings"].is_null(), "{plan}");
    assert!(diagnostic(&r, "DB_CHECK_FAILED").is_some(), "{r}");
    assert_eq!(r["assertions"]["executed"], 1, "{r}");
    assert_eq!(r["assertions"]["checks"][0]["outcome"], "fail", "{r}");
}

/// #456: a check must not read a view, directly or through another view,
/// that calls a builtin that writes or takes locks. pg_depend records no
/// builtin, so the views' stored queries are read. The refusal names the
/// check, the view and the function, and the sequence shows the check never
/// ran: an advance survives the rollback.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_refuse_views_that_call_builtins_that_write_or_lock() {
    for (views, named) in [
        (
            "CREATE VIEW app.next_ids AS SELECT pg_catalog.nextval('app.ids') AS id;\n",
            &["Check ids ([ensures]) reads view app.next_ids, which calls nextval(regclass)"][..],
        ),
        (
            "CREATE VIEW app.inner_ids AS SELECT pg_catalog.nextval('app.ids') AS id;
CREATE VIEW app.next_ids AS SELECT id FROM app.inner_ids;
",
            &["reads view app.inner_ids, which calls nextval(regclass)"][..],
        ),
        (
            "CREATE VIEW app.next_ids AS SELECT pg_catalog.pg_try_advisory_xact_lock(1) AS locked, pg_catalog.setval('app.ids', 5) AS id;\n",
            &["pg_try_advisory_xact_lock(bigint)", "setval(regclass,bigint)"][..],
        ),
    ] {
        let f = Fixture::new();
        f.sql("0001_views.sql", &format!("CREATE SEQUENCE app.ids;\n{views}"));
        f.sql("0002_checked.sql", "CREATE TABLE app.marker (id int);\n");
        std::fs::write(
            f.root.path().join("migrations/0002_checked.toml"),
            "[ensures]\nids = \"SELECT (SELECT count(*) FROM app.next_ids) = 1\"\n",
        )
        .unwrap();
        let plan = f.plan("plan.json");
        assert_eq!(plan["plan"]["check_warnings"][0]["code"], "CHECK_VIEW_WRITES", "{plan}");
        let r = f.apply("plan.json", plan["plan_digest"].as_str());
        let d = diagnostic(&r, "DB_CHECK_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
        for name in named {
            assert!(d["message"].as_str().unwrap().contains(name), "{name}: {d}");
        }
        assert!(d["next_action"].as_str().unwrap().contains("underlying tables"), "{d}");
        assert_eq!(r["progress"][1]["state"], "failed", "{r}");
        assert_eq!(r["assertions"]["executed"].as_u64().unwrap_or(0), 0, "{r}");
        let called: bool = f
            .target()
            .query_one("SELECT is_called FROM app.ids", &[])
            .unwrap()
            .get(0);
        assert!(!called, "the check ran: {r}");
    }
}

/// #456: volatile builtins that change nothing stay allowed in views checks
/// read.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn checks_read_views_that_call_volatile_builtins_that_change_nothing() {
    let f = Fixture::new();
    f.sql(
        "0001_views.sql",
        "CREATE VIEW app.dice AS SELECT pg_catalog.random() AS r, pg_catalog.clock_timestamp() AS c, pg_catalog.now() AS t, pg_catalog.gen_random_uuid() AS u;\n",
    );
    std::fs::write(
        f.root.path().join("migrations/0001_views.toml"),
        "[ensures]\none_row = \"SELECT (SELECT count(*) FROM app.dice) = 1\"\n",
    )
    .unwrap();
    let plan = f.plan("plan.json");
    assert!(plan["plan"]["check_warnings"].is_null(), "{plan}");
    let r = f.apply("plan.json", plan["plan_digest"].as_str());
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["assertions"]["executed"], 1, "{r}");
}

/// #456: PostgreSQL cannot use an enum value in the transaction that added
/// it (SQLSTATE 55P04). A migration that adds a value to an existing type
/// and uses it fails with DB_ENUM_VALUE_UNCOMMITTED naming the migration
/// and both statements. Replay commits each migration as the target does
/// (#430), so it fails at plan on every major, as `migrate` would; 17 and
/// later used to accept it in replay, whose one transaction had created
/// the type too.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn enum_values_used_in_the_transaction_that_added_them_are_named() {
    let f = Fixture::new();
    f.sql(
        "0001_orders.sql",
        "CREATE TYPE app.order_status AS ENUM ('pending', 'paid');
CREATE TABLE app.orders (id int PRIMARY KEY, status app.order_status NOT NULL DEFAULT 'pending');
",
    );
    f.sql(
        "0002_archived.sql",
        "ALTER TYPE app.order_status ADD VALUE 'archived';\nINSERT INTO app.orders VALUES (1, 'archived');\n",
    );
    let r = f.command("plan");
    assert_ne!(r["outcome"], "pass", "{r}");
    let d = diagnostic(&r, "DB_ENUM_VALUE_UNCOMMITTED").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(d["source"], "0002_archived.sql", "{d}");
    let message = d["message"].as_str().unwrap();
    assert!(message.starts_with("Statement 2 uses an enum value that ALTER TYPE ... ADD VALUE added in the same transaction (SQLSTATE 55P04). This migration adds an enum value in statement 1."), "{d}");
    let next = d["next_action"].as_str().unwrap();
    assert!(
        next.contains(
            "put ALTER TYPE ... ADD VALUE in its own migration and use the value in a later one"
        ),
        "{d}"
    );
    // Replay commits each migration (#430): splitting fixes plan on 16 too,
    // as enum_values_added_by_an_earlier_migration shows.
    assert!(
        next.contains("fixes plan and migrate alike, on PostgreSQL 16 too"),
        "{d}"
    );
    assert!(!next.contains("fixes migrate but not plan"), "{d}");
}

/// #456: a value added in one migration and used in a later one plans,
/// migrates and verifies on every major. Replay commits each migration as
/// the target does (#430); on 16 it used to fail with
/// DB_ENUM_VALUE_UNCOMMITTED, because its one transaction added the value.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn enum_values_added_by_an_earlier_migration() {
    let f = Fixture::new();
    f.sql(
        "0001_orders.sql",
        "CREATE TYPE app.order_status AS ENUM ('pending', 'paid');
CREATE TABLE app.orders (id int PRIMARY KEY, status app.order_status NOT NULL DEFAULT 'pending');
",
    );
    let first = f.plan("plan1.json");
    let r = f.apply("plan1.json", first["plan_digest"].as_str());
    assert_eq!(r["outcome"], "pass", "{r}");
    f.sql(
        "0002_archived.sql",
        "ALTER TYPE app.order_status ADD VALUE 'archived';\n",
    );
    f.sql(
        "0003_default.sql",
        "ALTER TABLE app.orders ALTER COLUMN status SET DEFAULT 'archived';\n",
    );
    let plan = f.plan("plan2.json");
    let r = f.apply("plan2.json", plan["plan_digest"].as_str());
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(f.command("verify")["outcome"], "pass");
}
// #430: PostgreSQL replay commits each migration on scratch, in a transaction
// set up as the target's, then cleans scratch up. These tests drive the real
// CLI against the fixture's scratch database.

/// A superuser session on `f`'s scratch database.
fn scratch_admin(f: &Fixture) -> Client {
    let mut config = admin_config();
    config.dbname(&f.scratch);
    config.connect(NoTls).unwrap()
}

/// `public`'s owner, privileges and comment, in a scratch database.
const PUBLIC_STATE: &str = "SELECT pg_get_userbyid(nspowner)||' '||coalesce(nspacl::text,'-')||' '||coalesce(obj_description(oid,'pg_namespace'),'-') FROM pg_namespace WHERE nspname='public'";

fn public_state(f: &Fixture) -> String {
    scratch_admin(f)
        .query_one(PUBLIC_STATE, &[])
        .unwrap()
        .get(0)
}

/// What `f`'s scratch holds beyond the empty stock database it was: the
/// emptiness check's conditions (no schemas but `public`, nothing in it, no
/// extensions but plpgsql, no event triggers or default privileges), large
/// objects, publications, casts, languages and transforms, database and role
/// settings, privileges (compared as sets, so an explicit default is none)
/// and comments, the role's comment and memberships, and a `public` that
/// differs from `public_before`. Empty when scratch is clean.
fn scratch_leftovers(f: &Fixture, public_before: &str) -> Vec<String> {
    let sql = format!(
        r#"SELECT x FROM (
 SELECT 'schema '||nspname AS x FROM pg_namespace WHERE nspname NOT IN ('public','information_schema') AND nspname NOT LIKE 'pg\_%'
 UNION ALL SELECT 'relation public.'||c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'routine public.'||p.proname FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname='public'
 UNION ALL SELECT 'type public.'||t.typname FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'operator public.'||o.oprname FROM pg_operator o JOIN pg_namespace n ON n.oid=o.oprnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'operator class public.'||o.opcname FROM pg_opclass o JOIN pg_namespace n ON n.oid=o.opcnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'operator family public.'||o.opfname FROM pg_opfamily o JOIN pg_namespace n ON n.oid=o.opfnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'collation public.'||c.collname FROM pg_collation c JOIN pg_namespace n ON n.oid=c.collnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'conversion public.'||c.conname FROM pg_conversion c JOIN pg_namespace n ON n.oid=c.connamespace WHERE n.nspname='public'
 UNION ALL SELECT 'text search configuration public.'||c.cfgname FROM pg_ts_config c JOIN pg_namespace n ON n.oid=c.cfgnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'text search dictionary public.'||c.dictname FROM pg_ts_dict c JOIN pg_namespace n ON n.oid=c.dictnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'text search parser public.'||c.prsname FROM pg_ts_parser c JOIN pg_namespace n ON n.oid=c.prsnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'text search template public.'||c.tmplname FROM pg_ts_template c JOIN pg_namespace n ON n.oid=c.tmplnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'statistics public.'||x.stxname FROM pg_statistic_ext x JOIN pg_namespace n ON n.oid=x.stxnamespace WHERE n.nspname='public'
 UNION ALL SELECT 'language '||lanname FROM pg_language WHERE oid>=16384
 UNION ALL SELECT 'transform '||trftype::regtype||' '||trflang FROM pg_transform WHERE oid>=16384
 UNION ALL SELECT 'role comment '||shobj_description(datdba,'pg_authid') FROM pg_database WHERE datname=current_database() AND shobj_description(datdba,'pg_authid') IS NOT NULL
 UNION ALL SELECT 'membership '||m.roleid::regrole||' '||m.member::regrole FROM pg_auth_members m, pg_database d WHERE d.datname=current_database() AND d.datdba IN (m.roleid, m.member)
 UNION ALL SELECT 'extension '||extname FROM pg_extension WHERE extname<>'plpgsql'
 UNION ALL SELECT 'event trigger '||evtname FROM pg_event_trigger
 UNION ALL SELECT 'default privileges '||oid FROM pg_default_acl
 UNION ALL SELECT 'large object '||oid FROM pg_largeobject_metadata
 UNION ALL SELECT 'publication '||pubname FROM pg_publication
 UNION ALL SELECT 'cast '||castsource::regtype||' AS '||casttarget::regtype FROM pg_cast WHERE oid>=16384
 UNION ALL SELECT 'setting '||array_to_string(s.setconfig, ',') FROM pg_db_role_setting s
   WHERE s.setdatabase=(SELECT oid FROM pg_database WHERE datname=current_database()) OR s.setrole=(SELECT datdba FROM pg_database WHERE datname=current_database())
 UNION ALL SELECT 'database '||datconnlimit||' '||coalesce(shobj_description(oid,'pg_database'),'-')||CASE WHEN acl THEN ' '||datacl::text ELSE '' END FROM (
   SELECT d.*, EXISTS (SELECT * FROM aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) EXCEPT SELECT * FROM aclexplode(acldefault('d', d.datdba)))
    OR EXISTS (SELECT * FROM aclexplode(acldefault('d', d.datdba)) EXCEPT SELECT * FROM aclexplode(coalesce(d.datacl, acldefault('d', d.datdba)))) AS acl
   FROM pg_database d WHERE d.datname=current_database()) d
   WHERE datconnlimit<>-1 OR shobj_description(oid,'pg_database') IS NOT NULL OR acl
 UNION ALL SELECT 'public '||state FROM ({PUBLIC_STATE}) p(state) WHERE state IS DISTINCT FROM $1
 UNION ALL SELECT 'no public' WHERE NOT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname='public')
) q ORDER BY 1"#
    );
    scratch_admin(f)
        .query(&sql, &[&public_before])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

/// Run `plan` with `--out name`, approve and migrate it, then verify.
fn plan_migrate_verify(f: &Fixture, name: &str) {
    let plan = f.plan(name);
    let applied = f.apply(name, plan["plan_digest"].as_str());
    assert_eq!(applied["outcome"], "pass", "{applied}");
    let verify = f.command("verify");
    assert_eq!(verify["outcome"], "pass", "{verify}");
}

/// Add `limits` to the fixture's manifest.
fn with_limits(f: &Fixture, limits: &str) {
    let path = f.root.path().join("ntnt.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        path,
        format!("{manifest}\n[databases.app.limits]\n{limits}\n"),
    )
    .unwrap();
}

fn spawn_plan(f: &Fixture) -> std::process::Child {
    f.process("plan")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

fn report(child: std::process::Child) -> Value {
    let output = child.wait_with_output().unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
}

/// Poll `query` (one boolean) on `f`'s scratch database until it holds.
/// Fail with the child's output if the child exits first; the deadline only
/// bounds a hang, the server's too (`Probe`).
fn wait_for(f: &Fixture, query: &str, child: &mut std::process::Child, what: &str) {
    let probe = Probe::new(f);
    let deadline = std::time::Instant::now() + LOCK_WAIT_DEADLINE;
    loop {
        match probe.holds(query, deadline) {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                let _ = child.kill();
                panic!("{what}: {e}");
            }
        }
        if child.try_wait().unwrap().is_some() {
            panic!("{what}: the plan exited first: {}", report_of(child));
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("{what}: not reached within {LOCK_WAIT_DEADLINE:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// What an exited child wrote.
fn report_of(child: &mut std::process::Child) -> String {
    use std::io::Read;
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut out);
    }
    out
}

/// #430 (the tester's x_evo_enum stages): a value `ALTER TYPE ... ADD VALUE`
/// adds in one migration can be used by the next on every supported major.
/// PostgreSQL 16 forbids using it in the transaction that added it, which
/// used to be the whole replay. A migration that adds a value and uses it
/// in a column default fails at plan with DB_ENUM_VALUE_UNCOMMITTED, as the
/// target raises SQLSTATE 55P04, also on 17 and 18, where a type created in
/// the same transaction used to hide it.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn an_enum_value_added_by_one_migration_can_be_used_by_the_next() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_orders.sql",
        "CREATE TYPE app.order_status AS ENUM ('pending', 'paid', 'shipped');\nCREATE TABLE app.orders (id int PRIMARY KEY, status app.order_status NOT NULL DEFAULT 'pending');",
    );
    f.sql(
        "0002_refunded.sql",
        "ALTER TYPE app.order_status ADD VALUE 'refunded';",
    );
    plan_migrate_verify(&f, "plan-1.json");
    let same = "ALTER TYPE app.order_status ADD VALUE 'archived' AFTER 'shipped';\nALTER TABLE app.orders ALTER COLUMN status SET DEFAULT 'archived';";
    f.sql("0003_archived_default.sql", same);
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_ENUM_VALUE_UNCOMMITTED").unwrap_or_else(|| panic!("{r}"));
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("This migration adds an enum value in statement 1."),
        "{d}"
    );
    assert_eq!(d["source"], "0003_archived_default.sql", "{d}");
    assert_ne!(r["outcome"], "pass", "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    // The target refuses the same script in a migration's transaction.
    let mut target = f.target();
    let mut tx = target.transaction().unwrap();
    let error = tx.batch_execute(same).unwrap_err();
    assert_eq!(error.code().map(|c| c.code()), Some("55P04"), "{error}");
    drop(tx);
    std::fs::remove_file(f.root.path().join("migrations/0003_archived_default.sql")).unwrap();
    f.sql(
        "0003_archived.sql",
        "ALTER TYPE app.order_status ADD VALUE 'archived' AFTER 'shipped';",
    );
    f.sql(
        "0004_archived_default.sql",
        "ALTER TABLE app.orders ALTER COLUMN status SET DEFAULT 'archived';",
    );
    plan_migrate_verify(&f, "plan-2.json");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #430: a deferred constraint a migration violates fails that migration at
/// plan, as its commit fails on the target.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_deferred_constraint_violation_fails_at_plan() {
    let f = Fixture::new();
    let public = public_state(&f);
    let create = "CREATE TABLE app.codes (code text, CONSTRAINT codes_unique UNIQUE (code) DEFERRABLE INITIALLY DEFERRED);";
    let seed = "INSERT INTO app.codes VALUES ('a'), ('a');";
    f.sql("0001_codes.sql", create);
    f.sql("0002_seed.sql", seed);
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_POSTGRES").unwrap_or_else(|| panic!("{r}"));
    assert!(
        d["message"].as_str().unwrap().contains("SQLSTATE 23505"),
        "{d}"
    );
    assert_eq!(d["source"], "0002_seed.sql", "{d}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    let mut target = f.target();
    target.batch_execute(create).unwrap();
    let error = target
        .batch_execute(&format!("BEGIN; {seed} COMMIT"))
        .unwrap_err();
    assert_eq!(error.code().map(|c| c.code()), Some("23505"), "{error}");
}

/// #430: whatever a plan's outcome, scratch is as empty afterwards as before:
/// after success, after an error in a later migration, a refusal or a
/// coverage failure, with objects of the kinds a history can create as the
/// scratch role (in schemas it creates and in `public`), and after changes
/// to `public` itself, which cleanup restores, renamed or dropped included.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn scratch_is_empty_after_every_plan() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int PRIMARY KEY);");
    for (sql, expected) in [
        (
            "CREATE TYPE app.mood AS ENUM ('ok'); CREATE DOMAIN app.positive AS int CHECK (VALUE > 0);
             CREATE TYPE app.pair AS (a int, b text); CREATE SEQUENCE app.s; SELECT nextval('app.s');
             CREATE FUNCTION app.f() RETURNS int LANGUAGE sql AS 'SELECT 1';
             ALTER TABLE app.t ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON app.t TO CURRENT_USER USING (true);
             CREATE EXTENSION citext WITH SCHEMA app; CREATE EXTENSION pg_trgm WITH SCHEMA app;
             CREATE EXTENSION btree_gist WITH SCHEMA app;
             CREATE TABLE public.audit (id int, mood app.mood);",
            Some("pass"),
        ),
        ("CREATE TABLE app.u (id int); SELECT 1/0;", Some("DB_POSTGRES")),
        (
            "DO $$ BEGIN EXECUTE 'CREATE SCHEMA _ntnt'; END $$;",
            Some("DB_OUTSIDE_SCOPE"),
        ),
        (
            "CREATE TYPE app.span AS RANGE (subtype = int4);",
            Some("DB_COVERAGE_INCOMPLETE"),
        ),
        (
            "CREATE TYPE app.pair AS (a int, b text); CREATE CAST (app.pair AS text) WITH INOUT;
             SELECT pg_catalog.lo_create(0); CREATE PUBLICATION ntnt_replay_pub FOR TABLE app.t;
             ALTER DEFAULT PRIVILEGES IN SCHEMA app GRANT SELECT ON TABLES TO PUBLIC;
             CREATE TEMPORARY TABLE scratch_notes (id int) ON COMMIT PRESERVE ROWS;",
            None,
        ),
        (
            "GRANT CREATE ON SCHEMA public TO PUBLIC; COMMENT ON SCHEMA public IS 'changed by a migration';
             CREATE TABLE public.notes (id int);",
            Some("pass"),
        ),
        (
            "ALTER SCHEMA public RENAME TO old_public; CREATE SCHEMA public; CREATE TABLE public.fresh (id int);",
            None,
        ),
        ("DROP SCHEMA public;", None),
        (
            "ALTER SCHEMA public OWNER TO CURRENT_USER; CREATE TABLE public.mine (id int);",
            None,
        ),
    ] {
        f.sql("0002_case.sql", sql);
        let r = f.command("plan");
        match expected {
            Some("pass") => assert_eq!(r["outcome"], "pass", "{sql}: {r}"),
            Some(code) => assert!(has_code(&r, code), "{sql}: {r}"),
            None => {}
        }
        assert_eq!(r["scratch"]["cleanup"], "pass", "{sql}: {r}");
        assert_eq!(
            scratch_leftovers(&f, &public),
            Vec::<String>::new(),
            "{sql}: {r}"
        );
    }
}

/// #430: a replayed migration commits on scratch, so a change cleanup could
/// not undo is refused before it commits: a new password (also one an
/// exception block rolled back, which PostgreSQL still counts as a write),
/// an object given to another role, a session left
/// acting as another role, and NTNT's replay marker, however it is changed.
/// Scratch keeps its settings, so the next plan still matches the target.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn changes_that_outlive_scratch_objects_are_refused_before_commit() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    for (sql, code) in [
        ("DO $$ BEGIN EXECUTE 'ALTER ROLE CURRENT_USER PASSWORD ''changed'''; END $$;", "DB_REPLAY_UNSUPPORTED"),
        ("DO $$ BEGIN EXECUTE 'SET LOCAL ROLE pg_database_owner'; EXECUTE 'CREATE TABLE public.given (id int)'; EXECUTE 'RESET ROLE'; END $$;", "DB_REPLAY_UNSUPPORTED"),
        ("ALTER DEFAULT PRIVILEGES FOR ROLE pg_database_owner GRANT SELECT ON TABLES TO PUBLIC;", "DB_REPLAY_UNSUPPORTED"),
        ("DO $$ BEGIN EXECUTE 'SET ROLE pg_database_owner'; END $$;", "DB_REPLAY_UNSUPPORTED"),
        ("DO $$ BEGIN EXECUTE 'UPDATE _ntnt_replay.replay_v1 SET public_comment = ''x'''; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN EXECUTE 'DROP TABLE _ntnt_replay.replay_v1'; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DELETE FROM _ntnt_replay.replay_v1;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN BEGIN EXECUTE 'ALTER ROLE CURRENT_USER PASSWORD ''changed'''; RAISE EXCEPTION 'undo'; EXCEPTION WHEN raise_exception THEN NULL; END; END $$;", "DB_REPLAY_UNSUPPORTED"),
        // NTNT's marker, changed in other ways than UPDATE, DELETE or DROP.
        ("DO $$ BEGIN EXECUTE 'TRUNCATE _ntnt_replay.replay_v1'; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN EXECUTE 'INSERT INTO _ntnt_replay.replay_v1 (id) VALUES (''other'')'; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN EXECUTE 'ALTER TABLE _ntnt_replay.replay_v1 ADD COLUMN extra int'; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN EXECUTE 'UPDATE _ntnt_replay.replay_v1 SET xids = ''{}'''; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN EXECUTE 'CREATE TABLE _ntnt_replay.extra (id int)'; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN EXECUTE 'ALTER SCHEMA _ntnt_replay RENAME TO elsewhere'; END $$;", "DB_OUTSIDE_SCOPE"),
        ("DO $$ BEGIN EXECUTE 'ALTER TABLE _ntnt_replay.replay_v1 ENABLE ROW LEVEL SECURITY'; END $$;", "DB_OUTSIDE_SCOPE"),
    ] {
        f.sql("0002_case.sql", sql);
        let r = f.command("plan");
        let d = diagnostic(&r, code).unwrap_or_else(|| panic!("{sql}: {r}"));
        assert_eq!(d["source"], "0002_case.sql", "{sql}: {d}");
        if sql.contains("RAISE EXCEPTION 'undo'") {
            assert!(
                d["message"].as_str().unwrap().contains("rolled it back"),
                "{d}"
            );
        }
        assert_eq!(r["scratch"]["cleanup"], "pass", "{sql}: {r}");
        assert_eq!(
            scratch_leftovers(&f, &public),
            Vec::<String>::new(),
            "{sql}: {r}"
        );
    }
    std::fs::remove_file(f.root.path().join("migrations/0002_case.sql")).unwrap();
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
}

/// #430: with `public` as the managed schema, as in Jarri's history, a
/// migration may grant on it, comment on it or take it over; cleanup gives
/// it back its owner, privileges and comment, so every plan starts from the
/// same catalog and gets the same digest, and the plan migrates.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn public_is_restored_after_replay() {
    let f = Fixture::with_schema("public");
    let public = public_state(&f);
    f.sql(
        "0001_accounts.sql",
        "CREATE TABLE accounts (id int PRIMARY KEY); GRANT CREATE ON SCHEMA public TO PUBLIC; COMMENT ON SCHEMA public IS 'accounts';",
    );
    f.sql(
        "0002_owner.sql",
        "ALTER SCHEMA public OWNER TO CURRENT_USER;",
    );
    let first = f.command("plan");
    assert_eq!(first["outcome"], "pass", "{first}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    assert_eq!(first["plan_digest"], f.command("plan")["plan_digest"]);
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    plan_migrate_verify(&f, "plan.json");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// Run a plan whose 0002 waits for advisory lock 4242, which this holds,
/// once 0001 has committed on scratch; then kill it, as a crash would, and
/// end its backend.
fn crash_during_replay(f: &Fixture) {
    let mut holder = scratch_admin(f);
    holder
        .batch_execute("SELECT pg_advisory_lock(4242)")
        .unwrap();
    let mut child = spawn_plan(f);
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid=4242 AND objsubid=1 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND NOT granted)";
    wait_for(f, waiting, &mut child, "replay waiting in 0002");
    let pid: i32 = holder
        .query_one("SELECT pid FROM pg_locks WHERE locktype='advisory' AND objid=4242 AND objsubid=1 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND NOT granted", &[])
        .unwrap()
        .get(0);
    child.kill().unwrap();
    child.wait().unwrap();
    holder
        .execute("SELECT pg_terminate_backend($1)", &[&pid])
        .unwrap();
    Probe::new(f).wait(
        &format!("SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid={pid})"),
        &format!("backend {pid} ending"),
    );
    holder
        .batch_execute("SELECT pg_advisory_unlock(4242)")
        .unwrap();
}

/// #430: a migration that sets the scratch database's connection limit to 0
/// is refused before it commits. Cleanup would restore the limit, but a
/// replay stopped before cleanup would leave the scratch role unable to
/// connect, so no later plan could recover scratch. Another limit commits and
/// is restored by cleanup, as before.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_migration_that_closes_scratch_to_connections_is_refused_before_it_commits() {
    let f = Fixture::new();
    let public = public_state(&f);
    let limit = |f: &Fixture| -> i32 {
        scratch_admin(f)
            .query_one(
                "SELECT datconnlimit FROM pg_database WHERE datname=current_database()",
                &[],
            )
            .unwrap()
            .get(0)
    };
    // Each committed change of the scratch database's row writes a new
    // version of it: a refusal that came only after the commit, with cleanup
    // restoring the limit, would leave another one (#457 review).
    let version = |f: &Fixture| -> String {
        scratch_admin(f)
            .query_one(
                "SELECT xmin::text FROM pg_database WHERE datname=current_database()",
                &[],
            )
            .unwrap()
            .get(0)
    };
    let before = version(&f);
    f.sql(
        "0001_limit.sql",
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I CONNECTION LIMIT 0', current_database()); END $$;",
    );
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(d["source"], "0001_limit.sql", "{d}");
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("connection limit to 0"),
        "{d}"
    );
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(limit(&f), -1);
    assert_eq!(version(&f), before, "the refused limit was committed");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    f.sql(
        "0001_limit.sql",
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I CONNECTION LIMIT 5', current_database()); END $$;",
    );
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(limit(&f), -1);
    assert_ne!(version(&f), before, "the control's limit did not commit");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #458 review: a migration that sets local_preload_libraries for the
/// scratch role or the scratch database is refused before it commits. A
/// library that does not load refuses every new connection there, an
/// administrator's too, so a replay stopped before cleanup would leave
/// scratch unrecoverable.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_migration_that_preloads_a_library_for_scratch_sessions_is_refused_before_it_commits() {
    let f = Fixture::new();
    let public = public_state(&f);
    for sql in [
        "DO $$ BEGIN EXECUTE format('ALTER ROLE %I SET local_preload_libraries = %L', current_user, 'ntnt_missing'); END $$;",
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET local_preload_libraries = %L', current_database(), 'ntnt_missing'); END $$;",
    ] {
        f.sql("0001_preload.sql", sql);
        let r = f.command("plan");
        let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
        assert_eq!(d["source"], "0001_preload.sql", "{d}");
        assert!(
            d["message"]
                .as_str()
                .unwrap()
                .contains("local_preload_libraries"),
            "{d}"
        );
        assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
        assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    }
}

/// #457 review: a migration that swaps the replay lock for a
/// transaction-level lock on the same key, which its commit would release,
/// is refused before it commits, as one that only releases it.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_migration_that_swaps_the_replay_lock_for_a_transaction_lock_is_refused() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_swap.sql",
        "CREATE TABLE app.t (id int); SELECT pg_catalog.pg_advisory_unlock_all(); SELECT pg_catalog.pg_advisory_xact_lock(1853124212, 430);",
    );
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(d["source"], "0001_swap.sql", "{d}");
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("transaction-level lock on the same key"),
        "{d}"
    );
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #457 review: with `public` dropped, a schema another role owns is still
/// another role's object, refused before it commits; cleanup could not drop
/// it.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_schema_of_another_role_is_refused_when_public_is_gone() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_swap.sql",
        "DROP SCHEMA public; CREATE SCHEMA other AUTHORIZATION pg_database_owner;",
    );
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(d["source"], "0001_swap.sql", "{d}");
    assert!(
        names(&d["objects"])
            .iter()
            .any(|o| o.contains("schema other")),
        "{d}"
    );
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #457 review: cleanup restores the scratch database's and `public`'s
/// privileges as their owner, so a grant another role made with a grant
/// option cannot come back. A migration that changes such privileges is
/// refused before it commits and they stay as they were; one that leaves
/// them alone runs.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_change_of_privileges_holding_a_delegated_grant_is_refused_before_it_commits() {
    let f = Fixture::new();
    let (a, b) = (format!("{}_ga", f.scratch), format!("{}_gb", f.scratch));
    let mut admin = scratch_admin(&f);
    admin
        .batch_execute(&format!(
            "CREATE ROLE {a}; CREATE ROLE {b};
             GRANT CONNECT ON DATABASE {s} TO {a} WITH GRANT OPTION; GRANT USAGE ON SCHEMA public TO {a} WITH GRANT OPTION;
             SET ROLE {a}; GRANT CONNECT ON DATABASE {s} TO {b}; GRANT USAGE ON SCHEMA public TO {b}; RESET ROLE;",
            s = f.scratch
        ))
        .unwrap();
    let acls = |c: &mut Client| -> String {
        c.query_one(
            "SELECT (SELECT datacl::text FROM pg_database WHERE datname=current_database())||' '||(SELECT nspacl::text FROM pg_namespace WHERE nspname='public')",
            &[],
        )
        .unwrap()
        .get(0)
    };
    let before = acls(&mut admin);
    for (sql, on) in [
        (
            "DO $$ BEGIN EXECUTE format('GRANT CREATE ON DATABASE %I TO PUBLIC', current_database()); END $$;",
            "CONNECT on database",
        ),
        ("GRANT CREATE ON SCHEMA public TO PUBLIC;", "USAGE on schema public"),
    ] {
        f.sql("0001_grant.sql", sql);
        let r = f.command("plan");
        let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
        assert_eq!(d["source"], "0001_grant.sql", "{d}");
        let by = format!("granted to {b} by {a}");
        assert_eq!(
            names(&d["objects"])
                .iter()
                .filter(|o| o.contains(on) && o.contains(&by))
                .count(),
            1,
            "{d}"
        );
        assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
        assert_eq!(acls(&mut admin), before);
    }
    f.sql("0001_grant.sql", "CREATE TABLE app.t (id int);");
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(acls(&mut admin), before);
    admin
        .batch_execute(&format!(
            "REVOKE ALL ON DATABASE {s} FROM {a} CASCADE; REVOKE ALL ON SCHEMA public FROM {a} CASCADE; DROP ROLE {b}; DROP ROLE {a};",
            s = f.scratch
        ))
        .unwrap();
}

/// #457 review: recovery proves who wrote the rows of what an unfinished
/// replay committed, not only its catalog rows. A row another session wrote
/// there after the crash keeps everything; the replay's own rows, also those
/// a subtransaction or a migration without DDL wrote, are recovered.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn recovery_keeps_rows_written_outside_the_replay() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_t.sql",
        "CREATE TABLE app.t (id int); INSERT INTO app.t VALUES (1);
         DO $$ BEGIN INSERT INTO app.t VALUES (2); EXCEPTION WHEN OTHERS THEN NULL; END $$;",
    );
    f.sql(
        "0002_rows.sql",
        "INSERT INTO app.t VALUES (3); DO $$ BEGIN INSERT INTO app.t VALUES (4); EXCEPTION WHEN OTHERS THEN NULL; END $$;",
    );
    f.sql(
        "0003_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let mut scratch = scratch_admin(&f);
    scratch
        .batch_execute("INSERT INTO app.t VALUES (99)")
        .unwrap();
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
    assert!(d["message"].as_str().unwrap().contains("hold rows"), "{d}");
    assert_eq!(names(&d["objects"]), ["table app.t"], "{d}");
    assert!(r["scratch"]["recovered"].is_null(), "{r}");
    let ids = |c: &mut Client| -> Vec<i32> {
        c.query("SELECT id FROM app.t ORDER BY id", &[])
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    };
    assert_eq!(ids(&mut scratch), [1, 2, 3, 4, 99]);
    scratch
        .batch_execute("DELETE FROM app.t WHERE id = 99")
        .unwrap();
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());

    // A migration may revoke the owner's own SELECT (#465 review): recovery
    // grants it back to read the rows, in the transaction that drops them.
    f.sql(
        "0002_rows.sql",
        "INSERT INTO app.t VALUES (3); REVOKE SELECT ON app.t FROM CURRENT_USER;",
    );
    crash_during_replay(&f);
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #457 review: a marker whose transaction list holds a NULL is not NTNT's.
/// Recovery drops nothing, also not an object the scratch role created
/// outside the replay, which a NULL would hide from `NOT IN`.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_marker_with_a_null_transaction_is_never_recovered() {
    let f = Fixture::new();
    f.sql("0001_t.sql", "CREATE TABLE app.t (id int);");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    as_scratch_role(&f, "CREATE TABLE public.outside (id int)");
    let mut scratch = scratch_admin(&f);
    scratch
        .batch_execute("UPDATE _ntnt_replay.replay_v1 SET xids = xids || NULL::xid8")
        .unwrap();
    let r = f.command("plan");
    assert!(diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").is_some(), "{r}");
    assert!(r["scratch"]["recovered"].is_null(), "{r}");
    let kept: bool = scratch
        .query_one(
            "SELECT to_regclass('public.outside') IS NOT NULL AND to_regclass('app.t') IS NOT NULL AND to_regnamespace('_ntnt_replay') IS NOT NULL",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(kept, "recovery dropped what a malformed marker named");
}

/// #457 review: a marker whose settings are not a snapshot is not NTNT's.
/// Recovery takes it for no settings no more: it drops nothing and resets no
/// setting the DBA gave the scratch database.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_marker_with_malformed_settings_is_never_recovered() {
    let f = Fixture::new();
    let mut scratch = scratch_admin(&f);
    scratch
        .batch_execute(&format!(
            "ALTER DATABASE {} SET work_mem = '5MB'",
            f.scratch
        ))
        .unwrap();
    f.sql("0001_t.sql", "CREATE TABLE app.t (id int);");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    scratch
        .batch_execute("UPDATE _ntnt_replay.replay_v1 SET settings = 'not json'")
        .unwrap();
    let r = f.command("plan");
    assert!(diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").is_some(), "{r}");
    assert!(r["scratch"]["recovered"].is_null(), "{r}");
    let kept: bool = scratch
        .query_one(
            "SELECT to_regclass('app.t') IS NOT NULL AND EXISTS (SELECT 1 FROM pg_db_role_setting WHERE setdatabase=(SELECT oid FROM pg_database WHERE datname=current_database()) AND setrole=0 AND 'work_mem=5MB'=ANY(setconfig))",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(
        kept,
        "recovery dropped or reset what a malformed marker named"
    );
}

/// #430: a migration that leaves the scratch role without CONNECT on scratch
/// is refused before it commits: one that revokes the role's own grant, and
/// one that revokes PUBLIC's when the role connects through it. Cleanup would
/// restore the privileges, but a replay stopped before cleanup would leave
/// the scratch role unable to connect, so no later plan could recover
/// scratch. A change that keeps the role connectable commits and cleanup
/// restores the privileges the DBA set, in one transaction that starts by
/// revoking them all.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_migration_that_revokes_the_scratch_roles_connect_is_refused_before_it_commits() {
    let revoke_own = "DO $$ BEGIN EXECUTE format('REVOKE CONNECT ON DATABASE %I FROM %I', current_database(), current_user); END $$;";
    let revoke_public = "DO $$ BEGIN EXECUTE format('REVOKE CONNECT ON DATABASE %I FROM PUBLIC', current_database()); END $$;";
    let grant_public = "DO $$ BEGIN EXECUTE format('GRANT CONNECT ON DATABASE %I TO PUBLIC', current_database()); END $$;";
    let grant_own = "DO $$ BEGIN EXECUTE format('GRANT CONNECT ON DATABASE %I TO %I', current_database(), current_user); END $$;";
    // (what the DBA set, the refused migration, what it names, a migration
    // that keeps the role connectable)
    let cases = [
        (
            "REVOKE CONNECT ON DATABASE {db} FROM PUBLIC",
            revoke_own,
            "the scratch role ",
            format!("{grant_public}\n{revoke_own}"),
        ),
        (
            "REVOKE CONNECT ON DATABASE {db} FROM {db}",
            revoke_public,
            "PUBLIC",
            format!("{grant_own}\n{revoke_public}"),
        ),
    ];
    for (baseline, refused, named, kept) in cases {
        let f = Fixture::new();
        let public = public_state(&f);
        scratch_admin(&f)
            .batch_execute(&baseline.replace("{db}", &f.scratch))
            .unwrap();
        // Cleanup restores privileges as a set, so compare them as one; the
        // rest of what scratch holds must be as it was.
        let acl = |f: &Fixture| -> Option<String> {
            scratch_admin(f)
                .query_one(
                    "SELECT (SELECT string_agg(a::text, ',' ORDER BY a::text) FROM unnest(datacl) a) FROM pg_database WHERE datname=current_database()",
                    &[],
                )
                .unwrap()
                .get(0)
        };
        let state = |f: &Fixture| {
            let others: Vec<String> = scratch_leftovers(f, &public)
                .into_iter()
                .filter(|x| !x.starts_with("database "))
                .collect();
            (acl(f), others)
        };
        let before = state(&f);
        assert!(before.0.is_some(), "{baseline}: {before:?}");
        f.sql("0001_connect.sql", refused);
        let r = f.command("plan");
        let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
        assert_eq!(d["source"], "0001_connect.sql", "{d}");
        let message = d["message"].as_str().unwrap();
        assert!(
            message.contains("left the scratch role without the CONNECT privilege")
                && message.contains(&format!("it revoked CONNECT from {named}")),
            "{d}"
        );
        assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
        assert_eq!(state(&f), before);
        f.sql("0001_connect.sql", &kept);
        let r = f.command("plan");
        assert_eq!(r["outcome"], "pass", "{baseline}: {r}");
        assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
        assert_eq!(state(&f), before);
        // The scratch role can still connect, and the next plan passes.
        Client::connect(&f.scratch_url, NoTls).unwrap();
        assert_eq!(f.command("plan")["outcome"], "pass");
    }
}

/// #430: a replay that never cleaned up (its process died between
/// migrations) leaves committed migrations and NTNT's marker in scratch.
/// The next plan cleans them up, passes and says so. A scratch with the
/// marker and an object of another role, or with objects and no marker, is
/// refused as before and keeps everything.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn leftovers_of_an_unfinished_replay_are_cleaned_only_with_the_marker() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_types.sql",
        "CREATE TYPE app.mood AS ENUM ('ok'); CREATE TABLE app.t (id int, m app.mood); CREATE EXTENSION citext WITH SCHEMA app;
         CREATE POLICY own ON app.t TO CURRENT_USER USING (true); GRANT CREATE ON SCHEMA public TO PUBLIC;",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let mut scratch = scratch_admin(&f);
    let left = |c: &mut Client| -> (bool, bool) {
        let r = c
            .query_one(
                "SELECT to_regnamespace('_ntnt_replay') IS NOT NULL, to_regclass('app.t') IS NOT NULL",
                &[],
            )
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(left(&mut scratch), (true, true), "the crash left no marker");
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());

    // A marker and an object another role owns: refused, nothing dropped.
    crash_during_replay(&f);
    scratch
        .batch_execute("CREATE TABLE public.foreign_owned (id int)")
        .unwrap();
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
    assert!(
        names(&d["objects"])
            .iter()
            .any(|o| o.contains("foreign_owned")),
        "{d}"
    );
    assert!(r["scratch"]["recovered"].is_null(), "{r}");
    assert_eq!(left(&mut scratch), (true, true));
    assert!(scratch
        .query_one(
            "SELECT to_regclass('public.foreign_owned') IS NOT NULL",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
    scratch
        .batch_execute("DROP TABLE public.foreign_owned")
        .unwrap();
    assert_eq!(f.command("plan")["outcome"], "pass");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());

    // Objects without NTNT's marker are never dropped.
    let mut owner = Client::connect(&f.scratch_url, NoTls).unwrap();
    owner
        .batch_execute("CREATE SCHEMA leftover; CREATE TABLE leftover.t (id int)")
        .unwrap();
    let r = f.command("plan");
    assert!(has_code(&r, "DB_SCRATCH_NOT_EMPTY"), "{r}");
    assert!(r["scratch"]["recovered"].is_null(), "{r}");
    assert!(owner
        .query_one("SELECT to_regclass('leftover.t') IS NOT NULL", &[])
        .unwrap()
        .get::<_, bool>(0));
}

/// Recovery can prove an ordinary table's catalog and rows, but the scratch
/// role cannot inspect the writer of each pg_largeobject data page. This is
/// a recovery limit, not a restriction on what an uninterrupted replay runs.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn interrupted_scratch_requires_proof_of_the_contents_it_would_remove() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_data.sql",
        "CREATE TABLE app.data(id int); INSERT INTO app.data VALUES (7)",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let recovered = f.command("plan");
    assert_eq!(recovered["outcome"], "pass", "{recovered}");
    assert!(recovered["scratch"]["recovered"]["replay_id"].is_string());
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());

    f.sql("0001_data.sql", "CREATE TABLE app.data(id int); INSERT INTO app.data VALUES (7); SELECT pg_catalog.lo_from_bytea(4242, 'sample'::bytea);");
    let ordinary = f.command("plan");
    assert_eq!(ordinary["outcome"], "pass", "{ordinary}");
    crash_during_replay(&f);
    let mut admin = scratch_admin(&f);
    let state = |client: &mut Client| -> (String, u32, i32, Vec<u8>) {
        let row = client.query_one("SELECT id, 'app.data'::regclass::oid, (SELECT id FROM app.data), pg_catalog.lo_get(4242) FROM ONLY _ntnt_replay.replay_v1", &[]).unwrap();
        (row.get(0), row.get(1), row.get(2), row.get(3))
    };
    let before = state(&mut admin);
    let refused = f.command("plan");
    let d = diagnostic(&refused, "DB_SCRATCH_NOT_EMPTY")
        .expect("cannot prove large-object data provenance");
    assert!(d["next_action"].as_str().unwrap().contains("fresh"), "{d}");
    assert!(refused["scratch"]["recovered"].is_null());
    assert_eq!(state(&mut admin), before);

    // Follow the advice against the same target and inventory. Only the
    // operator-provisioned scratch endpoint changes.
    let fresh = Fixture::new();
    let path = f.root.path().join("ntnt.toml");
    let mut manifest: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    for field in ["database", "role"] {
        manifest["databases"]["app"]["scratch"][field] = fresh.scratch.clone().into();
    }
    std::fs::write(path, toml::to_string(&manifest).unwrap()).unwrap();
    let output = f
        .process("plan")
        .env("DB_SCRATCH", &fresh.scratch_url)
        .output()
        .unwrap();
    let retry: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(retry["outcome"], "pass", "{retry}");
    assert!(retry["scratch"]["recovered"].is_null());
    assert_eq!(state(&mut admin), before);
}

/// The database settings path may commit recovery before reporting a mismatch.
/// An independently committed grant must veto that transaction too, not just
/// stop the next replay after cleanup has already committed.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn interrupted_recovery_preserves_new_public_grants_in_both_paths() {
    for changed_login in [false, true] {
        let f = Fixture::new();
        let timezone = if changed_login {
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET timezone = ''Pacific/Chatham''', current_database()); END $$;"
        } else {
            ""
        };
        f.sql("0001_data.sql", &format!("CREATE TABLE app.data(id int); INSERT INTO app.data VALUES (7); GRANT CREATE ON SCHEMA public TO PUBLIC; {timezone}"));
        f.sql(
            "0002_wait.sql",
            "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
        );
        crash_during_replay(&f);
        // Same ACL row as the replay's grant; a different grantee and option.
        let mut independent = scratch_admin(&f);
        independent
            .batch_execute(&format!(
                "GRANT USAGE ON SCHEMA public TO {} WITH GRANT OPTION",
                f.target
            ))
            .unwrap();
        let read = |c: &mut Client| -> (String, u32, i32, String) {
            let row = c.query_one("SELECT id,'app.data'::regclass::oid,(SELECT id FROM app.data),(SELECT nspacl::text FROM pg_namespace WHERE nspname='public') FROM ONLY _ntnt_replay.replay_v1",&[]).unwrap();
            (row.get(0), row.get(1), row.get(2), row.get(3))
        };
        let before = read(&mut independent);
        let settings = database_state(&f);
        let r = f.command("plan");
        let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
        assert!(d["next_action"].as_str().unwrap().contains("fresh"), "{d}");
        assert!(r["scratch"]["recovered"].is_null());
        assert_eq!(read(&mut independent), before);
        assert_eq!(database_state(&f), settings);
    }
}

/// A role change is a veto even when new login settings differ and recovery
/// would otherwise commit immediately before reporting that mismatch.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn interrupted_recovery_checks_role_before_committing_a_settings_repair() {
    let f = Fixture::new();
    f.sql("0001_data.sql", "CREATE TABLE app.t (v int); INSERT INTO app.t VALUES (7); DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET timezone = ''Pacific/Chatham''', current_database()); END $$;");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let mut scratch = scratch_admin(&f);
    let state = |c: &mut Client| -> (String, u32, i32) {
        let r=c.query_one("SELECT id,'app.t'::regclass::oid,(SELECT v FROM app.t) FROM ONLY _ntnt_replay.replay_v1",&[]).unwrap();
        (r.get(0), r.get(1), r.get(2))
    };
    let before = state(&mut scratch);
    let settings = database_state(&f);
    scratch
        .batch_execute(&format!("ALTER ROLE {} BYPASSRLS", f.scratch))
        .unwrap();
    let r = f.command("plan");
    assert!(diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").is_some(), "{r}");
    assert_eq!(state(&mut scratch), before);
    assert_eq!(database_state(&f), settings);
    scratch
        .batch_execute(&format!("ALTER ROLE {} NOBYPASSRLS", f.scratch))
        .unwrap();
    let r = f.command("plan");
    assert!(diagnostic(&r, "DB_SCRATCH_MISMATCH").is_some(), "{r}");
    assert!(scratch
        .query_one(
            "SELECT to_regclass('_ntnt_replay.replay_v1') IS NULL AND to_regclass('app.t') IS NULL",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
}

/// A rolled-back registration never fires or becomes visible. Its catalog
/// page distinguishes physical evidence from two identical empty snapshots.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn recovery_requires_proof_that_event_trigger_storage_stayed_empty() {
    let f = Fixture::new();
    f.sql(
        "0001_t.sql",
        "CREATE TABLE app.t (v int); INSERT INTO app.t VALUES (7);",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let mut admin = scratch_admin(&f);
    admin.batch_execute("BEGIN; LOCK TABLE pg_catalog.pg_event_trigger IN ACCESS SHARE MODE; SAVEPOINT inert; CREATE FUNCTION public.noop_event() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN RETURN; END'; CREATE EVENT TRIGGER inert ON ddl_command_end EXECUTE FUNCTION public.noop_event(); ROLLBACK TO SAVEPOINT inert;").unwrap();
    let inspect = |c: &mut Client| -> (String, u32, i32) {
        let row=c.query_one("SELECT id, 'app.t'::regclass::oid, (SELECT v FROM app.t) FROM ONLY _ntnt_replay.replay_v1",&[]).unwrap();
        (row.get(0), row.get(1), row.get(2))
    };
    let before = inspect(&mut scratch_admin(&f));
    assert!(admin.query_one("SELECT NOT EXISTS (SELECT FROM pg_catalog.pg_event_trigger) AND pg_relation_size('pg_catalog.pg_event_trigger')>0", &[]).unwrap().get::<_,bool>(0));
    let result = f.command("plan");
    let d = diagnostic(&result, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{result}"));
    assert!(
        d["message"].as_str().unwrap().contains("event trigger"),
        "{d}"
    );
    assert_eq!(inspect(&mut scratch_admin(&f)), before);
    admin.batch_execute("ROLLBACK").unwrap();
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn recovery_explains_its_two_connection_requirement() {
    for (scope, slots) in [("role", 1), ("database", 1), ("database", 2)] {
        let mut f = Fixture::new();
        let limit = if scope == "database" {
            format!("DO $$ BEGIN EXECUTE format('ALTER DATABASE %I CONNECTION LIMIT {slots}',current_database()); END $$;")
        } else {
            f.admin
                .batch_execute(&format!(
                    "ALTER ROLE {} CONNECTION LIMIT {slots}",
                    f.scratch
                ))
                .unwrap();
            String::new()
        };
        f.sql(
            "0001_t.sql",
            &format!("CREATE TABLE app.t(v int); INSERT INTO app.t VALUES (7); {limit}"),
        );
        assert_eq!(
            f.command("plan")["outcome"],
            "pass",
            "one slot supports uninterrupted replay"
        );
        f.sql(
            "0002_wait.sql",
            "SET LOCAL lock_timeout=0; SELECT pg_advisory_xact_lock(4242);",
        );
        crash_during_replay(&f);
        let inspect = || -> (String, u32, i32) {
            let row=scratch_admin(&f).query_one("SELECT id,'app.t'::regclass::oid,(SELECT v FROM app.t) FROM ONLY _ntnt_replay.replay_v1",&[]).unwrap();
            (row.get(0), row.get(1), row.get(2))
        };
        let before = inspect();
        let result = f.command("plan");
        if slots == 1 {
            let d =
                diagnostic(&result, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{result}"));
            assert!(
                d["message"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{scope} connection limit is 1")),
                "{d}"
            );
            assert!(d["next_action"].as_str().unwrap().contains("fresh"));
            assert_eq!(inspect(), before);
        } else {
            assert_eq!(result["outcome"], "pass", "{result}");
            assert_eq!(result["scratch"]["recovered"]["replay_id"], before.0);
        }
    }
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn recovery_restores_a_missing_setting_in_its_original_position() {
    let f = Fixture::new();
    scratch_admin(&f)
        .batch_execute(&format!(
            "ALTER DATABASE {0} SET work_mem='5MB'; ALTER DATABASE {0} SET statement_timeout=0",
            f.scratch
        ))
        .unwrap();
    let before = database_state(&f);
    f.sql("0001_reset.sql","DO $$ BEGIN EXECUTE format('ALTER DATABASE %I RESET work_mem',current_database()); EXECUTE format('ALTER DATABASE %I SET timezone=%L',current_database(),'Pacific/Chatham'); END $$;");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    assert_ne!(database_state(&f), before);
    let result = f.command("plan");
    assert!(
        diagnostic(&result, "DB_SCRATCH_MISMATCH").is_some(),
        "{result}"
    );
    assert_eq!(database_state(&f), before);
    assert!(scratch_admin(&f)
        .query_one("SELECT to_regnamespace('_ntnt_replay') IS NULL", &[])
        .unwrap()
        .get::<_, bool>(0));
}

/// An explicit baseline can refer to an ordinary role. Preserve its OID,
/// privilege and grant option, not merely the spelling of the role's name.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn interrupted_recovery_restores_the_original_acl_principal() {
    let f = Fixture::new();
    let mut scratch = scratch_admin(&f);
    as_scratch_role(
        &f,
        &format!(
            "GRANT CREATE ON DATABASE {} TO {} WITH GRANT OPTION",
            f.scratch, f.target
        ),
    );
    let grant = |c: &mut Client| -> (u32, u32, bool) {
        let r=c.query_one("SELECT a.grantor,a.grantee,a.is_grantable FROM pg_database d CROSS JOIN LATERAL aclexplode(d.datacl) a WHERE d.datname=current_database() AND a.privilege_type='CREATE' AND a.grantee<>d.datdba AND a.grantee<>0", &[]).unwrap();
        (r.get(0), r.get(1), r.get(2))
    };
    let before = grant(&mut scratch);
    assert!(before.2);
    f.sql("0001_grant.sql",&format!("DO $$ BEGIN EXECUTE format('REVOKE GRANT OPTION FOR CREATE ON DATABASE %I FROM %I RESTRICT',current_database(),'{}'); END $$;",f.target));
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    assert_eq!(grant(&mut scratch), (before.0, before.1, false));
    let r = f.command("plan");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(grant(&mut scratch), before);
}

/// Exercise the manifest with overloaded signatures, a domain, and another
/// trusted extension. None of these names or signatures is a recovery rule.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn named_recovery_handles_types_routines_and_trusted_extensions() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_objects.sql", "CREATE DOMAIN app.amount AS bigint CHECK (VALUE > 0); CREATE TABLE app.t (n app.amount); CREATE FUNCTION app.copy_value(app.amount) RETURNS bigint LANGUAGE SQL IMMUTABLE AS 'SELECT $1::bigint'; CREATE FUNCTION app.copy_value(text) RETURNS text LANGUAGE SQL IMMUTABLE AS 'SELECT $1'; CREATE EXTENSION hstore WITH SCHEMA app;");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string());
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn interrupted_recovery_removes_toasted_routine_source() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_function.sql",
        "DO $$ DECLARE body text; BEGIN
           SELECT 'SELECT 7 /*' || string_agg(md5(i::text), '' ORDER BY i) || '*/' INTO body
           FROM generate_series(1, 2048) AS s(i);
           EXECUTE format('CREATE FUNCTION app.seven() RETURNS int LANGUAGE sql AS %L', body);
         END $$;",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let mut admin = scratch_admin(&f);
    // The stored (possibly compressed) value cannot fit on a single heap page.
    let row = admin
        .query_one(
            "SELECT m.id, pg_column_size(p.prosrc) > current_setting('block_size')::int
             FROM ONLY _ntnt_replay.replay_v1 m, pg_proc p WHERE p.oid='app.seven()'::regprocedure",
            &[],
        )
        .unwrap();
    let replay_id: String = row.get(0);
    assert!(
        row.get::<_, bool>(1),
        "the routine source must be out of line"
    );
    let result = f.command("plan");
    assert_eq!(result["outcome"], "pass", "{result}");
    assert_eq!(result["scratch"]["recovered"]["replay_id"], replay_id);
    assert!(scratch_leftovers(&f, &public).is_empty());
}

/// ANALYZE stores per-column data in a catalog the scratch login cannot
/// inspect. Its table is replay-proven, but deleting these catalog rows isn't.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn interrupted_recovery_vetoes_unclassified_catalog_writes() {
    let f = Fixture::new();
    f.sql(
        "0001_data.sql",
        "CREATE TABLE app.data(id int); INSERT INTO app.data VALUES (7);",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let mut independent = scratch_admin(&f);
    independent.batch_execute("ANALYZE app.data").unwrap();
    let read = |c: &mut Client| -> (String, u32, i32, i64) {
        let r=c.query_one("SELECT id,'app.data'::regclass::oid,(SELECT id FROM app.data),(SELECT count(*) FROM pg_statistic WHERE starelid='app.data'::regclass) FROM ONLY _ntnt_replay.replay_v1",&[]).unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3))
    };
    let before = read(&mut independent);
    assert!(before.3 > 0);
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
    assert!(d["next_action"].as_str().unwrap().contains("fresh"));
    assert!(r["scratch"]["recovered"].is_null());
    assert_eq!(read(&mut independent), before);
}

/// `RESTRICT` on the table would implicitly remove its identity sequence.
/// A sequence's catalog writer cannot attest to who advanced its counter.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn interrupted_recovery_preserves_owned_sequence_state() {
    let f = Fixture::new();
    f.sql("0001_data.sql", "CREATE TABLE app.t(id bigint GENERATED ALWAYS AS IDENTITY); INSERT INTO app.t DEFAULT VALUES;");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let mut admin = scratch_admin(&f);
    let read = |c: &mut Client| -> (String, u32, i64, i64) {
        let r=c.query_one("SELECT id,'app.t_id_seq'::regclass::oid,(SELECT last_value FROM app.t_id_seq),(SELECT id FROM app.t) FROM ONLY _ntnt_replay.replay_v1",&[]).unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3))
    };
    let before = read(&mut admin);
    let r = f.command("plan");
    assert!(has_code(&r, "DB_SCRATCH_NOT_EMPTY"), "{r}");
    assert!(r["scratch"]["recovered"].is_null());
    assert_eq!(read(&mut admin), before);
}

/// A superuser session in `f`'s target database.
fn target_admin(f: &Fixture) -> Client {
    let mut config = admin_config();
    config.dbname(&f.target);
    config.connect(NoTls).unwrap()
}

/// `f`'s manifest with `[databases.app] extensions = <list>` (#430).
fn declare_extensions(f: &Fixture, list: &str) {
    let path = f.root.path().join("ntnt.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("approval_secret = \"DB_APPROVAL\"\n"),
        "{text}"
    );
    let text = text.replacen(
        "approval_secret = \"DB_APPROVAL\"\n",
        &format!("approval_secret = \"DB_APPROVAL\"\nextensions = {list}\n"),
        1,
    );
    std::fs::write(path, text).unwrap();
}

/// Two untrusted extensions of #430, as a superuser installs them in `public`.
const FDW_AND_STATEMENTS: &str = "CREATE EXTENSION postgres_fdw SCHEMA public; CREATE EXTENSION pg_stat_statements SCHEMA public;";

/// The extensions installed in a database, with their OIDs and schemas.
fn installed_extensions(c: &mut Client) -> Vec<String> {
    c.query(
        "SELECT e.extname||' '||e.oid::text||' '||n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid=e.extnamespace WHERE e.extname<>'plpgsql' ORDER BY 1",
        &[],
    )
    .unwrap()
    .iter()
    .map(|r| r.get(0))
    .collect()
}

/// #430: postgres_fdw and pg_stat_statements, declared and installed in
/// `public` of both databases by a superuser, survive the recovery of a
/// replay that never finished. A superuser owns them and wrote their catalog
/// rows before any replay, so recovery takes them neither for another
/// role's objects nor for writes the marker must record, and DROP OWNED
/// keeps them. Scratch is then as it was before the first replay, with
/// `public`'s privileges and the scratch database's comment, which the
/// replay changed, restored; the next plan needs no recovery and migrates.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn declared_extensions_survive_the_recovery_of_an_unfinished_replay() {
    let f = Fixture::new();
    target_admin(&f).batch_execute(FDW_AND_STATEMENTS).unwrap();
    let mut scratch = scratch_admin(&f);
    scratch.batch_execute(FDW_AND_STATEMENTS).unwrap();
    declare_extensions(&f, r#"["postgres_fdw", "pg_stat_statements"]"#);
    let public = public_state(&f);
    let before = scratch_leftovers(&f, &public);
    let installed = installed_extensions(&mut scratch);
    assert_eq!(installed.len(), 2, "{installed:?}");
    f.sql(
        "0001_t.sql",
        "CREATE EXTENSION IF NOT EXISTS postgres_fdw; CREATE TABLE app.t (id int PRIMARY KEY); GRANT CREATE ON SCHEMA public TO PUBLIC;
         DO $$ BEGIN EXECUTE format('COMMENT ON DATABASE %I IS %L', current_database(), 'replayed'); END $$;",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    assert!(
        scratch
            .query_one(
                "SELECT to_regnamespace('_ntnt_replay') IS NOT NULL AND to_regclass('app.t') IS NOT NULL",
                &[],
            )
            .unwrap()
            .get::<_, bool>(0),
        "the crash left no marker"
    );
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(installed_extensions(&mut scratch), installed);
    assert!(scratch
        .query_one(
            "SELECT to_regclass('public.pg_stat_statements') IS NOT NULL AND EXISTS (SELECT 1 FROM pg_foreign_data_wrapper WHERE fdwname='postgres_fdw')",
            &[],
        )
        .unwrap()
        .get::<_, bool>(0));
    assert_eq!(scratch_leftovers(&f, &public), before);
    let p = f.plan("plan.json");
    assert!(p["scratch"]["recovered"].is_null(), "{p}");
    let r = f.apply("plan.json", p["plan_digest"].as_str());
    assert_eq!(r["outcome"], "pass", "{r}");
    let v = f.command("verify");
    assert_eq!(v["outcome"], "pass", "{v}");
    assert_eq!(installed_extensions(&mut scratch), installed);
    assert_eq!(scratch_leftovers(&f, &public), before);
}

/// postgres_fdw, declared and installed in `public` of both databases, with
/// USAGE on its wrapper for the target role and, in scratch, for PUBLIC.
fn declare_postgres_fdw(f: &Fixture) {
    target_admin(f)
        .batch_execute(&format!(
            "CREATE EXTENSION postgres_fdw SCHEMA public; GRANT USAGE ON FOREIGN DATA WRAPPER postgres_fdw TO {}",
            f.target
        ))
        .unwrap();
    scratch_admin(f)
        .batch_execute("CREATE EXTENSION postgres_fdw SCHEMA public; GRANT USAGE ON FOREIGN DATA WRAPPER postgres_fdw TO PUBLIC")
        .unwrap();
    declare_extensions(f, r#"["postgres_fdw"]"#);
}

/// The objects `verify` (or another inspecting command) reports as drift.
fn drift_objects(r: &Value) -> Vec<String> {
    r["drift"]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["object"].as_str().unwrap().to_owned())
        .collect()
}

/// #430 round 2: a foreign server the history creates is covered as
/// `server:<name>`, by its wrapper, owner, privileges and options, which are
/// redacted to a digest because they can hold host names. A user mapping a
/// DBA creates for it is not inspected (neither drift nor uncovered); an
/// out-of-band change to its options or owner is drift naming it.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_foreign_server_the_history_creates_is_covered_and_changing_it_is_drift() {
    let f = Fixture::new();
    declare_postgres_fdw(&f);
    f.sql(
        "0001_server.sql",
        "CREATE TABLE app.t (id int PRIMARY KEY); CREATE SERVER app_remote FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'remote.invalid', dbname 'x');",
    );
    let p = f.plan("plan.json");
    assert!(
        names(&p["target"]["outside_objects"]).contains(&"server:app_remote"),
        "{p}"
    );
    let r = f.apply("plan.json", p["plan_digest"].as_str());
    assert_eq!(r["outcome"], "pass", "{r}");
    let v = f.command("verify");
    assert_eq!(v["outcome"], "pass", "{v}");
    let server = &v["catalog"]["objects"]["server:app_remote"];
    assert_eq!(server["wrapper"], "postgres_fdw", "{v}");
    assert_eq!(server["owner"]["managed_role"], true, "{v}");
    assert_eq!(server["options"]["redacted"], true, "{v}");
    assert!(!v.to_string().contains("remote.invalid"), "{v}");
    assert!(names(&v["catalog"]["uncovered"]).is_empty(), "{v}");
    let mut target = target_admin(&f);
    target
        .batch_execute(&format!(
            "CREATE USER MAPPING FOR {} SERVER app_remote OPTIONS (user 'u', password 'dba-only')",
            f.target
        ))
        .unwrap();
    let v = f.command("verify");
    assert_eq!(v["outcome"], "pass", "a DBA's user mapping: {v}");
    target
        .batch_execute("ALTER SERVER app_remote OPTIONS (SET host 'attacker.invalid')")
        .unwrap();
    let v = f.command("verify");
    assert_eq!(v["outcome"], "fail", "{v}");
    assert!(diagnostic(&v, "DB_DRIFT").is_some(), "{v}");
    assert_eq!(drift_objects(&v), ["server:app_remote"], "{v}");
    assert!(!v.to_string().contains("attacker.invalid"), "{v}");
    target
        .batch_execute("ALTER SERVER app_remote OPTIONS (SET host 'remote.invalid'); ALTER SERVER app_remote OWNER TO CURRENT_USER")
        .unwrap();
    let v = f.command("verify");
    assert_eq!(v["outcome"], "fail", "{v}");
    assert_eq!(drift_objects(&v), ["server:app_remote"], "{v}");
}

/// #430 round 2: a server a DBA created on the target, which no migration
/// creates, is reported uncovered by name rather than ignored, and so is a
/// foreign-data wrapper that no extension installed.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_server_or_wrapper_outside_the_history_is_uncovered() {
    let f = Fixture::new();
    declare_postgres_fdw(&f);
    f.sql("0001_t.sql", "CREATE TABLE app.t (id int PRIMARY KEY);");
    let p = f.plan("plan.json");
    assert_eq!(
        f.apply("plan.json", p["plan_digest"].as_str())["outcome"],
        "pass"
    );
    target_admin(&f)
        .batch_execute("CREATE SERVER dba_remote FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'remote.invalid'); CREATE FOREIGN DATA WRAPPER dba_wrapper")
        .unwrap();
    let v = f.command("verify");
    let d = diagnostic(&v, "DB_COVERAGE_INCOMPLETE").unwrap_or_else(|| panic!("{v}"));
    let uncovered = names(&v["catalog"]["uncovered"]);
    assert!(uncovered.contains(&"server:dba_remote"), "{v}");
    assert!(
        uncovered.contains(&"other:foreign_data_wrapper.dba_wrapper"),
        "{v}"
    );
    assert!(names(&d["objects"]).contains(&"server:dba_remote"), "{d}");
}

/// #430 round 2: CREATE USER MAPPING is refused with its own reason, not as
/// role DDL, and says how to create the mapping outside the history.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_user_mapping_in_a_migration_is_refused_by_name() {
    let f = Fixture::new();
    declare_postgres_fdw(&f);
    f.sql(
        "0001_server.sql",
        "CREATE SERVER app_remote FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'remote.invalid'); CREATE USER MAPPING FOR CURRENT_USER SERVER app_remote OPTIONS (user 'u');",
    );
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(d["source"], "0001_server.sql", "{d}");
    let message = d["message"].as_str().unwrap();
    assert!(
        message.contains("user mapping") && message.contains("USER_MAPPING"),
        "{d}"
    );
    assert!(!message.contains("act outside this database"), "{d}");
    let next = d["next_action"].as_str().unwrap();
    assert!(
        next.contains("DBA step") && next.contains("secrets provider"),
        "{d}"
    );
}

/// #430 round 2: an extension in scratch that nothing declares is named, with
/// what to do: declare it (and install it on the target) or drop it.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn an_undeclared_extension_in_scratch_is_named() {
    let f = Fixture::new();
    scratch_admin(&f)
        .batch_execute("CREATE EXTENSION hstore SCHEMA public")
        .unwrap();
    f.sql("0001_t.sql", "CREATE TABLE app.t (id int);");
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(names(&d["objects"]), ["extension:hstore"], "{d}");
    assert!(d["message"].as_str().unwrap().contains("hstore"), "{d}");
    let next = d["next_action"].as_str().unwrap();
    assert!(
        next.contains("declare it") && next.contains("DROP EXTENSION hstore"),
        "{d}"
    );
}

/// #430 round 2: a declared extension a superuser moves to another schema on
/// the target, out of the managed schema `public`, is one drift entry, with
/// its members (which moved with it) listed under it: postgres_fdw's
/// routines, and pg_stat_statements' views and their columns, which carry no
/// extension name of their own (Greptile on #458).
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn relocating_a_declared_extension_is_one_drift_entry() {
    let f = Fixture::with_schema("public");
    target_admin(&f).batch_execute(FDW_AND_STATEMENTS).unwrap();
    scratch_admin(&f).batch_execute(FDW_AND_STATEMENTS).unwrap();
    declare_extensions(&f, r#"["postgres_fdw", "pg_stat_statements"]"#);
    f.sql(
        "0001_widgets.sql",
        "CREATE TABLE widgets (id int PRIMARY KEY, label text);",
    );
    let p = f.plan("plan.json");
    assert_eq!(
        f.apply("plan.json", p["plan_digest"].as_str())["outcome"],
        "pass"
    );
    assert_eq!(f.command("verify")["outcome"], "pass");
    target_admin(&f)
        .batch_execute("CREATE SCHEMA ext; ALTER EXTENSION postgres_fdw SET SCHEMA ext")
        .unwrap();
    let v = f.command("verify");
    assert_eq!(v["outcome"], "fail", "{v}");
    assert_eq!(drift_objects(&v), ["extension:postgres_fdw"], "{v}");
    let members = names(&v["drift"]["differences"][0]["members"]);
    assert!(
        members
            .iter()
            .any(|m| m.starts_with("routine:postgres_fdw_handler")),
        "{v}"
    );
    target_admin(&f)
        .batch_execute("ALTER EXTENSION postgres_fdw SET SCHEMA public; ALTER EXTENSION pg_stat_statements SET SCHEMA ext")
        .unwrap();
    let v = f.command("verify");
    assert_eq!(v["outcome"], "fail", "{v}");
    assert_eq!(drift_objects(&v), ["extension:pg_stat_statements"], "{v}");
    let members = names(&v["drift"]["differences"][0]["members"]);
    assert!(members.contains(&"relation:pg_stat_statements"), "{v}");
    assert!(
        members
            .iter()
            .any(|m| m.starts_with("column:pg_stat_statements.")),
        "{v}"
    );
}

/// #430: USAGE on postgres_fdw's foreign-data wrapper, which a DBA granted
/// the scratch role directly, is refused by name before anything runs:
/// cleanup's DROP OWNED would revoke it, and only the superuser who owns the
/// extension could grant it again. Granted to PUBLIC in scratch instead, as
/// the diagnostic says, it survives replay, cleanup and recovery.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_dba_grant_on_a_declared_extension_to_the_scratch_role_is_refused_by_name() {
    let f = Fixture::new();
    target_admin(&f)
        .batch_execute(&format!(
            "{FDW_AND_STATEMENTS} GRANT USAGE ON FOREIGN DATA WRAPPER postgres_fdw TO {}",
            f.target
        ))
        .unwrap();
    let mut scratch = scratch_admin(&f);
    scratch
        .batch_execute(&format!(
            "{FDW_AND_STATEMENTS} GRANT USAGE ON FOREIGN DATA WRAPPER postgres_fdw TO {}",
            f.scratch
        ))
        .unwrap();
    declare_extensions(&f, r#"["postgres_fdw", "pg_stat_statements"]"#);
    f.sql("0001_t.sql", "CREATE TABLE app.t (id int PRIMARY KEY);");
    let acl = |c: &mut Client| -> String {
        c.query_one(
            "SELECT coalesce(fdwacl::text, '') FROM pg_foreign_data_wrapper WHERE fdwname='postgres_fdw'",
            &[],
        )
        .unwrap()
        .get(0)
    };
    let public_usage = |c: &mut Client| -> bool {
        c.query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_foreign_data_wrapper w, aclexplode(w.fdwacl) a WHERE w.fdwname='postgres_fdw' AND a.grantee=0 AND a.privilege_type='USAGE')",
            &[],
        )
        .unwrap()
        .get(0)
    };
    let granted = acl(&mut scratch);
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_UNSAFE").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(
        names(&d["objects"]),
        ["foreign-data wrapper postgres_fdw"],
        "{d}"
    );
    let message = d["message"].as_str().unwrap();
    assert!(
        message.contains("that the postgres_fdw extension(s) installed")
            && message.contains("DROP OWNED")
            && message.contains("cannot grant these back"),
        "{d}"
    );
    assert!(
        d["next_action"]
            .as_str()
            .unwrap()
            .contains("GRANT USAGE ON FOREIGN DATA WRAPPER postgres_fdw TO PUBLIC"),
        "{d}"
    );
    // Nothing ran: no marker, and the grant is as it was.
    assert!(!scratch
        .query_one("SELECT to_regnamespace('_ntnt_replay') IS NOT NULL", &[])
        .unwrap()
        .get::<_, bool>(0));
    assert_eq!(acl(&mut scratch), granted);
    // As the diagnostic says: PUBLIC holds it in scratch instead.
    scratch
        .batch_execute(&format!(
            "REVOKE USAGE ON FOREIGN DATA WRAPPER postgres_fdw FROM {0}; GRANT USAGE ON FOREIGN DATA WRAPPER postgres_fdw TO PUBLIC",
            f.scratch
        ))
        .unwrap();
    assert!(public_usage(&mut scratch));
    let held = acl(&mut scratch);
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(acl(&mut scratch), held);
    // A replay that never finished is recovered, and PUBLIC keeps it.
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(acl(&mut scratch), held);
}

/// A plan waiting for the replay lock, `pg_advisory_lock(1853124212, 430)`.
const REPLAY_LOCK_WAITER: &str = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=1853124212 AND objid=430 AND objsubid=2 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND NOT granted)";

/// #430: a plan waits for the replay lock before it reads scratch, so two
/// replays of one scratch never interleave; past `migrator_wait_seconds`
/// it fails with DB_SCRATCH_BUSY. Scratch is untouched either way.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_plan_waits_for_another_replay_of_its_scratch() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    with_limits(&f, "migrator_wait_seconds = 300");
    let expected = f.command("plan");
    assert_eq!(expected["outcome"], "pass", "{expected}");
    let mut holder = scratch_admin(&f);
    holder
        .batch_execute("SELECT pg_advisory_lock(1853124212, 430)")
        .unwrap();
    let mut child = spawn_plan(&f);
    wait_for(
        &f,
        REPLAY_LOCK_WAITER,
        &mut child,
        "plan waiting for the replay lock",
    );
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    holder
        .batch_execute("SELECT pg_advisory_unlock(1853124212, 430)")
        .unwrap();
    let r = report(child);
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(r["plan_digest"], expected["plan_digest"]);
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());

    let path = f.root.path().join("ntnt.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        manifest.replace("migrator_wait_seconds = 300", "migrator_wait_seconds = 1"),
    )
    .unwrap();
    holder
        .batch_execute("SELECT pg_advisory_lock(1853124212, 430)")
        .unwrap();
    let r = f.command("plan");
    assert!(has_code(&r, "DB_SCRATCH_BUSY"), "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #430: two plans started together on one scratch both pass with the same
/// digest, and every migration of each replay ran holding the replay lock.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn concurrent_plans_on_one_scratch_are_serialized() {
    let f = Fixture::new();
    let public = public_state(&f);
    let holds_lock = "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_locks l WHERE l.locktype = 'advisory' AND l.classid = 1853124212 AND l.objid = 430 AND l.objsubid = 2 AND l.pid = pg_catalog.pg_backend_pid() AND l.granted) THEN RAISE EXCEPTION 'replay without the replay lock'; END IF; END $$;";
    f.sql(
        "0001_base.sql",
        &format!("{holds_lock} CREATE TABLE app.t (id int);"),
    );
    f.sql(
        "0002_more.sql",
        &format!("{holds_lock} ALTER TABLE app.t ADD COLUMN label text;"),
    );
    with_limits(&f, "migrator_wait_seconds = 300");
    let (a, b) = (spawn_plan(&f), spawn_plan(&f));
    let (a, b) = (report(a), report(b));
    assert_eq!(a["outcome"], "pass", "{a}");
    assert_eq!(b["outcome"], "pass", "{b}");
    assert_eq!(a["plan_digest"], b["plan_digest"]);
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #430: cleanup's DROP OWNED would revoke privileges granted to the
/// scratch role on objects it does not own, here the target database, so
/// such a scratch is refused before anything runs, and the grant stays.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_scratch_role_with_privileges_it_does_not_own_is_refused() {
    let mut f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    let grant = format!("GRANT CONNECT ON DATABASE {} TO {}", f.target, f.scratch);
    f.admin.batch_execute(&grant).unwrap();
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_UNSAFE").unwrap_or_else(|| panic!("{r}"));
    assert!(
        names(&d["objects"]).iter().any(|o| o.contains(&f.target)),
        "{d}"
    );
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    let held: bool = f
        .admin
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_database d CROSS JOIN LATERAL aclexplode(d.datacl) a JOIN pg_roles r ON r.oid=a.grantee WHERE d.datname=$2::text AND r.rolname=$1::text AND a.privilege_type='CONNECT')",
            &[&f.scratch, &f.target],
        )
        .unwrap()
        .get(0);
    assert!(held, "the grant to the scratch role was revoked");
    f.admin
        .batch_execute(&format!(
            "REVOKE CONNECT ON DATABASE {} FROM {}",
            f.target, f.scratch
        ))
        .unwrap();
    assert_eq!(f.command("plan")["outcome"], "pass");
}

/// #430: cleanup's DROP OWNED drops everything the scratch role owns, so a
/// plan refuses scratch-owned objects that the emptiness check does not see,
/// such as a large object and a publication, before it commits its marker,
/// and keeps them.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn objects_the_scratch_role_already_owns_are_refused_and_kept() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    let mut owner = Client::connect(&f.scratch_url, NoTls).unwrap();
    owner
        .batch_execute("SELECT pg_catalog.lo_create(4242); CREATE PUBLICATION ntnt_kept_pub;")
        .unwrap();
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
    let objects = names(&d["objects"]);
    assert!(
        objects.iter().any(|o| o.contains("large object 4242")),
        "{d}"
    );
    assert!(objects.iter().any(|o| o.contains("ntnt_kept_pub")), "{d}");
    let kept = owner
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_largeobject_metadata WHERE oid = 4242) AND EXISTS (SELECT 1 FROM pg_publication WHERE pubname = 'ntnt_kept_pub') AND to_regnamespace('_ntnt_replay') IS NULL",
            &[],
        )
        .unwrap()
        .get::<_, bool>(0);
    assert!(
        kept,
        "the plan dropped what the scratch role owned or left a marker"
    );
    owner
        .batch_execute("SELECT pg_catalog.lo_unlink(4242); DROP PUBLICATION ntnt_kept_pub;")
        .unwrap();
    drop(owner);
    assert_eq!(f.command("plan")["outcome"], "pass");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #430: a migration that releases NTNT's replay lock is refused before it
/// commits. While it still runs, another plan takes the lock, finds that
/// replay's marker and its session, and fails with DB_SCRATCH_BUSY instead
/// of cleaning up what the first replay still uses.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_migration_that_releases_the_replay_lock_is_refused() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    f.sql(
        "0002_unlock.sql",
        "SELECT pg_catalog.pg_advisory_unlock_all(); SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    let mut holder = scratch_admin(&f);
    holder
        .batch_execute("SELECT pg_advisory_lock(4242)")
        .unwrap();
    let mut first = spawn_plan(&f);
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid=4242 AND objsubid=1 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND NOT granted)";
    wait_for(&f, waiting, &mut first, "replay waiting in 0002");
    let second = f.command("plan");
    let d = diagnostic(&second, "DB_SCRATCH_BUSY").unwrap_or_else(|| panic!("{second}"));
    assert!(
        d["message"].as_str().unwrap().contains("still connected"),
        "{d}"
    );
    assert!(second["scratch"]["recovered"].is_null(), "{second}");
    let kept: bool = holder
        .query_one(
            "SELECT to_regclass('app.t') IS NOT NULL AND to_regnamespace('_ntnt_replay') IS NOT NULL",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(kept, "the second plan cleaned up a running replay");
    holder
        .batch_execute("SELECT pg_advisory_unlock(4242)")
        .unwrap();
    let r = report(first);
    let d = diagnostic(&r, "DB_REPLAY_UNSUPPORTED").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(d["source"], "0002_unlock.sql", "{d}");
    assert!(
        d["message"].as_str().unwrap().contains("replay lock"),
        "{d}"
    );
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    std::fs::remove_file(f.root.path().join("migrations/0002_unlock.sql")).unwrap();
    assert_eq!(f.command("plan")["outcome"], "pass");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// The scratch database's privileges (as sets), connection limit, comment
/// and settings, and the scratch role's settings, in `f`'s scratch.
fn database_state(f: &Fixture) -> String {
    scratch_admin(f)
        .query_one(
            "SELECT coalesce((SELECT string_agg(e, ',' ORDER BY e) FROM (SELECT a.grantor::regrole||'>'||a.grantee||':'||a.privilege_type||':'||a.is_grantable AS e FROM aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) a) x), '-')
              ||' | '||d.datconnlimit||' | '||coalesce(shobj_description(d.oid, 'pg_database'), '-')
              ||' | '||coalesce((SELECT string_agg(s.setdatabase||'/'||s.setrole||'='||array_to_string(s.setconfig, ';'), ',' ORDER BY s.setdatabase, s.setrole) FROM pg_db_role_setting s WHERE s.setdatabase=d.oid OR s.setrole=d.datdba), '-')
             FROM pg_database d WHERE d.datname=current_database()",
            &[],
        )
        .unwrap()
        .get(0)
}

/// #430 review: histories #456 accepted change the scratch database and the
/// scratch role in ways cleanup can undo, so they still plan: settings
/// (also a list the database already had, written back element by
/// element), privileges, a connection limit and a comment of the database,
/// settings of the role, and `public` dropped and created again for
/// `pg_database_owner`. Cleanup restores each, and the next plan gets the
/// same digest.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn scratch_database_and_role_settings_are_restored_after_replay() {
    let mut f = Fixture::new();
    f.admin
        .batch_execute(&format!(
            "ALTER DATABASE {0} SET search_path TO \"$user\", public, \"odd, name\"; COMMENT ON DATABASE {0} IS 'scratch'",
            f.scratch
        ))
        .unwrap();
    let public = public_state(&f);
    let (left, state) = (scratch_leftovers(&f, &public), database_state(&f));
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int PRIMARY KEY);");
    let on_db =
        |what: &str| format!("DO $$ BEGIN EXECUTE format('{what}', current_database()); END $$;");
    for sql in [
        on_db("ALTER DATABASE %I SET search_path TO app, public"),
        on_db("GRANT CONNECT ON DATABASE %I TO PUBLIC"),
        on_db("REVOKE CONNECT ON DATABASE %I FROM PUBLIC"),
        on_db(&format!("GRANT CONNECT ON DATABASE %I TO {}", f.target)),
        "DROP SCHEMA public; CREATE SCHEMA public AUTHORIZATION pg_database_owner; GRANT USAGE ON SCHEMA public TO PUBLIC;".into(),
        on_db("ALTER DATABASE %I RESET ALL"),
        on_db("ALTER DATABASE %I SET timezone = ''Europe/Paris''"),
        on_db("ALTER DATABASE %I CONNECTION LIMIT 50"),
        on_db("REVOKE TEMPORARY ON DATABASE %I FROM PUBLIC"),
        on_db("COMMENT ON DATABASE %I IS ''replayed''"),
        "DO $$ BEGIN EXECUTE 'ALTER ROLE CURRENT_USER SET work_mem = ''8MB'''; END $$;".into(),
        on_db("ALTER ROLE CURRENT_USER IN DATABASE %I SET work_mem = ''8MB''"),
    ] {
        f.sql("0002_case.sql", &sql);
        let r = f.command("plan");
        assert_eq!(r["outcome"], "pass", "{sql}: {r}");
        assert_eq!(r["scratch"]["cleanup"], "pass", "{sql}: {r}");
        assert_eq!(scratch_leftovers(&f, &public), left, "{sql}: {r}");
        assert_eq!(database_state(&f), state, "{sql}: {r}");
        assert_eq!(f.command("plan")["plan_digest"], r["plan_digest"], "{sql}");
    }
}

/// Run `sql` as `f`'s scratch role in scratch, then wait until that session
/// has ended: a plan takes another connected session of the scratch role
/// for an unfinished replay that may still be running.
fn as_scratch_role(f: &Fixture, sql: &str) {
    let mut owner = Client::connect(&f.scratch_url, NoTls).unwrap();
    owner.batch_execute(sql).unwrap();
    drop(owner);
    Probe::new(f).wait(
        &format!(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND usename='{}')",
            f.scratch
        ),
        "the scratch role's session ending",
    );
}

/// Run `command` on a manifest whose target is `f`'s scratch database (as
/// another project could be configured) and whose scratch is `f`'s target.
fn command_on_scratch_as_target(f: &Fixture, command: &str) -> Value {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("migrations")).unwrap();
    std::fs::write(
        root.path().join("ntnt.toml"),
        format!(
            "[databases.app]\nengine = \"postgresql\"\nmigrations_dir = \"migrations\"\nschema = \"b\"\napproval_secret = \"DB_APPROVAL\"\n[databases.app.targets.test]\nconnection_secret = \"DB_TARGET\"\ndatabase = \"{0}\"\nrole = \"{0}\"\n[databases.app.scratch]\nconnection_secret = \"DB_SCRATCH\"\ndatabase = \"{1}\"\nrole = \"{1}\"\ndisposable = true\n[secrets.DB_TARGET]\n[secrets.DB_SCRATCH]\n[secrets.DB_APPROVAL]\n",
            f.scratch, f.target
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["db", command, "--target", "test", "--json"])
        .env("DB_TARGET", &f.scratch_url)
        .env("DB_SCRATCH", &f.target_url)
        .env_remove("DB_APPROVAL")
        .env("NTNT_SECRETS_PROVIDER", "env")
        .env("NTNT_ENV", "development")
        .current_dir(root.path())
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
}

/// #430 review (P1): a scratch database that holds an unfinished replay's
/// marker but also what NTNT cannot prove that replay committed is refused
/// and keeps everything: another project's ledger (`_ntnt`, named as such),
/// objects written outside the replay's transactions, and a marker copied
/// from another database or cluster. Such a database used as a target is
/// refused with DB_TARGET_IS_SCRATCH. Once only the replay's leftovers are
/// there, also what an exception block (a subtransaction) created, the next
/// plan cleans them up.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn recovery_never_drops_what_it_cannot_prove_the_replay_committed() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql(
        "0001_types.sql",
        "CREATE TYPE app.mood AS ENUM ('ok'); CREATE TABLE app.t (id int, m app.mood);
         DO $$ BEGIN BEGIN CREATE TABLE app.in_block (id int); EXCEPTION WHEN duplicate_table THEN NULL; END; END $$;",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    // Another project, configured with this database as its target.
    let r = command_on_scratch_as_target(&f, "status");
    let d = diagnostic(&r, "DB_TARGET_IS_SCRATCH").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(names(&d["objects"]), ["schema:_ntnt_replay"], "{d}");
    // That project migrated here with an earlier NTNT: its ledger and data.
    as_scratch_role(
        &f,
        "CREATE SCHEMA _ntnt; CREATE TABLE _ntnt.schema_migrations_v2 (position int); INSERT INTO _ntnt.schema_migrations_v2 VALUES (1);
         CREATE SCHEMA b; CREATE TABLE b.accounts (id int PRIMARY KEY, name text); INSERT INTO b.accounts VALUES (1, 'kept'), (2, 'kept');",
    );
    let mut owner = scratch_admin(&f);
    let kept = |c: &mut Client| -> (i64, bool) {
        let r = c
            .query_one(
                "SELECT (SELECT count(*) FROM b.accounts), to_regnamespace('_ntnt_replay') IS NOT NULL AND to_regclass('app.t') IS NOT NULL",
                &[],
            )
            .unwrap();
        (r.get(0), r.get(1))
    };
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(names(&d["objects"]), ["schema:_ntnt"], "{d}");
    assert!(
        d["message"].as_str().unwrap().contains("migration ledger"),
        "{d}"
    );
    assert!(r["scratch"]["recovered"].is_null(), "{r}");
    assert_eq!(r["scratch"]["cleanup"], "not_needed", "{r}");
    assert_eq!(kept(&mut owner), (2, true));
    assert!(owner
        .query_one(
            "SELECT to_regclass('_ntnt.schema_migrations_v2') IS NOT NULL",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
    // Without the ledger, what was written outside the replay is named.
    as_scratch_role(&f, "DROP SCHEMA _ntnt CASCADE");
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
    let objects = names(&d["objects"]);
    assert!(objects.contains(&"schema b"), "{d}");
    assert!(objects.contains(&"table b.accounts"), "{d}");
    assert!(!objects.iter().any(|o| o.contains("app.")), "{d}");
    assert_eq!(kept(&mut owner), (2, true));
    as_scratch_role(&f, "DROP SCHEMA b CASCADE");
    // The genuine marker still authorizes the replay's subtransaction table.
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    let r = command_on_scratch_as_target(&f, "status");
    assert!(diagnostic(&r, "DB_TARGET_IS_SCRATCH").is_none(), "{r}");

    // A different interrupted replay: check a marker that names another
    // database or cluster, then restore its original bytes, but not its writer.
    crash_during_replay(&f);
    let mut admin = scratch_admin(&f);
    for (column, tamper, cast) in [
        (
            "database_oid",
            "UPDATE _ntnt_replay.replay_v1 SET database_oid = database_oid::int8 + 1",
            "oid",
        ),
        (
            "system_identifier",
            "UPDATE _ntnt_replay.replay_v1 SET system_identifier = system_identifier || '0'",
            "text",
        ),
    ] {
        let original: String = admin
            .query_one(
                &format!("SELECT {column}::text FROM _ntnt_replay.replay_v1"),
                &[],
            )
            .unwrap()
            .get(0);
        admin.batch_execute(tamper).unwrap();
        let r = f.command("plan");
        let d = diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").unwrap_or_else(|| panic!("{r}"));
        assert!(
            d["message"].as_str().unwrap().contains("copied here"),
            "{d}"
        );
        let left: bool = owner
            .query_one(
                "SELECT to_regnamespace('_ntnt_replay') IS NOT NULL AND to_regclass('app.t') IS NOT NULL",
                &[],
            )
            .unwrap()
            .get(0);
        assert!(left, "{column}: the leftovers were dropped");
        admin
            .execute(
                &format!("UPDATE _ntnt_replay.replay_v1 SET {column} = $1::text::{cast}"),
                &[&original],
            )
            .unwrap();
    }
    let r = f.command("plan");
    assert!(diagnostic(&r, "DB_SCRATCH_NOT_EMPTY").is_some(), "{r}");
    assert!(r["scratch"]["recovered"].is_null(), "{r}");
    assert!(admin.query_one("SELECT to_regclass('_ntnt_replay.replay_v1') IS NOT NULL AND to_regclass('app.in_block') IS NOT NULL", &[]).unwrap().get::<_,bool>(0));
}

/// #430 review: cleanup drops nothing without the replay lock. A migration
/// released it and another session took it, so cleanup fails with
/// DB_SCRATCH_CLEANUP and keeps what the replay committed; the next plan,
/// holding the lock again, recovers it.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn cleanup_without_the_replay_lock_drops_nothing_and_the_next_plan_recovers() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    f.sql(
        "0002_unlock.sql",
        "SELECT pg_catalog.pg_advisory_unlock_all(); SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    let mut holder = scratch_admin(&f);
    holder
        .batch_execute("SELECT pg_advisory_lock(4242)")
        .unwrap();
    let mut child = spawn_plan(&f);
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid=4242 AND objsubid=1 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND NOT granted)";
    wait_for(&f, waiting, &mut child, "replay waiting in 0002");
    holder
        .batch_execute("SELECT pg_advisory_lock(1853124212, 430); SELECT pg_advisory_unlock(4242)")
        .unwrap();
    let r = report(child);
    assert!(diagnostic(&r, "DB_REPLAY_UNSUPPORTED").is_some(), "{r}");
    let d = diagnostic(&r, "DB_SCRATCH_CLEANUP").unwrap_or_else(|| panic!("{r}"));
    assert!(
        d["message"].as_str().unwrap().contains("replay lock"),
        "{d}"
    );
    assert_eq!(r["scratch"]["cleanup"], "unknown", "{r}");
    let kept: bool = holder
        .query_one(
            "SELECT to_regclass('app.t') IS NOT NULL AND to_regnamespace('_ntnt_replay') IS NOT NULL",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(kept, "cleanup dropped without the replay lock");
    holder
        .batch_execute("SELECT pg_advisory_unlock(1853124212, 430)")
        .unwrap();
    std::fs::remove_file(f.root.path().join("migrations/0002_unlock.sql")).unwrap();
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// #430 review: a marker the replay committed that another session drops
/// while the replay runs fails cleanup with DB_SCRATCH_CLEANUP, so the
/// results are discarded, and nothing is dropped without it.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_committed_marker_that_disappears_fails_cleanup() {
    let f = Fixture::new();
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    let mut holder = scratch_admin(&f);
    holder
        .batch_execute("SELECT pg_advisory_lock(4242)")
        .unwrap();
    let mut child = spawn_plan(&f);
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid=4242 AND objsubid=1 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND NOT granted)";
    wait_for(&f, waiting, &mut child, "replay waiting in 0002");
    holder
        .batch_execute("DROP SCHEMA _ntnt_replay CASCADE; SELECT pg_advisory_unlock(4242)")
        .unwrap();
    let r = report(child);
    let d = diagnostic(&r, "DB_SCRATCH_CLEANUP").unwrap_or_else(|| panic!("{r}"));
    assert!(d["message"].as_str().unwrap().contains("is gone"), "{d}");
    assert_eq!(r["scratch"]["cleanup"], "unknown", "{r}");
    assert_ne!(r["outcome"], "pass", "{r}");
    assert!(holder
        .query_one("SELECT to_regclass('app.t') IS NOT NULL", &[])
        .unwrap()
        .get::<_, bool>(0));
}

/// The plan's report; a plan still running after LOCK_WAIT_DEADLINE is
/// killed and fails the test (its output is read meanwhile, so a full pipe
/// cannot hold it up).
fn report_within(child: std::process::Child, what: &str) -> Value {
    let id = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(LOCK_WAIT_DEADLINE) {
        Ok(output) => {
            let output = output.unwrap();
            serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
        }
        Err(_) => {
            let _ = std::process::Command::new("kill")
                .args(["-9", &id.to_string()])
                .status();
            panic!("{what}: the plan did not return within {LOCK_WAIT_DEADLINE:?}");
        }
    }
}

/// #430 round 2: cleanup waits at most 2 seconds for each of its locks. A
/// session that holds a lock on a table the replay committed, until the plan
/// has returned, makes cleanup fail with DB_SCRATCH_CLEANUP naming that
/// session, and keep what the replay committed and the marker; a cleanup
/// that waited for the lock would never return before the hang guard. Once
/// the lock is gone, the next plan recovers.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_lock_on_a_replayed_table_fails_cleanup_fast_and_the_next_plan_recovers() {
    let f = Fixture::new();
    let public = public_state(&f);
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    let mut holder = scratch_admin(&f);
    holder
        .batch_execute("SELECT pg_advisory_lock(4242)")
        .unwrap();
    let mut child = spawn_plan(&f);
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid=4242 AND objsubid=1 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND NOT granted)";
    wait_for(&f, waiting, &mut child, "replay waiting in 0002");
    let mut blocker = scratch_admin(&f);
    blocker
        .batch_execute("BEGIN; LOCK TABLE app.t IN ACCESS SHARE MODE")
        .unwrap();
    let row = blocker
        .query_one("SELECT pg_backend_pid(), current_user::text", &[])
        .unwrap();
    let (pid, role): (i32, String) = (row.get(0), row.get(1));
    holder
        .batch_execute("SELECT pg_advisory_unlock(4242)")
        .unwrap();
    let r = report_within(child, "cleanup blocked by a lock on app.t");
    let d = diagnostic(&r, "DB_SCRATCH_CLEANUP").unwrap_or_else(|| panic!("{r}"));
    let message = d["message"].as_str().unwrap();
    assert!(message.contains("55P03"), "{d}");
    assert!(message.contains(&format!("pid {pid} (role {role})")), "{d}");
    assert!(
        d["next_action"]
            .as_str()
            .unwrap()
            .contains("rerun plan, status or verify")
            && d["next_action"].as_str().unwrap().contains("fresh"),
        "{d}"
    );
    assert_eq!(r["scratch"]["cleanup"], "unknown", "{r}");
    let kept: bool = holder
        .query_one(
            "SELECT to_regclass('app.t') IS NOT NULL AND to_regnamespace('_ntnt_replay') IS NOT NULL",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(
        kept,
        "cleanup dropped what the replay committed, or its marker"
    );
    blocker.batch_execute("ROLLBACK").unwrap();
    std::fs::remove_file(f.root.path().join("migrations/0002_wait.sql")).unwrap();
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert!(r["scratch"]["recovered"]["replay_id"].is_string(), "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// The scratch worker must honor the plan's explicit statement limit. A
/// real advisory lock remains held throughout; only native cancellation can
/// finish this step. A separate read verifies cleanup of the committed prefix.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_replay_cut_short_by_its_explicit_statement_limit_is_cleaned_up() {
    let f = Fixture::new();
    let public = public_state(&f);
    with_limits(&f, "statement_seconds = 2");
    f.sql("0001_base.sql", "CREATE TABLE app.t (id int);");
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout=0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    let mut holder = scratch_admin(&f);
    holder
        .batch_execute("SELECT pg_advisory_lock(4242)")
        .unwrap();
    let r = report_within(spawn_plan(&f), "explicit scratch statement timeout");
    let d = diagnostic(&r, "DB_POSTGRES").unwrap_or_else(|| panic!("{r}"));
    assert!(d["message"].as_str().unwrap().contains("57014"), "{d}");
    assert_eq!(d["source"], "0002_wait.sql");
    assert_eq!(r["scratch"]["cleanup"], "pass", "{r}");
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    holder
        .batch_execute("SELECT pg_advisory_unlock_all()")
        .unwrap();
    assert_eq!(f.command("plan")["outcome"], "pass");
}

/// #430 review (Greptile P1): a replay killed after a migration committed a
/// timezone for the scratch database leaves new sessions with it, which no
/// longer match the target. The next plan cleans the leftovers up first,
/// restoring the setting, and reports the mismatch; the one after passes.
#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
fn a_setting_an_unfinished_replay_left_is_restored_before_the_mismatch() {
    let f = Fixture::new();
    let public = public_state(&f);
    let state = database_state(&f);
    f.sql(
        "0001_timezone.sql",
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET timezone = ''Pacific/Chatham''', current_database()); END $$;
         CREATE TABLE app.t (id int);",
    );
    f.sql(
        "0002_wait.sql",
        "SET LOCAL lock_timeout = 0; SELECT pg_catalog.pg_advisory_xact_lock(4242);",
    );
    crash_during_replay(&f);
    assert_ne!(database_state(&f), state, "the crash left no setting");
    let r = f.command("plan");
    let d = diagnostic(&r, "DB_SCRATCH_MISMATCH").unwrap_or_else(|| panic!("{r}"));
    assert!(d["message"].as_str().unwrap().contains("rerun"), "{d}");
    assert_eq!(database_state(&f), state);
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
    std::fs::remove_file(f.root.path().join("migrations/0002_wait.sql")).unwrap();
    let r = f.command("plan");
    assert_eq!(r["outcome"], "pass", "{r}");
    assert_eq!(database_state(&f), state);
    assert_eq!(scratch_leftovers(&f, &public), Vec::<String>::new());
}

/// The #460 history: expressions and partitions' constraints that a dump and
/// restore stores differently, with controls it leaves as they are.
const RESTORE_HISTORY: [(&str, &str); 3] = [
    (
        "0001_checks.sql",
        include_str!("fixtures/db_restore/0001_checks.sql"),
    ),
    (
        "0002_partitions.sql",
        include_str!("fixtures/db_restore/0002_partitions.sql"),
    ),
    (
        "0003_positional.sql",
        include_str!("fixtures/db_restore/0003_positional.sql"),
    ),
];

/// `program` (`pg_dump`, `pg_restore`) of PostgreSQL `major`, the fixture
/// server's (client tools older than the server refuse it), from the image
/// `NTNT_DB_TEST_PG_IMAGE` (`{major}` replaced; CI's service image by
/// default), run with docker on the host network as the fixture's
/// administrator, in container `name`.
fn pg_tool(major: i32, program: &str, name: &str, args: &[&str]) -> Command {
    let image = std::env::var("NTNT_DB_TEST_PG_IMAGE")
        .unwrap_or_else(|_| "mirror.gcr.io/library/postgres:{major}".to_owned())
        .replace("{major}", &major.to_string());
    let config: postgres::Config = std::env::var("NTNT_DB_TEST_ADMIN")
        .expect("explicit disposable PostgreSQL fixture URL required")
        .parse()
        .unwrap();
    let host = match config.get_hosts().first() {
        Some(postgres::config::Host::Tcp(host)) => host.clone(),
        other => panic!("the fixture server must be reached over TCP, not {other:?}"),
    };
    let mut c = Command::new("docker");
    c.args(["run", "--rm", "-i", "--name", name, "--network", "host"])
        .args([
            "-e",
            "PGHOST",
            "-e",
            "PGPORT",
            "-e",
            "PGUSER",
            "-e",
            "PGPASSWORD",
            "-e",
            "PGSSLMODE",
        ])
        .arg(image)
        .arg(program)
        .args(args)
        .env("PGHOST", host)
        .env(
            "PGPORT",
            config
                .get_ports()
                .first()
                .copied()
                .unwrap_or(5432)
                .to_string(),
        )
        .env("PGUSER", config.get_user().unwrap_or("postgres"))
        .env(
            "PGPASSWORD",
            String::from_utf8_lossy(config.get_password().unwrap_or_default()).into_owned(),
        )
        .env("PGSSLMODE", "disable");
    c
}

/// The longest one `pg_tool` run may take, pulling its image included.
const PG_TOOL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// `child`'s exit status, or None once `deadline` passes, when it is killed
/// and reaped.
fn reap(
    child: &mut std::process::Child,
    deadline: std::time::Instant,
) -> Option<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The standard output of `program` (`pg_tool`) given `input`: standard
/// input is written, and standard output and error are read, on their own
/// threads, so a full pipe never blocks another. A run not done within
/// `PG_TOOL_DEADLINE` is killed with its container, and the test fails with
/// the program's name and standard error, as when it fails (#464 review).
fn run_pg_tool(major: i32, program: &str, args: &[&str], input: Vec<u8>) -> Vec<u8> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!(
        "ntnt-test-{program}-{}-{}",
        std::process::id(),
        RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let deadline = std::time::Instant::now() + PG_TOOL_DEADLINE;
    let mut child = pg_tool(major, program, &name, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{program}: docker did not start: {e}"));
    let mut stdin = child.stdin.take().unwrap();
    // Dropped once written, which closes it.
    std::thread::spawn(move || drop(stdin.write_all(&input)));
    let read = |mut pipe: Box<dyn Read + Send>| {
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = vec![];
            let _ = pipe.read_to_end(&mut bytes);
            let _ = tell.send(bytes);
        });
        told
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let status = reap(&mut child, deadline);
    if status.is_none() {
        // Killing docker's client leaves its container running.
        if let Ok(mut rm) = Command::new("docker")
            .args(["rm", "-f", &name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            reap(
                &mut rm,
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            );
        }
    }
    let rest = |told: std::sync::mpsc::Receiver<Vec<u8>>| {
        told.recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_default()
    };
    let (stdout, stderr) = (rest(stdout), rest(stderr));
    let stderr = String::from_utf8_lossy(&stderr);
    match status {
        None => panic!("{program} did not finish within {PG_TOOL_DEADLINE:?}: {stderr}"),
        Some(status) => assert!(status.success(), "{program} ({status}): {stderr}"),
    }
    stdout
}

/// A database restored with `pg_restore` from a `pg_dump -Fc` of `f`'s
/// target, owned by its role and declared as target `restored`; dropped
/// with the test.
struct Restored<'a> {
    f: &'a Fixture,
    name: String,
    url: String,
}
impl<'a> Restored<'a> {
    fn new(f: &'a Fixture) -> Self {
        let mut admin = admin_config().connect(NoTls).unwrap();
        let major: i32 = admin
            .query_one(
                "SELECT current_setting('server_version_num')::int / 10000",
                &[],
            )
            .unwrap()
            .get(0);
        let dump = run_pg_tool(major, "pg_dump", &["-Fc", "-d", &f.target], vec![]);
        assert!(!dump.is_empty(), "pg_dump wrote no archive");
        let name = format!("{}_restored", f.target);
        admin
            .batch_execute(&format!(
                "CREATE DATABASE {name} OWNER {} TEMPLATE template0",
                f.target
            ))
            .unwrap();
        let restored = Self {
            f,
            url: f
                .target_url
                .replace(&format!("dbname={}", f.target), &format!("dbname={name}")),
            name,
        };
        run_pg_tool(
            major,
            "pg_restore",
            &["--exit-on-error", "-d", &restored.name],
            dump,
        );
        let manifest = f.root.path().join("ntnt.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            &manifest,
            format!(
                "{text}\n[databases.app.targets.restored]\nconnection_secret = \"DB_RESTORED\"\ndatabase = \"{}\"\nrole = \"{}\"\n[secrets.DB_RESTORED]\n",
                restored.name, f.target
            ),
        )
        .unwrap();
        restored
    }
    fn command(&self, command: &str) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["db", command, "--target", "restored", "--json"])
            .env("DB_TARGET", &self.f.target_url)
            .env("DB_SCRATCH", &self.f.scratch_url)
            .env("DB_RESTORED", &self.url)
            .env_remove("DB_APPROVAL")
            .env("NTNT_SECRETS_PROVIDER", "env")
            .env("NTNT_ENV", "development")
            .current_dir(self.f.root.path())
            .output()
            .unwrap();
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
    }
    fn client(&self) -> Client {
        bounded(self.url.parse().unwrap()).connect(NoTls).unwrap()
    }
}
impl Drop for Restored<'_> {
    fn drop(&mut self) {
        if let Ok(mut admin) = admin_config().connect(NoTls) {
            let _ = admin.batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", self.name));
        }
    }
}

/// #460: a database restored with pg_dump and pg_restore verifies. The
/// restore stores AND and OR expressions re-associated, and partitions'
/// PRIMARY KEY and UNIQUE constraints with connoinherit set, which behave as
/// before; inspection compares them as a restore leaves them. A real change
/// to one of those expressions is still drift.
#[test]
#[ignore = "requires disposable PostgreSQL and docker; mandatory CI db catalog lane"]
fn a_database_restored_with_pg_dump_and_pg_restore_verifies() {
    let f = Fixture::new();
    for (name, sql) in RESTORE_HISTORY {
        f.sql(name, sql);
    }
    migrate_and_verify(&f);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(f.root.path().join("plan.json")).unwrap()).unwrap();
    // Stored as they are, those values are not restore-stable.
    assert_eq!(
        saved["plan"]["binding"]["canonicalization_version"], 2,
        "{saved}"
    );
    let restored = Restored::new(&f);
    // The restore did store them differently, as #460 found.
    const STORED: &str = "SELECT conname, pg_get_constraintdef(oid)||' '||connoinherit FROM pg_constraint \
        WHERE conname IN ('checks_executable_timeout','checks_not_between_or','observations_default_pkey','observations_2026_tenant_id_probe_run_id_observed_on_key') ORDER BY conname";
    let rows = |mut client: Client, query: &str| -> Vec<(String, String)> {
        client
            .query(query, &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    };
    let (before, after) = (rows(f.target(), STORED), rows(restored.client(), STORED));
    assert_eq!(before.len(), 4, "{before:?}");
    for (before, after) in before.iter().zip(&after) {
        assert_ne!(before, after);
    }
    // #464 review: so does it SQL-standard bodies that name an argument by
    // its position.
    const BODIES: &str = "SELECT proname::text, pg_get_functiondef(oid) FROM pg_proc \
        WHERE proname IN ('in_range_positional','in_range_atomic') ORDER BY proname";
    let (before, after) = (rows(f.target(), BODIES), rows(restored.client(), BODIES));
    assert_eq!(before.len(), 2, "{before:?}");
    for (before, after) in before.iter().zip(&after) {
        assert!(
            before.1.contains("$1") && before.1 != after.1,
            "{before:?} {after:?}"
        );
    }
    for command in ["status", "verify", "plan"] {
        let r = restored.command(command);
        assert_eq!(r["outcome"], "pass", "{command}: {r}");
    }
    // A real out-of-band change to one of them is drift, on that object only.
    restored
        .client()
        .batch_execute("ALTER TABLE app.checks DROP CONSTRAINT checks_executable_timeout, ADD CONSTRAINT checks_executable_timeout CHECK (timeout_ms BETWEEN 1000 AND 16000 AND timeout_ms % 1000 = 0)")
        .unwrap();
    let r = restored.command("verify");
    assert!(has_code(&r, "DB_DRIFT"), "{r}");
    assert!(
        drifted(&r, "constraint:checks.checks_executable_timeout", "changed"),
        "{r}"
    );
    assert_eq!(
        r["drift"]["differences"].as_array().unwrap().len(),
        1,
        "{r}"
    );
}
