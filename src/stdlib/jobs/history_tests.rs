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

fn conditional_contract(handle: &Value) {
    use history::Prepared;
    use kv::conditional::{read, release};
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
    job.insert("status".into(), Value::String("active".into()));
    let active = Prepared::new(handle, key, before, job.clone()).unwrap();
    assert!(active.apply(handle).unwrap());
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
    assert!(!release(handle, unique, "conditional").unwrap());
    assert_ttl(handle, unique, Some(3600));
    kv::kv_expire(handle, key, 17).unwrap();
    assert!(cancel.apply(handle).unwrap());
    assert_ttl(handle, key, Some(17)); // ACK retry must not refresh history TTL.
    assert!(release(handle, unique, "new-owner").unwrap());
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

fn expiry_contract(handle: &Value, failed_ttl: i64, expire_history: impl FnOnce()) {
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
    cancel_job_by_id("active", true).unwrap();
    assert_ttl(handle, "jobs:data:active", Some(30 * 86400));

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
        kv::conditional::check_stalled_reconnect(handle);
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
        for (state, days) in [("completed", 7), ("dead", 14)] {
            history::save(handle, state, data(state, state)).unwrap();
            assert_ttl(handle, state, Some(days * 86400));
        }
        for invalid in [
            Value::Unit,
            Value::Map(HashMap::from([("max_records".into(), Value::Int(1))])),
            Value::Map(HashMap::from([("completed_days".into(), Value::Int(0))])),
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

/// A sealed one-member batch in a file store, so a second connection can
/// install faults. Returns the member's committed record.
fn one_member_batch(handle: &Value) -> kv::conditional::Snapshot {
    let meta = build_batch_meta("atomic", "test", "0", "sealed", 1, 1);
    kv::kv_set(handle, "jobs:batch:atomic", &Value::Map(meta), None).unwrap();
    kv::kv_set(
        handle,
        "jobs:batch:atomic:counter:pending",
        &Value::Int(1),
        None,
    )
    .unwrap();
    let mut job = data("last", "pending");
    job.insert("batch_id".into(), Value::String("atomic".into()));
    job.insert("pending_key".into(), Value::String(LAST_READY.into()));
    let create = history::Prepared::new(handle, "jobs:data:last", None, job).unwrap();
    assert!(create.apply(handle).unwrap());
    create.next
}

const LAST_READY: &str = "jobs:pending:50:00000000000000000000:last";
const OWED_COMPLETE: &str = "jobs:callback_owed:atomic:on_complete";
const CALLBACK: &str = "jobs:data:cb-atomic-on_complete";

fn status(handle: &Value, key: &str) -> Option<String> {
    match kv::kv_get(handle, key).unwrap() {
        Value::Map(m) => match m.get("status") {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        },
        _ => None,
    }
}

#[test]
fn rejected_callback_obligation_rolls_back_the_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("batch.db");
    with_store(file.to_str().unwrap(), |handle| {
        let created = one_member_batch(handle);
        let db = rusqlite::Connection::open(&file).unwrap();
        for action in ["ABORT,'reject the obligation'", "IGNORE"] {
            db.execute_batch(&format!(
                "CREATE TRIGGER reject_obligation BEFORE INSERT ON _kv
                WHEN NEW.key='{OWED_COMPLETE}' BEGIN SELECT RAISE({action}); END"
            ))
            .unwrap();
            assert!(cancel_job_by_id("last", false).is_err(), "{action}");
            // The terminal write and its batch accounting roll back together.
            assert_eq!(
                kv::conditional::read(handle, "jobs:data:last").unwrap(),
                Some(created.clone()),
                "{action}"
            );
            assert!(
                matches!(kv::kv_get(handle, LAST_READY).unwrap(), Value::String(id) if id == "last")
            );
            assert!(matches!(
                kv::kv_get(handle, "jobs:batch:atomic:counter:pending").unwrap(),
                Value::Int(1)
            ));
            for key in [
                "jobs:batch:atomic:done:last",
                "jobs:batch:atomic:closed",
                "jobs:batch:atomic:fired:on_complete",
                OWED_COMPLETE,
                CALLBACK,
            ] {
                assert!(
                    matches!(kv::kv_get(handle, key).unwrap(), Value::Unit),
                    "{key}"
                );
            }
            db.execute_batch("DROP TRIGGER reject_obligation").unwrap();
        }
        cancel_job_by_id("last", false).unwrap();
        assert_eq!(
            status(handle, "jobs:data:last").as_deref(),
            Some("cancelled")
        );
        assert_eq!(status(handle, CALLBACK).as_deref(), Some("pending"));
        assert!(matches!(
            kv::kv_get(handle, OWED_COMPLETE).unwrap(),
            Value::Unit
        ));
    });
}

#[test]
fn rejected_callback_publication_keeps_the_cancellation_and_owes_the_callback() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("batch.db");
    with_store(file.to_str().unwrap(), |handle| {
        one_member_batch(handle);
        let db = rusqlite::Connection::open(&file).unwrap();
        let reject = |action: &str| {
            db.execute_batch(&format!(
                "DROP TRIGGER IF EXISTS reject_callback;
                CREATE TRIGGER reject_callback BEFORE INSERT ON _kv
                WHEN NEW.key='{CALLBACK}' BEGIN SELECT RAISE({action}); END"
            ))
            .unwrap();
        };
        reject("ABORT,'callback unavailable'");
        assert!(matches!(
            cancel_job_by_id("last", false).unwrap(),
            CancelResult::Cancelled { .. }
        ));
        // The decision is durable: the member is cancelled and accounted for,
        // the batch closed, and on_complete owed but not fired.
        assert_eq!(
            status(handle, "jobs:data:last").as_deref(),
            Some("cancelled")
        );
        assert!(matches!(
            kv::kv_get(handle, LAST_READY).unwrap(),
            Value::Unit
        ));
        assert!(matches!(
            kv::kv_get(handle, "jobs:batch:atomic:counter:pending").unwrap(),
            Value::Int(0)
        ));
        assert!(matches!(
            kv::kv_get(handle, "jobs:batch:atomic:closed").unwrap(),
            Value::Bool(true)
        ));
        assert_eq!(status(handle, OWED_COMPLETE).as_deref(), Some("pending"));
        // `ntnt jobs batch` shows the difference between owed and fired.
        let detail = |kind: &str| get_batch_detail("atomic").unwrap().get(kind).cloned();
        assert!(matches!(detail("owed_complete"), Some(Value::Bool(true))));
        assert!(!matches!(detail("fired_complete"), Some(Value::Bool(true))));
        let unfired = |handle: &Value| {
            assert!(matches!(kv::kv_get(handle, CALLBACK).unwrap(), Value::Unit));
            assert!(matches!(
                kv::kv_get(handle, "jobs:batch:atomic:fired:on_complete").unwrap(),
                Value::Unit
            ));
            assert!(kv::kv_list(handle, Some("jobs:pending:"))
                .unwrap()
                .is_empty());
            let Value::Map(meta) = kv::kv_get(handle, "jobs:batch:atomic").unwrap() else {
                panic!()
            };
            assert!(matches!(
                meta.get("fired_complete"),
                Some(Value::Bool(false))
            ));
        };
        unfired(handle);
        let pass = |handle: &Value| kv::job_leases::batch::dispatch(handle, &mut None, 16).unwrap();
        // Neither a rejected nor a silently ignored callback write publishes it.
        for action in ["ABORT,'still unavailable'", "IGNORE"] {
            reject(action);
            let failed = pass(handle);
            assert_eq!((failed.published, failed.deferred), (0, 1), "{action}");
            assert_eq!(status(handle, OWED_COMPLETE).as_deref(), Some("pending"));
            unfired(handle);
        }
        // Publication retires the obligation in the same commit or not at all.
        db.execute_batch(&format!(
            "DROP TRIGGER reject_callback;
            CREATE TRIGGER keep_obligation BEFORE DELETE ON _kv
            WHEN OLD.key='{OWED_COMPLETE}' BEGIN SELECT RAISE(IGNORE); END"
        ))
        .unwrap();
        assert_eq!(pass(handle).deferred, 1);
        unfired(handle);
        db.execute_batch("DROP TRIGGER keep_obligation").unwrap();
        let recovered = pass(handle);
        assert_eq!((recovered.published, recovered.deferred), (1, 0));
        assert!(matches!(
            kv::kv_get(handle, OWED_COMPLETE).unwrap(),
            Value::Unit
        ));
        assert_eq!(status(handle, CALLBACK).as_deref(), Some("pending"));
        assert!(matches!(
            kv::kv_get(handle, "jobs:batch:atomic:fired:on_complete").unwrap(),
            Value::Bool(true)
        ));
        let Value::Map(meta) = kv::kv_get(handle, "jobs:batch:atomic").unwrap() else {
            panic!()
        };
        assert!(matches!(
            meta.get("fired_complete"),
            Some(Value::Bool(true))
        ));
        assert!(matches!(detail("fired_complete"), Some(Value::Bool(true))));
        assert!(!matches!(detail("owed_complete"), Some(Value::Bool(true))));
        let ready = kv::kv_list(handle, Some("jobs:pending:")).unwrap();
        assert_eq!(ready.len(), 1);
        // Once claimed, nothing republishes it: no obligation remains.
        kv::kv_del(handle, &ready[0]).unwrap();
        assert_eq!(pass(handle).published, 0);
        assert!(kv::kv_list(handle, Some("jobs:pending:"))
            .unwrap()
            .is_empty());
        assert!(matches!(
            cancel_job_by_id("last", false).unwrap(),
            CancelResult::NotCancellable(s) if s == "cancelled"
        ));
        assert_eq!(pass(handle).published, 0);
    });
}

#[test]
fn expired_batch_metadata_still_names_owed_callbacks() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("batch.db");
    with_store(file.to_str().unwrap(), |handle| {
        one_member_batch(handle);
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER reject_callback BEFORE INSERT ON _kv
            WHEN NEW.key='{CALLBACK}' BEGIN SELECT RAISE(ABORT,'unavailable'); END"
        ))
        .unwrap();
        cancel_job_by_id("last", false).unwrap();
        // Closed batch metadata expires after a day; the obligation does not.
        kv::kv_del(handle, "jobs:batch:atomic").unwrap();
        let error = get_batch_detail("atomic").unwrap_err().to_string();
        assert!(
            error.contains("not found") && error.contains("on_complete callback is still owed"),
            "{error}"
        );
        assert!(get_batch_detail("other")
            .unwrap_err()
            .to_string()
            .contains("not found"));
    });
}

#[test]
fn retried_dead_member_owes_on_death_once() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("batch.db");
    with_store(file.to_str().unwrap(), |handle| {
        let meta = build_batch_meta("retried", "test", "0", "sealed", 2, 2);
        kv::kv_set(handle, "jobs:batch:retried", &Value::Map(meta), None).unwrap();
        let counter =
            |name: &str| kv::kv_get(handle, &format!("jobs:batch:retried:counter:{name}")).unwrap();
        kv::kv_set(
            handle,
            "jobs:batch:retried:counter:pending",
            &Value::Int(2),
            None,
        )
        .unwrap();
        let member = |id: &str| {
            let mut job = data(id, "active");
            job.insert("batch_id".into(), Value::String("retried".into()));
            job
        };
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_death BEFORE INSERT ON _kv
            WHEN NEW.key='jobs:data:cb-retried-on_death'
            BEGIN SELECT RAISE(ABORT,'callback unavailable'); END",
        )
        .unwrap();
        update_batch_on_terminal(handle, &member("a"), "a", "dead").unwrap();
        let owed = "jobs:callback_owed:retried:on_death";
        assert_eq!(status(handle, owed).as_deref(), Some("pending"));
        assert!(matches!(counter("dead"), Value::Int(1)));
        // A manual retry that dies again is not counted or owed a second time.
        assert!(matches!(
            retry_job_by_id("a").unwrap(),
            RetryResult::Requeued(_)
        ));
        let Value::Map(retried) = kv::kv_get(handle, "jobs:data:a").unwrap() else {
            panic!()
        };
        update_batch_on_terminal(handle, &retried, "a", "dead").unwrap();
        assert!(matches!(counter("dead"), Value::Int(1)));
        assert!(matches!(counter("pending"), Value::Int(1)));
        db.execute_batch("DROP TRIGGER reject_death").unwrap();
        let pass = || kv::job_leases::batch::dispatch(handle, &mut None, 16).unwrap();
        assert_eq!(pass().published, 1);
        // Claim the published callback; nothing restores it.
        let ready = kv::kv_list(handle, Some("jobs:pending:")).unwrap();
        assert_eq!(ready.len(), 1);
        kv::kv_del(handle, &ready[0]).unwrap();
        assert_eq!(pass().published, 0);
        update_batch_on_terminal(handle, &member("b"), "b", "succeeded").unwrap();
        assert!(matches!(counter("pending"), Value::Int(0)));
        let mut callbacks = kv::kv_list(handle, Some("jobs:data:cb-retried-")).unwrap();
        callbacks.sort();
        assert_eq!(
            callbacks,
            [
                "jobs:data:cb-retried-on_complete",
                "jobs:data:cb-retried-on_death"
            ]
        );
        assert!(kv::kv_list(handle, Some("jobs:callback_owed:"))
            .unwrap()
            .is_empty());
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
        let seed = |id: &str| {
            let snapshot = build_batch_meta(batch, "test", "0", "sealed", 1, 1);
            kv::kv_set(handle, "jobs:batch:ttl-batch", &Value::Map(snapshot), None).unwrap();
            kv::kv_set(
                handle,
                "jobs:batch:ttl-batch:counter:pending",
                &Value::Int(1),
                None,
            )
            .unwrap();
            let mut job = data(id, "pending");
            job.insert("batch_id".into(), Value::String(batch.into()));
            update_batch_on_terminal(handle, &job, id, "cancelled").unwrap();
        };
        seed("initial");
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
        // Even without a closed marker or callback history, the fired flag fences dispatch.
        kv::kv_del(handle, "jobs:batch:ttl-batch:closed").unwrap();
        seed("later");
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
