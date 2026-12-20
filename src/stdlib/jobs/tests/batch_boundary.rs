use super::*;

// The Redis lease fixture owns the restricted connection. Exercise the
// worker retry policy there, not just the single transaction below it.
pub(crate) fn retry_claim(h: &Value, c: &kv::job_leases::Claim, status: &str) -> Result<bool> {
    let mut data = c.data.clone();
    data.insert("status".into(), Value::String(status.into()));
    history::Prepared::new(
        h,
        &format!("jobs:data:{}", c.id),
        Some(c.snapshot.clone()),
        data,
    )?
    .retry(h)
}

thread_local! {
    pub(in crate::stdlib::jobs) static ROLLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn legacy_add(h: &Value, batch: &str) -> Result<String> {
    let _guard = TEST_LOCK.lock().unwrap();
    JOB_RUNTIME.reset();
    *JOB_RUNTIME.kv_handle_info.lock().unwrap() = Some(extract_kv_handle_info(h)?);
    JOB_RUNTIME.register_job(test_job_def("Member", "imports"))?;
    let before = ROLLBACKS.get();
    let result = enqueue_to_sealed_batch(batch, "Member", payload(1));
    // An attempted decrement could fail silently on a disconnected socket.
    assert_eq!(
        ROLLBACKS.get(),
        before,
        "attempted rollback after a lost commit reply"
    );
    JOB_RUNTIME.reset();
    result
}

fn payload(n: i64) -> Value {
    Value::Map(HashMap::from([("n".into(), Value::Int(n))]))
}

pub(super) fn buffered(values: &[i64]) -> Value {
    let module = init();
    JOB_RUNTIME
        .register_job(test_job_def_with_opts(
            "Member",
            "imports",
            HashMap::from([("unique".into(), JobOptionValue::Int(3600))]),
        ))
        .unwrap();
    let b = get_fn(&module, "batch")(&[Value::String("accept".into())]).unwrap();
    for &n in values {
        get_fn(&module, "enqueue")(&[b.clone(), Value::String("Member".into()), payload(n)])
            .unwrap();
    }
    b
}

pub(super) fn check_counts(id: &str, pending: i64, total: i64) {
    let detail = get_batch_detail(id).unwrap();
    assert!(
        matches!(detail.get("pending"),Some(Value::Int(n)) if *n==pending),
        "pending: {:?}",
        detail.get("pending")
    );
    assert!(matches!(detail.get("total"),Some(Value::Int(n)) if *n==total));
}

#[test]
fn an_invalid_legacy_total_cannot_authorize_success_or_consume_the_done_marker() {
    with_temp_kv("legacy_total", |h| {
        let id = "old";
        let meta = build_batch_meta(id, "legacy", "0", "sealed", 2, 1);
        kv::kv_set(h, "jobs:batch:old", &Value::Map(meta), None).unwrap();
        init_batch_counters(h, id, 1);
        kv::kv_set(h, "jobs:batch:old:counter:dead", &Value::Int(1), None).unwrap();
        let total = "jobs:batch:old:counter:total";
        kv::kv_set(h, total, &Value::String("1".into()), None).unwrap();
        let finish =
            || update_batch_on_terminal(h, &batch_job_data("last", id), "last", "succeeded");
        assert!(
            finish().is_err(),
            "an unreadable count fell back to stale metadata"
        );
        for key in ["done:last", "closed", "fired:on_success"] {
            assert!(matches!(
                kv::kv_get(h, &format!("jobs:batch:old:{key}")).unwrap(),
                Value::Unit
            ));
        }
        assert!(matches!(
            kv::kv_get(h, "jobs:batch:old:counter:pending").unwrap(),
            Value::Int(1)
        ));
        kv::kv_set(h, total, &Value::Int(2), None).unwrap();
        finish().unwrap();
        assert!(matches!(
            kv::kv_get(h, "jobs:batch:old:counter:pending").unwrap(),
            Value::Int(0)
        ));
        assert!(matches!(
            kv::kv_get(h, "jobs:batch:old:fired:on_success").unwrap(),
            Value::Unit
        ));
    });
}

#[test]
fn legacy_success_rechecks_total_after_the_last_decrement() {
    for succeeds in [false, true] {
        with_clean_runtime(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("close.db");
            *JOB_RUNTIME.kv_url.lock().unwrap() = path.to_str().unwrap().into();
            let h = runtime_kv();
            let meta = build_batch_meta("old", "old", "0", "sealed", 1, 1);
            kv::kv_set(&h, "jobs:batch:old", &Value::Map(meta), None).unwrap();
            init_batch_counters(&h, "old", 1);
            kv::kv_set(&h, "jobs:batch:old:counter:total", &Value::Int(1), None).unwrap();
            // A dynamic addition finishes after the first total read. In the
            // success case, even the first succeeded increment is already stale.
            let (when, field, count) = if succeeds {
                ("succeeded", "succeeded", 2)
            } else {
                ("pending", "dead", 1)
            };
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch(&format!("CREATE TRIGGER finish_other AFTER UPDATE ON _kv
            WHEN NEW.key='jobs:batch:old:counter:{when}' AND (SELECT value FROM _kv WHERE key='jobs:batch:old:counter:total')='1'
            BEGIN UPDATE _kv SET value='2' WHERE key='jobs:batch:old:counter:total';
            UPDATE _kv SET value='{count}' WHERE key='jobs:batch:old:counter:{field}'; END;")).unwrap();
            update_batch_on_terminal(&h, &batch_job_data("last", "old"), "last", "succeeded")
                .unwrap();
            assert!(matches!(
                kv::kv_get(&h, "jobs:batch:old:counter:total").unwrap(),
                Value::Int(2)
            ));
            assert!(matches!(
                kv::kv_get(&h, "jobs:batch:old:fired:on_complete").unwrap(),
                Value::Bool(true)
            ));
            assert_eq!(
                matches!(
                    kv::kv_get(&h, "jobs:batch:old:fired:on_success").unwrap(),
                    Value::Bool(true)
                ),
                succeeds,
                "compare both counters at closure"
            );
        });
    }
}

#[test]
fn only_a_force_cancelled_execution_blocks_legacy_owner_release() {
    with_temp_kv("legacy_release", |h| {
        let key = "jobs:unique:Member:proof";
        let mut data = batch_job_data("owner", "old");
        data.insert("dedup_key".into(), Value::String(key.into()));
        data.insert("execution_phase".into(), Value::String("executing".into()));
        kv::kv_set(h, key, &Value::String("owner".into()), None).unwrap();
        for status in ["cancelled", "dead"] {
            data.insert("status".into(), Value::String(status.into()));
            kv::kv_set(h, "jobs:data:owner", &Value::Map(data.clone()), None).unwrap();
            let owner = batch::legacy_owner(h, "old", key);
            if status == "cancelled" {
                assert!(owner.is_err());
                assert!(matches!(kv::kv_get(h,key).unwrap(),Value::String(s) if s=="owner"));
            } else {
                assert!(owner.unwrap().is_none());
                assert!(matches!(kv::kv_get(h, key).unwrap(), Value::Unit));
            }
        }
    });
}

#[test]
fn duplicates_are_one_member_from_seal_through_closure() {
    with_temp_kv("batch", |h| {
        let b = buffered(&[3, 3]);
        let id = batch_id_from_handle(&b);
        get_fn(&init(), "seal")(&[b]).unwrap();
        let ids = batch_job_ids(h, &id);
        assert_eq!(ids.len(), 1);
        check_counts(&id, 1, 1);
        assert_eq!(
            enqueue_to_sealed_batch(&id, "Member", payload(3)).unwrap(),
            ids[0]
        );
        check_counts(&id, 1, 1);
        cancel_job_by_id(&ids[0], false).unwrap();
        check_counts(&id, 0, 1);
        let detail = get_batch_detail(&id).unwrap();
        assert!(matches!(detail.get("closed"), Some(Value::Bool(true))));
        assert!(enqueue_to_sealed_batch(&id, "Member", payload(4)).is_err());
        let cb = job_record(&init(), &format!("cb-{id}-on_complete"));
        let Some(Value::Map(snapshot)) = cb.get("payload") else {
            panic!()
        };
        assert!(matches!(snapshot.get("cancelled"), Some(Value::Int(1))));
        assert!(matches!(snapshot.get("pending"), Some(Value::Int(0))));
    });
}

fn finishing(h: &Value, job: &HashMap<String, Value>, id: &str) -> history::Prepared {
    kv::set_sqlite_test_time(h, 100);
    let Some(Value::String(pending)) = job.get("pending_key") else {
        panic!()
    };
    let limit = std::time::Instant::now() + crate::system_fixture::HANG_GUARD;
    let claim = loop {
        match kv::job_leases::claim(h, pending, pending, "slot", 60_000) {
            Err(e) if kv::conditional::is_contention_error(&e) => {
                assert!(std::time::Instant::now() < limit);
                std::thread::yield_now();
            }
            other => break other.unwrap().unwrap(),
        }
    };
    assert_eq!(claim.id, id);
    let key = format!("jobs:data:{id}");
    let mut data = claim.data;
    data.insert("status".into(), Value::String("active".into()));
    let active = history::Prepared::new(h, &key, Some(claim.snapshot), data.clone()).unwrap();
    assert!(active.apply_owned(h).unwrap());
    data.insert("status".into(), Value::String("completed".into()));
    history::Prepared::new(h, &key, Some(active.next), data).unwrap()
}

pub(super) fn finish(h: &Value, job: &HashMap<String, Value>, id: &str) {
    assert!(finishing(h, job, id).apply_owned(h).unwrap());
}

#[test]
fn concurrent_finishers_cannot_lose_success_or_close_early() {
    with_temp_kv("batch", |h| {
        let b = buffered(&[1, 2]);
        let id = batch_id_from_handle(&b);
        get_fn(&init(), "seal")(&[b]).unwrap();
        let members = batch_job_ids(h, &id);
        assert_eq!(members.len(), 2);
        let prepare = |id: &str| finishing(h, &job_record(&init(), id), id);
        // Both members are active. Commit in reverse order and replay
        // the earlier receipt after the other worker closes the batch.
        let a = prepare(&members[0]);
        let b = prepare(&members[1]);
        assert!(b.apply_owned(h).unwrap());
        check_counts(&id, 1, 2);
        assert!(a.apply_owned(h).unwrap());
        assert!(b.apply_owned(h).unwrap());
        check_counts(&id, 0, 2);
        for event in ["on_complete", "on_success"] {
            let cb = job_record(&init(), &format!("cb-{id}-{event}"));
            let Some(Value::Map(payload)) = cb.get("payload") else {
                panic!()
            };
            assert!(matches!(payload.get("succeeded"), Some(Value::Int(2))));
        }
    });
}

#[test]
fn buffer_limits_and_payload_validation_precede_publication() {
    with_temp_kv("bounds", |h| {
        let b = buffered(&[]);
        let enqueue =
            |v| get_fn(&init(), "enqueue")(&[b.clone(), Value::String("Member".into()), v]);
        assert!(
            enqueue(Value::Map(HashMap::from([(
                "n".into(),
                Value::some(Value::Int(1))
            )])))
            .is_err(),
            "must not silently hash Some as null"
        );
        for n in 0..kv::job_leases::batch::MAX_MEMBERS {
            enqueue(payload(n as i64)).unwrap();
        }
        assert!(enqueue(payload(-1)).is_err());
        assert!(kv::kv_list(h, Some("jobs:")).unwrap().is_empty());
        let other = buffered(&[]);
        let large = Value::Map(HashMap::from([(
            "pad".into(),
            Value::String("x".repeat(kv::job_leases::batch::MAX_BYTES - 64)),
        )]));
        get_fn(&init(), "enqueue")(&[other.clone(), Value::String("Member".into()), large])
            .unwrap();
        assert!(get_fn(&init(), "seal")(&[other]).is_err());
        assert!(kv::kv_list(h, Some("jobs:")).unwrap().is_empty());
    });
}

#[test]
fn manual_retry_cannot_resettle_and_unknown_is_not_terminal() {
    with_temp_kv("retry", |h| {
        let b = buffered(&[1, 2]);
        let id = batch_id_from_handle(&b);
        get_fn(&init(), "seal")(&[b]).unwrap();
        let ids = batch_job_ids(h, &id);
        let prepare = |n: usize| finishing(h, &job_record(&init(), &ids[n]), &ids[n]);
        let stale = prepare(0);
        cancel_job_by_id(&ids[0], true).unwrap();
        assert!(!stale.apply_owned(h).unwrap());
        let _pending = prepare(1);
        let key = format!("jobs:data:{}", ids[1]);
        let old = kv::conditional::read(h, &key).unwrap().unwrap();
        let Value::Map(mut data) = old.value() else {
            panic!()
        };
        data.insert("status".into(), Value::String("dead".into()));
        let dead = history::Prepared::new(h, &key, Some(old), data).unwrap();
        assert!(dead.apply_owned(h).unwrap());
        assert!(matches!(
            retry_job_by_id(&ids[1]).unwrap(),
            RetryResult::Requeued(_)
        ));
        let retry = job_record(&init(), &ids[1]);
        assert!(!retry.contains_key("batch_id"));
        finish(h, &retry, &ids[1]);
        check_counts(&id, 1, 2);
        let detail = get_batch_detail(&id).unwrap();
        assert!(matches!(detail["dead"], Value::Int(1)));
        assert!(matches!(detail["succeeded"], Value::Int(0)));
        assert!(matches!(detail["closed"], Value::Bool(false)));
        assert!(matches!(
            kv::kv_get(h, &format!("jobs:data:cb-{id}-on_death")).unwrap(),
            Value::Map(_)
        ));
    });
}

#[test]
fn capture_reseals_without_publishing_or_duplicating_jobs() {
    with_temp_kv("capture", |h| {
        let m = init();
        activate_testing_mode(&m);
        let b = buffered(&[1, 1]);
        let nested = (0..126).fold(Value::Int(1), |n, _| Value::array(vec![n]));
        let map = Value::Map(HashMap::from([("deep".into(), nested)]));
        get_fn(&m, "enqueue")(&[b.clone(), Value::String("Member".into()), map]).unwrap();
        let seal = get_fn(&m, "seal");
        seal(std::slice::from_ref(&b)).unwrap();
        seal(std::slice::from_ref(&b)).unwrap();
        assert!(kv::kv_list(h, Some("jobs:")).unwrap().is_empty());
        {
            let queue = JOB_RUNTIME.test_queue.lock().unwrap();
            let jobs = &queue.as_ref().unwrap().jobs;
            assert_eq!(jobs.len(), 3);
            assert_eq!(jobs[0].payload_json, jobs[1].payload_json);
            assert_ne!(jobs[0].id, jobs[1].id);
            assert!(jobs[2].payload_json.contains("deep"));
        }
        get_fn(&m, "clear_jobs")(&[]).unwrap();
        seal(&[b]).unwrap();
        get_fn(&m, "assert_not_enqueued")(&[Value::String("Member".into())]).unwrap();
        let unknown = Value::Map(HashMap::from([(
            "_batch_id".into(),
            Value::String("unknown".into()),
        )]));
        assert!(seal(&[unknown]).is_err());

        // One level deeper exceeds the capture decoder itself. Don't let
        // drain_jobs turn this payload into an empty map, or capture a prefix.
        let invalid = buffered(&[0]);
        let too_deep = (0..127).fold(Value::Int(1), |n, _| Value::array(vec![n]));
        let map = Value::Map(HashMap::from([("deep".into(), too_deep)]));
        let result = get_fn(&m, "enqueue")(&[invalid.clone(), Value::String("Member".into()), map]);
        assert!(result.is_err() || seal(&[invalid]).is_err());
        get_fn(&m, "assert_not_enqueued")(&[Value::String("Member".into())]).unwrap();
    });
}

#[test]
fn capture_still_validates_priority_before_pushing_any_input() {
    with_clean_runtime(|| {
        let m = init();
        activate_testing_mode(&m);
        let b = buffered(&[1]);
        JOB_RUNTIME
            .register_job(test_job_def_with_opts(
                "Invalid",
                "imports",
                HashMap::from([("priority".into(), JobOptionValue::Int(100))]),
            ))
            .unwrap();
        get_fn(&m, "enqueue")(&[b.clone(), Value::String("Invalid".into()), payload(2)]).unwrap();
        assert!(get_fn(&m, "seal")(&[b])
            .unwrap_err()
            .to_string()
            .contains("0-99"));
        get_fn(&m, "assert_not_enqueued")(&[Value::String("Member".into())]).unwrap();
        assert!(JOB_RUNTIME.kv_handle_info.lock().unwrap().is_none());
    });
}

#[test]
fn capture_can_acknowledge_an_existing_durable_seal() {
    with_temp_kv("reseal", |h| {
        let m = init();
        let b = buffered(&[1]);
        let seal = get_fn(&m, "seal");
        seal(std::slice::from_ref(&b)).unwrap();
        let before = kv::kv_list(h, Some("jobs:")).unwrap();
        activate_testing_mode(&m);
        seal(&[b]).unwrap();
        get_fn(&m, "assert_not_enqueued")(&[Value::String("Member".into())]).unwrap();
        assert_eq!(before, kv::kv_list(h, Some("jobs:")).unwrap());
    });
}

#[test]
fn reject_payload_that_only_fits_before_the_job_wrapper() {
    with_temp_kv("nested", |h| {
        let b = buffered(&[0]);
        let nested = (0..126).fold(Value::Int(1), |n, _| Value::array(vec![n]));
        let map = Value::Map(HashMap::from([("deep".into(), nested)]));
        let m = init();
        let result = get_fn(&m, "enqueue")(&[b.clone(), Value::String("Member".into()), map]);
        assert!(result.is_err() || get_fn(&m, "seal")(&[b]).is_err());
        assert!(kv::kv_list(h, Some("jobs:")).unwrap().is_empty());
    });
}
