use super::*;
use crate::interpreter::Interpreter;
use outcome::{handler, interrupted, perform, Issue};

fn with_job_socket(plan: crate::stdlib::redis_test_server::Plan, run: impl FnOnce()) {
    use crate::stdlib::redis_test_server as peer;
    let _lock = tests::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    JOB_RUNTIME.reset();
    let server = peer::start(vec![plan, peer::Plan::Serve], None);
    let owner = kv::open_job_reader(&format!("redis://127.0.0.1:{}/7", server.port)).unwrap();
    *JOB_RUNTIME.kv_handle_info.lock().unwrap() =
        Some(extract_kv_handle_info(owner.value()).unwrap());
    run();
    JOB_RUNTIME.reset();
}

#[test]
fn unusable_control_ack_is_not_success_or_a_definite_rejection() {
    use crate::stdlib::redis_test_server::Plan;
    for paused in [false, true] {
        with_job_socket(Plan::InvalidControlReply, || {
            let (result, decision) = perform(|| set_queue_paused("mail", paused));
            assert!(result.is_err());
            assert_eq!(decision.reason, Some("job_control_unconfirmed"));
        });
    }
}

#[test]
fn queue_control_loss_prevents_body_and_handler_replay() {
    use crate::stdlib::redis_test_server::Plan;
    with_job_socket(Plan::LoseDelReply, || {
        let (result, decision) = perform(|| resume_queue_impl("mail"));
        assert!(result.is_err());
        assert_eq!(decision.reason, Some("job_control_unconfirmed"));
    });
    with_job_socket(Plan::LoseSetReply, || {
        let decision = handler(|| {
            assert!(pause_queue_impl("mail").is_err());
            false
        });
        assert_eq!(decision.reason, Some("on_failure_job_control_unconfirmed"));
    });
}

#[test]
fn queue_control_rejection_and_confirmed_primary_are_not_uncertain() {
    use crate::stdlib::redis_test_server::Plan;
    with_job_socket(Plan::RejectSet, || {
        let (result, decision) = perform(|| pause_queue_impl("mail"));
        assert!(result.is_err());
        assert_eq!(decision.reason, None);
    });
    with_job_socket(Plan::LoseDelReply, || {
        let (_, decision) = perform(|| {
            // The SET succeeded. Only the legacy type cleanup lost its reply.
            pause_queue_impl("mail").unwrap();
            Err::<(), _>("unrelated")
        });
        assert_eq!(decision.reason, None);
    });
}

#[tokio::test(start_paused = true)]
async fn queue_timeout_blocks_body_and_handler_replay_but_not_a_handled_return() {
    use crate::stdlib::redis_setup::TEST_RUNTIME;
    use crate::stdlib::redis_test_server::{closed, commands, controlled};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::time::advance;

    controlled(async {
        for (case, expected) in [
            ("raise", Some("job_store_timeout")),
            ("catch", None),
            ("handler", Some("on_failure_job_store_timeout")),
            ("refusal", None),
            ("report", None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("redis://{}/0", listener.local_addr().unwrap());
            let client = tokio::task::spawn_blocking(move || {
                TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
                let store = kv::open_queue_reader(
                    &url,
                    kv::KvTimeouts {
                        connect: Some(crate::stdlib::redis_tls::CONNECT_TIMEOUT),
                        ..Default::default()
                    },
                )
                .unwrap();
                let sample = || {
                    if case == "report" {
                        let data = HashMap::from([("batch_id".into(), Value::String("b".into()))]);
                        batch::report_terminal(store.value(), &data, "cancelled");
                    } else {
                        assert!(kv::job_leases::status::store_now_ns(store.value()).is_err());
                    }
                };
                let decision = if matches!(case, "handler" | "report") {
                    handler(|| {
                        sample();
                        false
                    })
                } else {
                    perform(|| {
                        sample();
                        if case == "catch" {
                            Ok(())
                        } else {
                            Err("translated")
                        }
                    })
                    .1
                };
                TEST_RUNTIME.take();
                decision.reason
            });
            let (mut peer, _) = listener.accept().await.unwrap();
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
            let command = if case == "report" { "MGET" } else { "TIME" };
            commands(&mut peer, &[command]).await;
            if case == "refusal" {
                peer.write_all(b"-ERR timed out\r\n").await.unwrap();
            } else {
                advance(kv::conditional::job_socket_wait()).await;
            }
            closed(&mut peer).await;
            assert_eq!(client.await.unwrap(), expected, "{case}");
            assert_eq!(expected.and_then(outcome::known_reason), expected);
        }
    })
    .await;
}

#[test]
fn queue_timeout_in_defer_yields_to_specific_control_evidence() {
    let (_, decision) = perform(|| {
        outcome::job_store_timeout();
        outcome::defer_failed();
        outcome::control_unconfirmed();
        outcome::defer_failed();
        Ok::<(), ()>(())
    });
    assert_eq!(decision.reason, Some("job_control_unconfirmed"));
}

#[test]
fn listing_distinguishes_a_vanished_job_from_a_failed_read() {
    use crate::stdlib::redis_test_server::Plan;
    for lose in [false, true] {
        with_job_socket(Plan::ListKey { lose }, || {
            let jobs = list_jobs_filtered(ListJobsOpts {
                status: None,
                queue: None,
                limit: 10,
            });
            if lose {
                assert!(jobs.is_err());
            } else {
                assert!(jobs.unwrap().is_empty());
            }
        });
    }
}

#[test]
fn child_records_are_bounded_even_across_caught_failures() {
    let id = Uuid::new_v4().to_string();
    let n = outcome::MAX_BATCH_SIZE - 1;
    let (_, decision) = perform(|| {
        outcome::unconfirmed(&id);
        outcome::partial(n, vec![id.clone(); n]);
        outcome::seal_unconfirmed(&id);
        outcome::unconfirmed(&id);
        Err::<(), _>("translated error")
    });
    let mut data = HashMap::new();
    decision.attach(&mut data);
    let report =
        outcome::projection(&data["child_admissions"], "child_seal_unconfirmed", None).unwrap();
    assert_eq!(report.as_array().unwrap().len(), 3);
    assert_eq!(report[0]["candidate_id"], id);
    assert_eq!(report[1]["created_ids"].as_array().unwrap().len(), n);
    assert_eq!(report[2]["kind"], "truncated");
    let (_, next) = perform(|| Err::<(), _>("child_admission_unconfirmed"));
    assert_eq!(next.reason, None);
}

#[test]
fn contract_defer_and_unwind_do_not_erase_loss_or_taint_the_next_job() {
    let _lock = tests::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    JOB_RUNTIME.reset();
    let mut worker = Interpreter::new();
    worker.define_global("marker".into(), Value::Int(0));
    for (name, func) in [
        (
            "lost",
            (|_: &[Value]| {
                interrupted(Issue::ReplyLost);
                Err(IntentError::runtime_error("private detail"))
            }) as fn(&[Value]) -> Result<Value>,
        ),
        ("crash", |_| panic!("test panic")),
    ] {
        worker.define_global(
            name.into(),
            Value::NativeFunction {
                name: name.into(),
                arity: 0,
                max_arity: 0,
                func,
                requires: None,
            },
        );
    }
    for src in [
        "job ContractFault on q { perform() ensures result > 1 { let r = try { lost() }\n return 0 } }",
        "job DuringUnwind on q { perform() { defer lost()\n 1 / 0 } }",
        "job ThroughResult on q { perform() { let r = try { lost() }\n unwrap(r) } }",
        "job DuringPanic on q { perform() { defer crash()\n lost() } }",
    ] {
        let def = tests::parse_job_def(src);
        let (result, decision) = perform(|| execute_in_worker(&mut worker, &def, &HashMap::new()));
        assert!(result.is_err());
        assert_eq!(decision.reason, Some("kv_reply_lost"), "{src}");
    }
    let plain = tests::parse_job_def(
        r#"job Plain on q { perform() { unwrap(Err("kv_reply_lost")) } on_failure(error, attempt) { marker = marker + 1
 crash() } }"#,
    );
    let (result, decision) = perform(|| execute_in_worker(&mut worker, &plain, &HashMap::new()));
    assert!(result.is_err());
    assert_eq!(decision.reason, None);
    assert_eq!(
        handler(|| execute_on_failure_in_worker(&mut worker, &plain, "failure", 1)).reason,
        Some("on_failure_panic")
    );
    let caught = tests::parse_job_def("job Caught on q { perform() { 1 } on_failure(e, a) { let r = try { lost() }\n return r } }");
    assert_eq!(
        handler(|| execute_on_failure_in_worker(&mut worker, &caught, "failure", 1)).reason,
        Some("on_failure_kv_reply_lost")
    );
    let (retry, decision) = perform(|| execute_in_worker(&mut worker, &plain, &HashMap::new()));
    assert!(retry.is_err());
    assert_eq!(
        decision.reason, None,
        "handler evidence leaked into the next body"
    );
    let normal = tests::parse_job_def("job Next on q { perform() { 41 + marker } }");
    let (result, decision) = perform(|| execute_in_worker(&mut worker, &normal, &HashMap::new()));
    assert!(
        matches!(result, Ok(Value::Int(42))),
        "handler ran once and next invocation is clean: {result:?}"
    );
    assert_eq!(decision.reason, None);
    JOB_RUNTIME.reset();
}
