use super::{code, Fixture};

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_binds_reviewed_table_until_its_step() {
    for stale in [false, true] {
        let f = Fixture::new();
        let mut target = f.target();
        target
            .batch_execute(
                "CREATE TABLE public.legacy(id int); INSERT INTO public.legacy VALUES (19)",
            )
            .unwrap();
        f.sql("0001_anchor.sql", "CREATE TABLE app.anchor(id int);");
        f.sql("0002_replace.sql", "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(replacement_id bigint);");
        let plan = f.plan("plan.json");
        let evidence = &plan["plan"]["execution"]["outside_replacements"][0];
        assert_eq!(evidence["object"], "public.relation:legacy");
        assert_eq!(evidence["position"], 2);
        assert_eq!(evidence["before_fingerprint"].as_str().unwrap().len(), 64);
        let against = || f.command_args("verify", &["--against", "plan.json"]);
        assert_eq!(against()["plan_validation"]["outcome"], "pass");
        if stale {
            target
                .batch_execute("ALTER TABLE public.legacy ADD COLUMN extra text")
                .unwrap();
        }
        let apply = || f.apply("plan.json", plan["plan_digest"].as_str());
        let result = apply();
        if stale {
            assert!(code(&result, "DB_PLAN_STALE"), "{result}");
            let row = target.query_one("SELECT id, extra, to_regclass('_ntnt.schema_migrations_v2') IS NULL FROM public.legacy", &[]).unwrap();
            assert_eq!(row.get::<_, i32>(0), 19);
            assert!(row.get::<_, bool>(2));
            assert!(code(&against(), "DB_PLAN_STALE"));
        } else {
            assert_eq!(result["outcome"], "pass", "{result}");
            target
                .batch_execute("INSERT INTO public.legacy(replacement_id) VALUES (20)")
                .unwrap();
            assert_eq!(apply()["progress"][1]["state"], "already_applied");
            assert_eq!(f.command("verify")["outcome"], "pass");
        }
    }
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_rechecks_after_waiting_for_ddl() {
    let mut f = Fixture::new();
    let mut target = f.target();
    target
        .batch_execute("CREATE TABLE public.legacy(id int); INSERT INTO public.legacy VALUES(5)")
        .unwrap();
    f.sql("0001_anchor.sql", "CREATE TABLE app.anchor(id int);");
    let initial = f.plan("initial.json");
    assert_eq!(
        f.apply("initial.json", initial["plan_digest"].as_str())["outcome"],
        "pass"
    );
    f.sql(
        "0002_replace.sql",
        "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(replacement_id bigint);",
    );
    let plan = f.plan("plan.json");
    target
        .batch_execute("BEGIN; ALTER TABLE public.legacy ADD COLUMN revision int DEFAULT 42")
        .unwrap();
    let child = super::spawn_plan(&f, "plan.json", &plan);
    super::wait_locked(&mut f, 1);
    target.batch_execute("COMMIT").unwrap();
    let result = super::result_within(child);
    assert!(code(&result, "DB_PLAN_STALE"), "{result}");
    let row=target.query_one("SELECT id,revision,(SELECT count(*) FROM _ntnt.schema_migrations_v2) FROM public.legacy",&[]).unwrap();
    assert_eq!(
        (
            row.get::<_, i32>(0),
            row.get::<_, i32>(1),
            row.get::<_, i64>(2)
        ),
        (5, 42, 1)
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_does_not_take_over_an_owned_sequence_or_managed_drift() {
    let f = Fixture::new();
    f.sql("0001_anchor.sql", "CREATE TABLE app.anchor(id int);");
    let initial = f.plan("initial.json");
    assert_eq!(
        f.apply("initial.json", initial["plan_digest"].as_str())["outcome"],
        "pass"
    );
    f.sql(
        "0002_replace.sql",
        "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(id bigint);",
    );
    let mut target = f.target();
    target
        .batch_execute("CREATE TABLE public.legacy(id serial)")
        .unwrap();
    let blocked = f.command("plan");
    assert!(code(&blocked, "DB_DRIFT"), "{blocked}");
    assert!(blocked["plan"]["execution"]
        .get("outside_replacements")
        .is_none());
    target.batch_execute("DROP TABLE public.legacy; CREATE TABLE public.legacy(id int); ALTER TABLE app.anchor ADD COLUMN extra int").unwrap();
    let drift = f.command("plan");
    assert!(code(&drift, "DB_DRIFT"), "{drift}");
    assert!(drift["drift"]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["object"] == "column:anchor.extra"));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_preserves_a_concurrent_column_grant() {
    let mut f = Fixture::new();
    let mut target = f.target();
    target
        .batch_execute("CREATE TABLE public.legacy(id int); INSERT INTO public.legacy VALUES (7)")
        .unwrap();
    f.sql(
        "0001_replace.sql",
        "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(replacement_id bigint);",
    );
    let plan = f.plan("plan.json");
    // Unlike ALTER TABLE this doesn't take a conflicting heap lock. The DROP
    // has to wait for the catalog row writer; it must not erase that grant.
    target
        .batch_execute("BEGIN; GRANT SELECT(id) ON public.legacy TO PUBLIC")
        .unwrap();
    let child = super::spawn_plan(&f, "plan.json", &plan);
    super::wait_locked(&mut f, 1);
    target.batch_execute("COMMIT").unwrap();
    let result = super::result_within(child);
    assert_ne!(result["outcome"], "pass", "{result}");
    let row=target.query_one("SELECT id,to_regclass('_ntnt.schema_migrations_v2') IS NULL,has_column_privilege('public','public.legacy','id','SELECT') FROM public.legacy",&[]).unwrap();
    assert_eq!(
        (
            row.get::<_, i32>(0),
            row.get::<_, bool>(1),
            row.get::<_, bool>(2)
        ),
        (7, true, true)
    );
}
