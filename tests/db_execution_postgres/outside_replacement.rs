use super::{code, Fixture};

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_binds_constraint_comments_to_the_approval() {
    let f = Fixture::new();
    let mut target = f.target();
    target.batch_execute("CREATE TABLE public.legacy(id int PRIMARY KEY, CONSTRAINT positive CHECK (id>0)); INSERT INTO public.legacy VALUES (7); COMMENT ON CONSTRAINT positive ON public.legacy IS 'fixture-note-one'").unwrap();
    f.sql("0001_anchor.sql", "CREATE TABLE app.anchor(id int)");
    f.sql(
        "0002_replace.sql",
        "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(replacement_id bigint)",
    );
    let original = f.plan("original.json");
    target
        .batch_execute("COMMENT ON CONSTRAINT positive ON public.legacy IS 'fixture-note-two'")
        .unwrap();
    let old = f.apply("original.json", original["plan_digest"].as_str());
    assert!(code(&old, "DB_PLAN_STALE"), "{}", old["diagnostics"]);
    assert!(code(
        &f.command_args("verify", &["--against", "original.json"]),
        "DB_PLAN_STALE"
    ));
    assert!(target.query_one("SELECT id=7 AND to_regnamespace('_ntnt') IS NULL AND to_regclass('app.anchor') IS NULL AND obj_description(k.oid,'pg_constraint')='fixture-note-two' FROM public.legacy, pg_constraint k WHERE k.conrelid='public.legacy'::regclass AND k.conname='positive'", &[]).unwrap().get::<_,bool>(0));

    let changed = f.plan("changed.json");
    let fingerprint = |p: &serde_json::Value| {
        p["plan"]["execution"]["outside_replacements"][0]["before_fingerprint"].clone()
    };
    assert_ne!(fingerprint(&changed), fingerprint(&original));
    assert_ne!(changed["plan_digest"], original["plan_digest"]);
    assert!(!changed.to_string().contains("fixture-note-"));
    target
        .batch_execute("COMMENT ON CONSTRAINT legacy_pkey ON public.legacy IS 'fixture-note-key'")
        .unwrap();
    let current = f.plan("current.json");
    assert_ne!(fingerprint(&current), fingerprint(&changed));
    assert_eq!(
        f.command_args("verify", &["--against", "current.json"])["plan_validation"]["outcome"],
        "pass"
    );
    // Resume with just the replacement pending: the lock-time check, not the
    // preflight for a later step, must notice a removed comment as well.
    let path = f.root.path().join("migrations/0002_replace.sql");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let anchor = f.plan("anchor.json");
    assert_eq!(
        f.apply("anchor.json", anchor["plan_digest"].as_str())["outcome"],
        "pass"
    );
    std::fs::write(path, bytes).unwrap();
    target
        .batch_execute("COMMENT ON CONSTRAINT positive ON public.legacy IS NULL")
        .unwrap();
    let apply = || f.apply("current.json", current["plan_digest"].as_str());
    assert!(code(&apply(), "DB_PLAN_STALE"));
    assert!(target.query_one("SELECT id=7 AND (SELECT count(*) FROM _ntnt.schema_migrations_v2)=1 FROM public.legacy", &[]).unwrap().get::<_,bool>(0));
    target
        .batch_execute("COMMENT ON CONSTRAINT positive ON public.legacy IS 'fixture-note-two'")
        .unwrap();
    assert_eq!(apply()["outcome"], "pass");
    target
        .batch_execute("INSERT INTO public.legacy(replacement_id) VALUES (8)")
        .unwrap();
    assert_eq!(apply()["progress"][1]["state"], "already_applied");
    assert_eq!(
        target
            .query_one("SELECT replacement_id FROM public.legacy", &[])
            .unwrap()
            .get::<_, i64>(0),
        8
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_binds_reviewed_table_until_its_step() {
    for stale in [false, true] {
        let f = Fixture::new();
        let mut target = f.target();
        target
            .batch_execute(
                "CREATE TABLE public.legacy(id int PRIMARY KEY, label text); \
                 CREATE INDEX legacy_label ON public.legacy(label); \
                 INSERT INTO public.legacy VALUES (19,'original')",
            )
            .unwrap();
        f.sql("0001_anchor.sql", "CREATE TABLE app.anchor(id int);");
        f.sql("0002_replace.sql", "CREATE TABLE app.audit(id int); DROP TABLE IF EXISTS public.legacy RESTRICT; CREATE INDEX audit_id ON app.audit(id); CREATE TABLE public.legacy(replacement_id bigint);");
        let plan = f.plan("plan.json");
        let evidence = &plan["plan"]["execution"]["outside_replacements"][0];
        assert_eq!(evidence["object"], "public.relation:legacy");
        assert_eq!(evidence["position"], 2);
        assert_eq!(evidence["before_fingerprint"].as_str().unwrap().len(), 64);
        let against = || f.command_args("verify", &["--against", "plan.json"]);
        assert_eq!(against()["plan_validation"]["outcome"], "pass");
        if stale {
            target
                .batch_execute("ALTER INDEX public.legacy_label SET (fillfactor=70)")
                .unwrap();
        }
        let apply = || f.apply("plan.json", plan["plan_digest"].as_str());
        let result = apply();
        if stale {
            assert!(code(&result, "DB_PLAN_STALE"), "{result}");
            let row = target.query_one("SELECT id, label, to_regclass('_ntnt.schema_migrations_v2') IS NULL FROM public.legacy JOIN pg_class ON oid='public.legacy_label'::regclass WHERE reloptions @> ARRAY['fillfactor=70']", &[]).unwrap();
            assert_eq!(row.get::<_, i32>(0), 19);
            assert_eq!(row.get::<_, String>(1), "original");
            assert!(row.get::<_, bool>(2));
            assert!(code(&against(), "DB_PLAN_STALE"));
        } else {
            assert_eq!(result["outcome"], "pass", "{result}");
            assert!(target.query_one("SELECT NOT EXISTS (SELECT FROM public.legacy) AND to_regclass('public.legacy_label') IS NULL AND to_regclass('public.legacy_pkey') IS NULL", &[]).unwrap().get::<_, bool>(0));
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

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_rejects_a_no_op_and_an_independent_index_dependent() {
    let f = Fixture::new();
    let mut target = f.target();
    target.batch_execute("CREATE TABLE public.legacy(id int PRIMARY KEY, label text); CREATE INDEX label_idx ON public.legacy(label); INSERT INTO public.legacy VALUES (7,'kept')").unwrap();
    f.sql(
        "0001_replace.sql",
        "CREATE TABLE IF NOT EXISTS public.legacy(id bigint)",
    );
    assert!(code(&f.command("plan"), "DB_DRIFT"));
    f.sql(
        "0001_replace.sql",
        "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(id bigint)",
    );
    let approved = f.plan("plan.json");
    // This view references the index itself, not the heap or its columns.
    target
        .batch_execute("CREATE VIEW public.lookup AS SELECT 'public.label_idx'::regclass AS idx")
        .unwrap();
    let blocked = f.command("plan");
    assert!(code(&blocked, "DB_DRIFT"), "{blocked}");
    assert!(blocked["plan"]["execution"]
        .get("outside_replacements")
        .is_none());
    let stale = f.apply("plan.json", approved["plan_digest"].as_str());
    assert!(code(&stale, "DB_PLAN_STALE"), "{stale}");
    assert!(target.query_one("SELECT id=7 AND label='kept' AND idx='public.label_idx'::regclass AND to_regclass('_ntnt.schema_migrations_v2') IS NULL FROM public.legacy CROSS JOIN public.lookup", &[]).unwrap().get::<_,bool>(0));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_preserves_an_index_comment_committed_during_drop() {
    let mut f = Fixture::new();
    let mut target = f.target();
    target
        .batch_execute(
            "CREATE TABLE public.legacy(id int PRIMARY KEY); INSERT INTO public.legacy VALUES (7)",
        )
        .unwrap();
    f.sql(
        "0001_replace.sql",
        "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(id bigint)",
    );
    let approved = f.plan("plan.json");
    // COMMENT holds ShareUpdateExclusive on the backing index, not the heap.
    // pg_class and pg_index are unchanged; the new row is in pg_description.
    target
        .batch_execute("BEGIN; COMMENT ON INDEX public.legacy_pkey IS 'revision'")
        .unwrap();
    let child = super::spawn_plan(&f, "plan.json", &approved);
    let (_, _, waiting) = super::lock_waiter(&mut f);
    target.batch_execute("COMMIT").unwrap();
    let stale = super::result_within(child);
    assert!(
        waiting.contains("DROP TABLE IF EXISTS public.legacy"),
        "{waiting}"
    );
    assert!(code(&stale, "DB_PLAN_STALE"), "{stale}");
    assert!(target.query_one("SELECT id=7 AND obj_description('public.legacy_pkey'::regclass, 'pg_class')='revision' AND to_regclass('_ntnt.schema_migrations_v2') IS NULL FROM public.legacy", &[]).unwrap().get::<_,bool>(0));
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_explains_statement_placement_and_accepts_guarded_create_after_drop() {
    let f = Fixture::new();
    let mut target = f.target();
    target
        .batch_execute("CREATE TABLE public.legacy(id int); INSERT INTO public.legacy VALUES (7)")
        .unwrap();
    let file = "0001_replace.sql";
    let replace = "DROP TABLE IF EXISTS public.legacy; CREATE TABLE IF NOT EXISTS public.legacy(new_id bigint);";
    let comment = "COMMENT ON SCHEMA app IS 'private-test-comment'";
    f.sql(file, &format!("{comment}; {replace}"));
    let blocked = f.command("plan");
    let d = blocked["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "DB_DRIFT")
        .unwrap();
    let advice = d["next_action"].as_str().unwrap();
    assert!(
        advice.contains("COMMENT ON") && advice.contains("before"),
        "{advice}"
    );
    assert!(!d.to_string().contains("private-test-comment"));
    assert!(target
        .query_one(
            "SELECT id=7 AND to_regnamespace('_ntnt') IS NULL FROM public.legacy",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));

    f.sql(file, &format!("{replace} {comment}"));
    let plan = f.plan("review.json");
    assert_eq!(
        plan["plan"]["execution"]["outside_replacements"][0]["object"],
        "public.relation:legacy"
    );
    assert_eq!(
        f.apply("review.json", plan["plan_digest"].as_str())["outcome"],
        "pass"
    );
    target
        .batch_execute("INSERT INTO public.legacy(new_id) VALUES (8)")
        .unwrap();
    assert_eq!(
        f.apply("review.json", plan["plan_digest"].as_str())["progress"][0]["state"],
        "already_applied"
    );
    assert_eq!(
        target
            .query_one("SELECT new_id FROM public.legacy", &[])
            .unwrap()
            .get::<_, i64>(0),
        8
    );
}

#[test]
#[ignore = "requires disposable PostgreSQL; mandatory CI execution lane"]
fn outside_replacement_reports_the_conflicting_step_and_object() {
    let f = Fixture::new();
    let mut target = f.target();
    target
        .batch_execute("CREATE TABLE public.legacy(id int); INSERT INTO public.legacy VALUES (7)")
        .unwrap();
    f.sql(
        "0001_existing.sql",
        "CREATE TABLE IF NOT EXISTS public.legacy(id int)",
    );
    f.sql(
        "0002_replace.sql",
        "DROP TABLE IF EXISTS public.legacy; CREATE TABLE public.legacy(new_id bigint)",
    );
    let blocked = f.command("plan");
    let d = blocked["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "DB_DRIFT")
        .unwrap();
    assert_eq!(d["source"], "0001_existing.sql");
    assert_eq!(d["objects"], serde_json::json!(["public.relation:legacy"]));
    assert!(target
        .query_one(
            "SELECT id=7 AND to_regnamespace('_ntnt') IS NULL FROM public.legacy",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0));
}
