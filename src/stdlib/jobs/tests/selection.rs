use super::*;

#[test]
fn repeated_queue_names_do_not_weight_contention() {
    let opts = Value::Map(HashMap::from([(
        "queues".into(),
        Value::array(vec![Value::String("mail".into()); 32]),
    )]));
    let (_, _, queues) = parse_work_opts(&[opts]).unwrap();
    assert_eq!(queues.unwrap(), vec!["mail".to_string()]);
}

#[test]
fn paused_expiry_reports_batch_outcome_behind_a_live_head() {
    with_clean_runtime(|| {
        let module = init();
        configure_in_memory(&module);
        let h = runtime_kv();
        JOB_RUNTIME
            .register_job(test_job_def("Keep", "mail"))
            .unwrap();
        JOB_RUNTIME
            .register_job(test_job_def_with_opts(
                "Aged",
                "mail",
                HashMap::from([("expires".into(), JobOptionValue::Int(1))]),
            ))
            .unwrap();
        let head = enqueue_job(&module, "Keep", HashMap::new());
        let batch = get_fn(&module, "batch")(&[Value::String("aging".into())]).unwrap();
        get_fn(&module, "enqueue")(&[
            batch.clone(),
            Value::String("Aged".into()),
            Value::Map(HashMap::new()),
        ])
        .unwrap();
        get_fn(&module, "seal")(&[batch]).unwrap();
        let id = kv::kv_list(&h, Some("jobs:data:"))
            .unwrap()
            .into_iter()
            .find_map(|s| {
                s.strip_prefix("jobs:data:")
                    .filter(|v| *v != head)
                    .map(str::to_owned)
            })
            .unwrap();
        let key = format!("jobs:data:{id}");
        let original = kv::conditional::read(&h, &key).unwrap();
        let mut data = job_record(&module, &id);
        let Some(Value::String(bid)) = data.get("batch_id").cloned() else {
            panic!()
        };
        data.insert(
            "created_at".into(),
            Value::String("00000000000000000000".into()),
        );
        assert!(history::Prepared::new(&h, &key, original, data)
            .unwrap()
            .apply(&h)
            .unwrap());
        pause_queue_impl("mail").unwrap();
        let worker = IdleWorker::start_with_queues(
            BandConfig {
                name: "test".into(),
                min_priority: 0,
                max_priority: 99,
                concurrency: 1,
                poll_interval_ms: 1,
            },
            Some(vec!["mail".into()]),
        );
        worker.wait_idle_after(&module, &id);
        worker.stop();
        assert_status(&job_record(&module, &id), "expired");
        assert_still_queued(&module, &head, "pending");
        let detail = get_batch_detail(&bid).unwrap();
        assert!(matches!(detail.get("pending"), Some(Value::Int(0))));
        assert!(matches!(detail.get("expired"), Some(Value::Int(1))));
        let callback = job_record(&module, &format!("cb-{bid}-on_complete"));
        let Some(Value::Map(payload)) = callback.get("payload") else {
            panic!()
        };
        assert!(
            matches!(payload.get("expired"), Some(Value::Int(1))),
            "stale expiry count"
        );
        assert!(matches!(payload.get("pending"), Some(Value::Int(0))));
        assert!(matches!(payload.get("status"), Some(Value::String(s)) if s == "complete"));
        assert!(matches!(detail.get("closed"), Some(Value::Bool(true))));
        assert!(matches!(
            detail.get("fired_success"),
            Some(Value::Bool(false))
        ));
    });
}

#[test]
fn pause_after_claim_returns_the_same_ready_entry_until_resume() {
    with_clean_runtime(|| {
        let module = init();
        configure_in_memory(&module);
        let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
        kv::set_sqlite_test_time(&handle, 100);
        JOB_RUNTIME
            .register_job(test_job_def("Mail", "mail"))
            .unwrap();
        let id = enqueue_job(&module, "Mail", HashMap::new());
        let pending = |m: HashMap<String, Value>| match m.get("pending_key") {
            Some(Value::String(s)) => s.clone(),
            _ => panic!(),
        };
        let original = pending(job_record(&module, &id));
        for expected in [false, true] {
            if !expected {
                claim_tests::AFTER_CLAIM.set(Some(|| {
                    pause_queue_impl("mail").unwrap();
                }));
            } else {
                // Simulate a different process resuming the queue. The local
                // cache still says paused and may not veto the claim.
                kv::kv_del(&handle, "jobs:paused:mail").unwrap();
                claim_tests::AFTER_CLAIM.set(Some(|| {}));
            }
            let deadline = std::time::Instant::now() + crate::system_fixture::HANG_GUARD;
            let previous = CURRENT_CANCEL_TOKEN.with(|c| {
                c.replace(Some(Arc::new(CancelToken::with_parent_deadline(
                    None, deadline,
                ))))
            });
            worker_loop(
                extract_kv_handle_info(&handle).unwrap(),
                BandConfig {
                    name: "pause".into(),
                    min_priority: 0,
                    max_priority: 99,
                    concurrency: 1,
                    poll_interval_ms: 1,
                },
                Some(vec!["mail".into()]),
            );
            CURRENT_CANCEL_TOKEN.with(|c| c.replace(previous));
            assert_eq!(claim_tests::ACTIVATION.take(), Some(expected));
            if !expected {
                assert_still_queued(&module, &id, "pending");
                assert_eq!(pending(job_record(&module, &id)), original);
            }
        }
        assert_status(&job_record(&module, &id), "completed");
    });
}

#[test]
fn filtered_worker_passes_excluded_callbacks_without_rewriting_them() {
    with_clean_runtime(|| {
        let module = init();
        configure_in_memory(&module);
        let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
        JOB_RUNTIME
            .register_job(test_job_def("Eligible", "mail"))
            .unwrap();

        let batch = batch_boundary::buffered(&[1]);
        let bid = batch_id_from_handle(&batch);
        get_fn(&module, "seal")(&[batch]).unwrap();
        let id = batch_job_ids(&handle, &bid).pop().unwrap();
        cancel_job_by_id(&id, false).unwrap();
        let callback = format!("cb-{bid}-on_complete");
        let snapshot = kv::conditional::read(&handle, &format!("jobs:data:{callback}")).unwrap();
        assert!(snapshot.is_some());

        let control = enqueue_job(&module, "Eligible", HashMap::new());
        let worker = IdleWorker::start_with_queues(
            BandConfig {
                name: "filtered".into(),
                min_priority: 0,
                max_priority: 99,
                concurrency: 1,
                poll_interval_ms: 1,
            },
            Some(vec!["mail".into()]),
        );
        // A busy store can cause an idle pass. Stop at a committed
        // transition, whether it was useful work or an excluded requeue.
        let (first, original) = (&callback, &snapshot);
        worker.drive_until("worker selected a job", || {
            kv::conditional::read(&handle, &format!("jobs:data:{first}")).unwrap() != *original
                || matches!(kv::kv_get(&handle, &format!("jobs:data:{control}")).unwrap(), Value::Map(m) if matches!(m.get("status"),Some(Value::String(s)) if s=="completed"))
        });
        worker.stop();
        assert_status(&job_record(&module, &control), "completed");
        assert_eq!(
            kv::conditional::read(&handle, &format!("jobs:data:{callback}")).unwrap(),
            snapshot
        );
        assert_still_queued(&module, &callback, "pending");
    });
}
