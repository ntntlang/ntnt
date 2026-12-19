use super::*;
use std::time::{Duration, Instant};

fn with_store(url: &str, test: impl FnOnce(&Value)) {
    let _guard = tests::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    JOB_RUNTIME.reset();
    *JOB_RUNTIME.kv_url.lock().unwrap() = url.into();
    let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
    test(&handle);
    JOB_RUNTIME.reset();
}

fn data(id: &str, status: &str) -> HashMap<String, Value> {
    HashMap::from([
        ("id".into(), Value::String(id.into())),
        ("type".into(), Value::String("HistoryTest".into())),
        ("queue".into(), Value::String("default".into())),
        ("status".into(), Value::String(status.into())),
        (
            "last_error".into(),
            Value::String("recorded failure".into()),
        ),
    ])
}

#[test]
fn queue_mutation_is_allowed_in_a_job_body_after_bootstrap() {
    with_store("sqlite::memory:", |handle| {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.tnt");
        std::fs::write(
            &app,
            r#"import { pause_queue } from "std/jobs"
job Operator on default { perform() { unwrap(pause_queue("mail")) } }"#,
        )
        .unwrap();
        JOB_RUNTIME.set_source_file(app.to_str().unwrap().into());
        let mut worker = create_job_interpreter().unwrap();
        let def = JOB_RUNTIME.get_job("Operator").unwrap().unwrap();
        execute_in_worker(&mut worker, &def, &HashMap::new()).unwrap();
        assert!(matches!(
            kv::kv_get(handle, "jobs:paused:mail").unwrap(),
            Value::String(_)
        ));
    });
}

fn assert_ttl(handle: &Value, key: &str, expected: Option<i64>) {
    let actual = kv::kv_ttl(handle, key).unwrap();
    match expected {
        Some(seconds) => assert!(
            matches!(actual, Some(n) if (seconds - 2..=seconds).contains(&n)),
            "{key}: {actual:?}, expected {expected:?}"
        ),
        None => assert_eq!(actual, None, "{key}"),
    }
}

#[test]
fn legacy_success_uses_the_total_when_additions_have_closed() {
    for other in ["dead", "succeeded"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("jobs.db");
        with_store(path.to_str().unwrap(), |h| {
            let meta = build_batch_meta("old", "old", "0", "sealed", 1, 1);
            kv::kv_set(h, "jobs:batch:old", &Value::Map(meta), None).unwrap();
            let db = rusqlite::Connection::open(&path).unwrap();
            // A second member joined and finished between the earlier total
            // read and the final decrement. Pending is back at one, total is two.
            db.execute_batch(&format!(
                "INSERT INTO _kv(key,value,type) VALUES
                ('jobs:batch:old:counter:pending','1','int'),
                ('jobs:batch:old:counter:total','1','int');
                CREATE TRIGGER finish_other BEFORE UPDATE OF value ON _kv
                WHEN OLD.key='jobs:batch:old:counter:pending' AND NEW.value='0'
                BEGIN
                  UPDATE _kv SET value='2' WHERE key='jobs:batch:old:counter:total';
                  UPDATE _kv SET value='1' WHERE key='jobs:batch:old:counter:{other}';
                END;"
            ))
            .unwrap();
            let mut job = data("first", "completed");
            job.insert("batch_id".into(), Value::String("old".into()));
            update_batch_on_terminal(h, &job, "first", "succeeded").unwrap();
            assert!(matches!(
                kv::kv_get(h, "jobs:batch:old:counter:total").unwrap(),
                Value::Int(2)
            ));
            assert!(matches!(
                kv::kv_get(h, "jobs:data:cb-old-on_complete").unwrap(),
                Value::Map(_)
            ));
            let success = kv::kv_get(h, "jobs:data:cb-old-on_success").unwrap();
            assert_eq!(
                matches!(success, Value::Map(_)),
                other == "succeeded",
                "{other}"
            );
        });
    }
}

fn conditional_contract(handle: &Value) {
    use history::Prepared;
    use kv::conditional::read;
    let key = "jobs:data:conditional";
    let pending = "jobs:pending:50:00000000000000000000:conditional";
    let unique = "jobs:unique:conditional";
    let mut job = data("conditional", "pending");
    job.insert("pending_key".into(), Value::String(pending.into()));
    job.insert("dedup_key".into(), Value::String(unique.into()));
    let create = Prepared::new(handle, key, None, job.clone()).unwrap();
    assert!(create.apply(handle).unwrap());
    // Lost acknowledgement: retry must not republish a claimed queue key.
    kv::kv_del(handle, pending).unwrap();
    assert!(create.apply(handle).unwrap());
    assert!(matches!(kv::kv_get(handle, pending).unwrap(), Value::Unit));
    let before = read(handle, key).unwrap();
    job.insert("status".into(), Value::String("retrying".into()));
    let retrying = Prepared::new(handle, key, before, job.clone()).unwrap();
    assert!(retrying.apply(handle).unwrap());
    let before = read(handle, key).unwrap();
    job.insert("status".into(), Value::String("completed".into()));
    let stale = Prepared::new(handle, key, before.clone(), job.clone()).unwrap();
    kv::kv_set(
        handle,
        unique,
        &Value::String("new-owner".into()),
        Some(3600),
    )
    .unwrap();
    job.insert("status".into(), Value::String("cancelled".into()));
    let cancel = Prepared::new(handle, key, before, job).unwrap();
    assert!(cancel.apply(handle).unwrap());
    assert!(
        !stale.apply(handle).unwrap(),
        "retry must not overwrite a concurrent cancellation"
    );
    assert!(matches!(kv::kv_get(handle,unique).unwrap(),Value::String(id) if id=="new-owner"));
    assert_ttl(handle, unique, Some(3600));
    kv::kv_expire(handle, key, 17).unwrap();
    assert!(cancel.apply(handle).unwrap());
    assert_ttl(handle, key, Some(17)); // ACK retry must not refresh history TTL.
    assert!(matches!(kv::kv_get(handle,unique).unwrap(),Value::String(id) if id=="new-owner"));
}

#[test]
fn manual_retry_does_not_index_a_delayed_job_ahead_of_due_work() {
    with_store("sqlite::memory:", |handle| {
        let when = format!("{:020}", i64::MAX);
        let key = format!("jobs:pending:05:{when}:waiting");
        let mut waiting = data("waiting", "retrying");
        waiting.insert("priority".into(), Value::Int(5));
        waiting.insert("scheduled_at".into(), Value::String(when));
        waiting.insert("pending_key".into(), Value::String(key.clone()));
        history::save(handle, "jobs:data:waiting", waiting).unwrap();
        kv::kv_set(handle, &key, &Value::String("waiting".into()), None).unwrap();
        assert!(matches!(
            retry_job_by_id("waiting").unwrap(),
            RetryResult::Requeued(_)
        ));
        let Value::Map(job) = kv::kv_get(handle, "jobs:data:waiting").unwrap() else {
            panic!()
        };
        let scheduled = key.replacen("05:", "05:s", 1);
        assert!(
            matches!(job.get("pending_key"), Some(Value::String(actual)) if actual == &scheduled)
        );
        assert!(
            matches!(kv::kv_get(handle, &scheduled).unwrap(), Value::String(id) if id == "waiting")
        );
        assert!(matches!(kv::kv_get(handle, &key).unwrap(), Value::Unit));
    });
}

// Force both orders at the snapshot boundary without racing a wall clock.
fn clear_retry_contract(handle: &Value) {
    let id = "clear-race";
    let key = "jobs:data:clear-race";
    let dead = || history::save(handle, key, data(id, "dead")).unwrap();
    let snapshot = || kv::conditional::read(handle, key).unwrap().unwrap();
    let clear = || {
        delete_jobs_filtered(DeleteJobsOpts {
            status: "dead".into(),
            older_than_secs: None,
        })
        .unwrap()
    };
    dead();
    let stale = snapshot();
    let mut next = data(id, "pending");
    let pending = "jobs:pending:50:00000000000000000000:clear-race";
    next.insert("pending_key".into(), Value::String(pending.into()));
    let retry = history::Prepared::new(handle, key, Some(stale), next).unwrap();
    assert_eq!(clear(), 1);
    assert!(!retry.apply(handle).unwrap());
    assert!(matches!(kv::kv_get(handle, pending).unwrap(), Value::Unit));
    assert_eq!(clear(), 0);

    dead();
    let old = snapshot();
    assert!(matches!(
        retry_job_by_id(id).unwrap(),
        RetryResult::Requeued(_)
    ));
    let live = snapshot();
    assert!(!kv::job_leases::delete_history(handle, id, &old).unwrap());
    assert_eq!(snapshot(), live);
    let Value::Map(job) = live.value() else {
        panic!()
    };
    let Some(Value::String(ready)) = job.get("pending_key") else {
        panic!()
    };
    assert!(matches!(kv::kv_get(handle, ready).unwrap(), Value::String(s) if s == id));

    let mut newer = job;
    newer.insert("status".into(), Value::String("dead".into()));
    let death = history::Prepared::new(handle, key, Some(live), newer).unwrap();
    assert!(death.apply(handle).unwrap());
    assert!(
        !kv::job_leases::delete_history(handle, id, &old).unwrap(),
        "a new death is not the old history"
    );
    assert_eq!(clear(), 1);
}

fn expiry_contract(handle: &Value, failed_ttl: i64, expire_history: impl FnOnce()) {
    clear_retry_contract(handle);
    conditional_contract(handle);
    for (state, ttl) in [
        ("completed", Some(30 * 86400)),
        ("cancelled", Some(30 * 86400)),
        ("dead", Some(90 * 86400)),
        ("failed", Some(90 * 86400)),
        ("expired", Some(90 * 86400)),
        ("pending", None),
        ("scheduled", None),
        ("retrying", None),
        ("active", None),
        ("unknown", None),
    ] {
        let key = format!("jobs:data:{state}");
        history::save(handle, &key, data(state, state)).unwrap();
        assert_ttl(handle, &key, ttl);
        let Value::Map(saved) = kv::kv_get(handle, &key).unwrap() else {
            panic!("missing history")
        };
        assert!(
            matches!(saved.get("last_error"), Some(Value::String(e)) if e == "recorded failure")
        );
    }
    // Retrying a terminal job strips its old TTL, using the public retry path.
    retry_job_by_id("dead").unwrap();
    assert_ttl(handle, "jobs:data:dead", None);
    cancel_job_by_id("pending", false).unwrap();
    assert_ttl(handle, "jobs:data:pending", Some(30 * 86400));
    for state in ["active", "claimed", "outcome_unknown"] {
        let key = format!("jobs:data:{state}");
        history::save(handle, &key, data(state, state)).unwrap();
        let before = kv::conditional::read(handle, &key).unwrap();
        for force in [false, true] {
            assert!(
                matches!(
                    cancel_job_by_id(state, force).unwrap(),
                    CancelResult::NotCancellable(_)
                ),
                "{state} force={force}"
            );
        }
        assert!(matches!(
            retry_job_by_id(state).unwrap(),
            RetryResult::NotRetryable(_)
        ));
        assert_eq!(kv::conditional::read(handle, &key).unwrap(), before);
        assert_ttl(handle, &key, None);
    }

    JOB_RUNTIME.history_retention.write().unwrap().failed_secs = Some(failed_ttl);
    history::save(handle, "jobs:data:renewed", data("renewed", "dead")).unwrap();
    assert_ttl(handle, "jobs:data:renewed", Some(failed_ttl));
    assert!(matches!(
        retry_job_by_id("renewed").unwrap(),
        RetryResult::Requeued(_)
    ));
    assert_ttl(handle, "jobs:data:renewed", None);
    let key = "jobs:data:short";
    history::save(handle, key, data("short", "dead")).unwrap();
    let expected = kv::conditional::read(handle, key)
        .unwrap()
        .expect("live history");
    let mut next = data("short", "pending");
    let pending = "jobs:pending:50:00000000000000000000:short";
    next.insert("pending_key".into(), Value::String(pending.into()));
    let stale = history::Prepared::new(handle, key, Some(expected), next).unwrap();
    kv::kv_set(
        handle,
        "jobs:unique:short",
        &Value::String("short".into()),
        Some(3600),
    )
    .unwrap();
    kv::kv_set(
        handle,
        "jobs:data:legacy",
        &Value::Map(data("legacy", "completed")),
        None,
    )
    .unwrap();
    // Disabled retention affects future writes, not deadlines already assigned.
    let disabled = Value::Map(HashMap::from([("enabled".into(), Value::Bool(false))]));
    *JOB_RUNTIME.history_retention.write().unwrap() =
        HistoryRetention::parse(Some(&disabled)).unwrap();
    history::save(handle, "jobs:data:forever", data("forever", "completed")).unwrap();
    assert_ttl(handle, "jobs:data:forever", None);
    assert_ttl(handle, "jobs:data:completed", Some(30 * 86400));
    expire_history();
    assert!(matches!(kv::kv_get(handle, key).unwrap(), Value::Unit));
    assert!(
        !stale.apply(handle).unwrap(),
        "expired history must fence a stale retry"
    );
    assert!(matches!(kv::kv_get(handle, key).unwrap(), Value::Unit));
    assert!(matches!(kv::kv_get(handle, pending).unwrap(), Value::Unit));
    assert!(!kv::kv_list(handle, Some("jobs:data:"))
        .unwrap()
        .contains(&"jobs:data:short".into()));
    assert!(
        matches!(kv::kv_get(handle, "jobs:unique:short").unwrap(), Value::String(s) if s == "short")
    );
    for key in [
        "jobs:data:dead",
        "jobs:data:scheduled",
        "jobs:data:retrying",
        "jobs:data:legacy",
        "jobs:data:forever",
    ] {
        assert!(
            matches!(kv::kv_get(handle, key).unwrap(), Value::Map(_)),
            "{key} must survive"
        );
    }
    let Value::Map(renewed) = kv::kv_get(handle, "jobs:data:renewed").unwrap() else {
        panic!("renewed job expired")
    };
    assert!(matches!(renewed.get("status"), Some(Value::String(s)) if s == "pending"));
    let Some(Value::String(queue_key)) = renewed.get("pending_key") else {
        panic!("missing queue key")
    };
    assert!(matches!(kv::kv_get(handle, queue_key).unwrap(), Value::String(id) if id == "renewed"));
}

#[test]
fn history_ttl_sqlite_contract() {
    with_store("sqlite::memory:", |handle| {
        kv::set_sqlite_test_time(handle, 100);
        expiry_contract(handle, 1, || kv::set_sqlite_test_time(handle, 101));
    });
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
fn history_ttl_redis_contract() {
    let url = std::env::var("NTNT_RETENTION_TEST_REDIS").expect("set disposable Redis test URL");
    with_store(&url, |handle| {
        let Value::NativeFunction { func: flush, .. } = kv::create_kv_module()["flush"] else {
            panic!()
        };
        flush(std::slice::from_ref(handle)).unwrap();
        // Redis owns its clock; use its native immediate expiry instead of racing it.
        expiry_contract(
            handle,
            HistoryRetention::default().failed_secs.unwrap(),
            || assert!(kv::kv_expire(handle, "jobs:data:short", 0).unwrap()),
        );
        kv::conditional::check_redis_reconnect(handle);
        kv::conditional::check_redis_acl_abort(handle);
        flush(std::slice::from_ref(handle)).unwrap();
    });
}

#[test]
fn history_configuration_is_validated_and_reuses_store() {
    with_store("sqlite::memory:", |handle| {
        let module = init();
        let Value::NativeFunction {
            func: configure, ..
        } = module["configure_queue"]
        else {
            panic!()
        };
        let mut opts = HashMap::from([
            ("store".into(), Value::String("sqlite::memory:".into())),
            (
                "retention".into(),
                Value::Map(HashMap::from([
                    ("completed_days".into(), Value::Int(7)),
                    ("failed_days".into(), Value::Int(14)),
                    ("resolution_days".into(), Value::Int(21)),
                ])),
            ),
        ]);
        configure(&[Value::Map(opts.clone())]).unwrap();
        assert_eq!(
            extract_kv_handle_info(handle).unwrap().store_id,
            JOB_RUNTIME
                .kv_handle_info
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .store_id
        );
        assert_eq!(
            JOB_RUNTIME
                .history_retention
                .read()
                .unwrap()
                .resolution_secs,
            21 * 86400
        );
        for (state, days) in [("completed", 7), ("dead", 14), ("resolved_non_success", 14)] {
            history::save(handle, state, data(state, state)).unwrap();
            assert_ttl(handle, state, Some(days * 86400));
        }
        for invalid in [
            Value::Unit,
            Value::Map(HashMap::from([("max_records".into(), Value::Int(1))])),
            Value::Map(HashMap::from([("completed_days".into(), Value::Int(0))])),
            Value::Map(HashMap::from([("resolution_days".into(), Value::Int(0))])),
            Value::Map(HashMap::from([(
                "resolution_days".into(),
                Value::Int(365001),
            )])),
            Value::Map(HashMap::from([("enabled".into(), Value::Int(1))])),
        ] {
            opts.insert("retention".into(), invalid);
            assert!(configure(&[Value::Map(opts.clone())]).is_err());
            assert_eq!(
                JOB_RUNTIME.history_retention.read().unwrap().completed_secs,
                Some(7 * 86400)
            );
        }
    });
}

#[test]
fn unique_expiry_does_not_let_an_old_owner_release_its_successor() {
    with_store("sqlite::memory:", |handle| {
        let submit = || {
            enqueue_internal(
                "Expiring",
                Value::Map(HashMap::new()),
                &timestamp_key(),
                None,
                None,
            )
            .unwrap()
        };
        JOB_RUNTIME
            .register_job(JobDefinition {
                name: "Expiring".into(),
                queue: "default".into(),
                options: HashMap::from([("unique".into(), JobOptionValue::Int(10))]),
                perform_params: vec![],
                perform_contract: None,
                perform_body: Block { statements: vec![] },
                on_failure: None,
            })
            .unwrap();
        kv::set_sqlite_test_time(handle, 100);
        let EnqueueResult::Created(old) = submit() else {
            panic!()
        };
        kv::set_sqlite_test_time(handle, 109);
        assert!(matches!(submit(),EnqueueResult::Deduplicated(id) if id==old));
        kv::set_sqlite_test_time(handle, 110);
        let EnqueueResult::Created(new) = submit() else {
            panic!("duplicate refreshed expiry")
        };
        assert_ne!(new, old);
        assert!(matches!(
            cancel_job_by_id(&old, false).unwrap(),
            CancelResult::Cancelled { was_active: false }
        ));
        assert!(matches!(submit(),EnqueueResult::Deduplicated(id) if id==new));
    });
}

#[test]
fn history_expiry_keeps_existing_dedup_and_callback_guards() {
    with_store("sqlite::memory:", |handle| {
        let def = JobDefinition {
            name: "HistoryTest".into(),
            queue: "default".into(),
            options: HashMap::from([("unique".into(), JobOptionValue::Int(3600))]),
            perform_params: vec![],
            perform_contract: None,
            perform_body: Block { statements: vec![] },
            on_failure: None,
        };
        JOB_RUNTIME.register_job(def).unwrap();
        let enqueue = || {
            enqueue_internal(
                "HistoryTest",
                Value::Map(HashMap::new()),
                &timestamp_key(),
                None,
                None,
            )
            .unwrap()
        };
        let first = match enqueue() {
            EnqueueResult::Created(id) => id,
            _ => panic!(),
        };
        history::save(
            handle,
            &format!("jobs:data:{first}"),
            data(&first, "completed"),
        )
        .unwrap();
        // Redis/SQLite TTL expiry removes only the history key, not its uniqueness key.
        kv::kv_expire(handle, &format!("jobs:data:{first}"), -1).unwrap();
        assert!(matches!(enqueue(), EnqueueResult::Deduplicated(id) if id == first));
        history::save(
            handle,
            &format!("jobs:data:{first}"),
            data(&first, "completed"),
        )
        .unwrap();
        assert_eq!(
            delete_jobs_filtered(DeleteJobsOpts {
                status: "completed".into(),
                older_than_secs: None
            })
            .unwrap(),
            1
        );
        assert!(
            matches!(enqueue(), EnqueueResult::Deduplicated(id) if id == first),
            "manual history deletion must preserve the uniqueness window too"
        );

        let batch = "ttl-batch";
        let snapshot = build_batch_meta(batch, "test", "0", "sealed", 1, 0);
        fire_batch_callback(batch, "on_complete", &snapshot).unwrap();
        let cb_key = format!("jobs:data:cb-{batch}-on_complete");
        let Value::Map(cb) = kv::kv_get(handle, &cb_key).unwrap() else {
            panic!()
        };
        let Some(Value::String(pending)) = cb.get("pending_key") else {
            panic!()
        };
        kv::kv_del(handle, pending).unwrap(); // callback has been claimed
        kv::kv_set(
            handle,
            &format!("jobs:batch:{batch}:fired:on_complete"),
            &Value::Bool(true),
            Some(3600),
        )
        .unwrap();
        kv::kv_expire(handle, &cb_key, -1).unwrap();
        fire_batch_callback(batch, "on_complete", &snapshot).unwrap();
        assert!(matches!(kv::kv_get(handle, &cb_key).unwrap(), Value::Unit));
        assert!(matches!(kv::kv_get(handle, pending).unwrap(), Value::Unit));
    });
}

#[test]
fn history_ttl_worker_terminal_paths() {
    with_store("sqlite::memory:", |handle| {
        let source = "job Good on default { perform() {} }\njob Bad on default (retry: 0) { perform() { 1 / 0 } }";
        let ast = crate::parser::Parser::new(crate::lexer::Lexer::new(source).collect())
            .parse()
            .unwrap();
        crate::interpreter::Interpreter::new().eval(&ast).unwrap();
        let mut expected = Vec::new();
        for (kind, state, days) in [("Good", "completed", 30), ("Bad", "dead", 90)] {
            let EnqueueResult::Created(id) = enqueue_internal(
                kind,
                Value::Map(HashMap::new()),
                &timestamp_key(),
                None,
                None,
            )
            .unwrap() else {
                panic!()
            };
            expected.push((id, state, days));
        }
        // An unregistered type takes the separate dead-state path.
        let EnqueueResult::Created(id) = enqueue_internal(
            "Good",
            Value::Map(HashMap::new()),
            &timestamp_key(),
            None,
            None,
        )
        .unwrap() else {
            panic!()
        };
        let key = format!("jobs:data:{id}");
        let Value::Map(mut record) = kv::kv_get(handle, &key).unwrap() else {
            panic!()
        };
        record.insert("type".into(), Value::String("Missing".into()));
        history::save(handle, &key, record).unwrap();
        expected.push((id, "dead", 90));
        let info = extract_kv_handle_info(handle).unwrap();
        let cancel = Arc::new(CancelToken::new());
        let stop = cancel.clone();
        let worker = std::thread::spawn(move || {
            CURRENT_CANCEL_TOKEN.with(|cell| *cell.borrow_mut() = Some(stop));
            worker_loop(
                info,
                BandConfig {
                    name: "ttl-test".into(),
                    min_priority: 0,
                    max_priority: 99,
                    concurrency: 1,
                    poll_interval_ms: 10,
                },
                None,
            );
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ready = expected.iter().all(|(id, state, _)| matches!(kv::kv_get(handle, &format!("jobs:data:{id}")), Ok(Value::Map(m)) if matches!(m.get("status"), Some(Value::String(s)) if s == state)));
            if ready || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        worker.join().unwrap();
        for (id, state, days) in expected {
            let key = format!("jobs:data:{id}");
            let Value::Map(record) = kv::kv_get(handle, &key).unwrap() else {
                panic!()
            };
            assert!(
                matches!(record.get("status"), Some(Value::String(s)) if s == state),
                "{record:?}"
            );
            assert_ttl(handle, &key, Some(days * 86400));
        }
    });
}
