use super::*;
use batch::Member;

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_legacy_reservation_race_cannot_overwrite_the_winner() {
    let (url, h) = redis_fixture();
    let key = "jobs:unique:legacy-race";
    let meta = Value::Map(HashMap::from([
        ("id".into(), Value::String("old".into())),
        ("status".into(), Value::String("sealed".into())),
        ("total".into(), Value::Int(1)),
    ]));
    kv_set(&h, "jobs:batch:old", &meta, None).unwrap();
    kv_set(&h, "jobs:batch:old:counter:pending", &Value::Int(1), None).unwrap();
    fn submit(h: &Value, id: &str, key: &str) -> bool {
        let pending = format!("jobs:pending:05:00000000000000000000:{id}");
        let primary = Snapshot::prepare(
            h,
            &Value::Map(HashMap::from([
                ("id".into(), Value::String(id.into())),
                ("status".into(), Value::String("pending".into())),
                ("batch_id".into(), Value::String("old".into())),
                ("dedup_key".into(), Value::String(key.into())),
                ("pending_key".into(), Value::String(pending.clone())),
            ])),
        )
        .unwrap();
        let prior = gated_io(|| {
            admit_legacy(h, "old", id, Some((key, 315360000)), || {
                Ok((pending.clone(), primary.clone()))
            })
        })
        .unwrap();
        if let Some(owner) = &prior {
            assert_eq!(owner, "winner");
        }
        prior.is_none()
    }
    let other = url.clone();
    // Commit the peer after the original producer's prefetch. Its bare key
    // must be absent until the member is published, then fence the loser.
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::AtQueueRead(
            COMMIT.get_hash().as_bytes().to_vec(),
            Box::new(move || {
                let direct = open_kv(&other).unwrap();
                assert!(matches!(kv_get(&direct, key).unwrap(), Value::Unit));
                assert!(submit(&direct, "winner", key));
            }),
        ),
    );
    let created = submit(&proxy, "loser", key);
    conditional::redis_call(&proxy, |conn| redis::cmd("PING").query::<String>(conn)).unwrap();
    assert_eq!(thread.join().unwrap(), b"+PONG\r\n");
    assert!(!created);
    for suffix in ["pending", "total"] {
        let k = format!("jobs:batch:old:counter:{suffix}");
        assert!(matches!(kv_get(&h, &k).unwrap(), Value::Int(2)));
    }
    assert!(matches!(kv_get(&h,key).unwrap(),Value::String(id) if id=="winner"));
    assert!(matches!(
        kv_get(&h, &data_key("loser")).unwrap(),
        Value::Unit
    ));
    assert_eq!(kv_list(&h, Some("jobs:pending:")).unwrap().len(), 1);
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_legacy_duplicate_rechecks_closure_in_the_commit() {
    let (url, h) = redis_fixture();
    let meta = Value::Map(HashMap::from([
        ("id".into(), Value::String("old".into())),
        ("status".into(), Value::String("sealed".into())),
        ("total".into(), Value::Int(1)),
    ]));
    kv_set(&h, "jobs:batch:old", &meta, None).unwrap();
    let pending = "jobs:batch:old:counter:pending";
    kv_set(&h, pending, &Value::Int(1), None).unwrap();
    let add = crate::stdlib::jobs::tests::batch_boundary::legacy_add;
    gated_io(|| add(&h, "old")).unwrap();
    let other = url.clone();
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::AtQueueRead(
            COMMIT.get_hash().as_bytes().to_vec(),
            Box::new(move || {
                let direct = open_kv(&other).unwrap();
                kv_set(&direct, pending, &Value::Int(0), None).unwrap();
            }),
        ),
    );
    let result = gated_io(|| add(&proxy, "old"));
    conditional::redis_call(&proxy, |conn| redis::cmd("PING").query::<String>(conn)).unwrap();
    assert_eq!(thread.join().unwrap(), b"+PONG\r\n");
    assert!(result.unwrap_err().to_string().contains("closing"));
    assert!(matches!(kv_get(&h, pending).unwrap(), Value::Int(0)));
    assert!(matches!(
        kv_get(&h, "jobs:batch:old:counter:total").unwrap(),
        Value::Int(2)
    ));
    assert_eq!(kv_list(&h, Some("jobs:data:")).unwrap().len(), 1);
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_legacy_member_lost_reply_keeps_its_counts_and_candidate() {
    let (url, h) = redis_fixture();
    let id = uuid::Uuid::new_v4().to_string();
    let meta = Value::Map(HashMap::from([
        ("id".into(), Value::String(id.clone())),
        ("status".into(), Value::String("sealed".into())),
        ("total".into(), Value::Int(1)),
    ]));
    kv_set(&h, &format!("jobs:batch:{id}"), &meta, None).unwrap();
    let cp = format!("jobs:batch:{id}:counter");
    kv_set(&h, &format!("{cp}:pending"), &Value::Int(1), None).unwrap();
    let other = url.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::LoseAckAfter(Box::new(move || {
            let direct = open_kv(&other).unwrap();
            let keys = kv_list(&direct, Some("jobs:data:")).unwrap();
            assert_eq!(keys.len(), 1);
            let candidate = keys[0].strip_prefix("jobs:data:").unwrap().to_string();
            // Model history disappearing before the read-only confirmation. Even
            // an immediate reconnect must not turn absence into a rejected write.
            assert!(kv_del(&direct, &keys[0]).unwrap());
            send.send(candidate).unwrap();
        })),
    );
    let (result, decision) = crate::stdlib::jobs::outcome::perform(|| {
        gated_io(|| crate::stdlib::jobs::tests::batch_boundary::legacy_add(&proxy, &id))
    });
    assert_eq!(thread.join().unwrap(), COMMITTED);
    let candidate = receive.try_recv().unwrap();
    assert_eq!(decision.reason, Some("child_admission_unconfirmed"));
    assert!(result.unwrap_err().to_string().contains(&candidate));
    let owners = kv_list(&h, Some("jobs:unique:")).unwrap();
    assert_eq!(owners.len(), 1);
    assert!(matches!(kv_get(&h,&owners[0]).unwrap(),Value::String(s) if s == candidate));
    for name in ["pending", "total"] {
        assert!(matches!(
            kv_get(&h, &format!("{cp}:{name}")).unwrap(),
            Value::Int(2)
        ));
    }
    assert_eq!(kv_list(&h, Some("jobs:pending:")).unwrap().len(), 1);
}

pub(super) fn member(h: &Value, bid: &str) -> Member {
    let id = uuid::Uuid::new_v4().to_string();
    let pending = format!("jobs:pending:05:00000000000000000000:{id}");
    let mut job = HashMap::new();
    for (name, value) in [
        ("id", id.as_str()),
        ("batch_id", bid),
        ("queue", "members"),
        ("status", "pending"),
        ("pending_key", pending.as_str()),
    ] {
        set_text(&mut job, name, value);
    }
    job.insert(batch::VERSION.into(), Value::Bool(true));
    Member {
        primary: Snapshot::prepare(h, &Value::Map(job)).unwrap(),
        id,
        pending,
        unique: None,
    }
}
pub(super) fn summary(h: &Value, id: &str, n: i64) -> Snapshot {
    let mut meta = HashMap::new();
    set_text(&mut meta, "id", id);
    set_text(&mut meta, "status", "sealed");
    meta.insert(batch::VERSION.into(), Value::Bool(true));
    for key in [
        "total",
        "pending",
        "succeeded",
        "dead",
        "cancelled",
        "expired",
    ] {
        meta.insert(
            key.into(),
            Value::Int(if matches!(key, "total" | "pending") {
                n
            } else {
                0
            }),
        );
    }
    Snapshot::prepare(h, &Value::Map(meta)).unwrap()
}
fn seal(h: &Value, n: i64) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let jobs: Vec<_> = (0..n).map(|_| member(h, &id)).collect();
    batch::seal(h, &id, &summary(h, &id, n), &jobs, &mut false).unwrap();
    id
}
pub(super) fn check(h: &Value, id: &str, pending: i64, succeeded: i64) {
    let Value::Map(m) = kv_get(h, &format!("jobs:batch:{id}")).unwrap() else {
        panic!()
    };
    assert!(matches!(m["pending"],Value::Int(v) if v==pending));
    assert!(matches!(m["succeeded"],Value::Int(v) if v==succeeded));
    assert_eq!(
        text(&m, "status"),
        Some(if pending == 0 { "complete" } else { "sealed" })
    );
    for kind in ["on_complete", "on_success"] {
        let record = kv_get(h, &data_key(&format!("cb-{id}-{kind}"))).unwrap();
        if pending != 0 {
            assert!(matches!(record, Value::Unit));
            continue;
        }
        let Value::Map(ref data) = record else {
            panic!("missing {kind}")
        };
        let Value::Map(ref payload) = data["payload"] else {
            panic!()
        };
        assert!(matches!(payload["succeeded"],Value::Int(v) if v==succeeded));
        assert!(matches!(payload["pending"], Value::Int(0)));
    }
}
pub(super) fn active(h: &Value) -> Claim {
    let mut c = retry_test_contention(HANG_GUARD, || {
        claim(
            h,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "worker",
            600_000,
        )
    })
    .unwrap()
    .unwrap();
    let begin = next(h, &c, "active");
    assert!(write(h, &c, &begin, true));
    c.snapshot = begin;
    c
}
fn finish(h: &Value, c: &Claim) {
    assert!(write(h, c, &next(h, c, "completed"), true));
}
fn warm_selection(h: &Value) {
    let pick = |queue: &str| {
        retry_test_contention(HANG_GUARD, || {
            claim_for_queues(
                h,
                "jobs:pending:00:",
                "jobs:pending:99:~",
                "slot",
                600_000,
                Some(&[queue.to_owned()]),
            )
        })
        .unwrap()
    };
    // Initialize before publishing anything: cold backfill would mask a
    // missing writer for a seal, dynamic add or internal notification.
    assert!(pick("members").is_none());
    let id = seal(h, 1);
    let first = pick("members").unwrap();
    let added = member(h, &id);
    assert!(batch::add(h, &id, &added).unwrap().is_none());
    let last = pick("members").unwrap();
    assert_eq!(last.id, added.id);
    for mut claim in [first, last] {
        let start = next(h, &claim, "active");
        assert!(write(h, &claim, &start, true));
        claim.snapshot = start;
        finish(h, &claim);
    }
    check(h, &id, 0, 2);
    assert!(pick("members").is_none());
    let mut callbacks = [
        pick("_batch_callbacks").unwrap().id,
        pick("_batch_callbacks").unwrap().id,
    ];
    callbacks.sort();
    assert_eq!(
        callbacks,
        [
            format!("cb-{id}-on_complete"),
            format!("cb-{id}-on_success")
        ]
    );
    assert!(pick("_batch_callbacks").is_none());
    check(h, &id, 0, 2);
}

#[test]
fn sqlite_warm_tracked_selection() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    warm_selection(&h);
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_warm_tracked_selection() {
    let (_, h) = redis_fixture();
    let now = transaction(&h, |store| store.now()).unwrap();
    REDIS_MS.sync_scope(now, || warm_selection(&h));
}

fn orders(h: &Value) {
    for reverse in [false, true] {
        let id = seal(h, 2);
        let a = active(h);
        let b = active(h);
        let (first, last) = if reverse { (&b, &a) } else { (&a, &b) };
        finish(h, first);
        check(h, &id, 1, 1);
        finish(h, last);
        finish(h, first);
        check(h, &id, 0, 2);
        let late = member(h, &id);
        assert!(batch::add(h, &id, &late).is_err());
        assert!(matches!(
            kv_get(h, &data_key(&late.id)).unwrap(),
            Value::Unit
        ));
    }
    let id = seal(h, 1);
    let last = active(h);
    batch::add(h, &id, &member(h, &id)).unwrap();
    finish(h, &last);
    check(h, &id, 1, 1);
    finish(h, &active(h));
    check(h, &id, 0, 2);
}
#[test]
fn sqlite_finish_and_add_orders() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    orders(&h);
}
#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_finish_and_add_orders() {
    let (_, h) = redis_fixture();
    let now = transaction(&h, |store| store.now()).unwrap();
    REDIS_MS.sync_scope(now, || orders(&h));
}
#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_competing_summary_write_replans_without_reexecuting() {
    for add in [true, false] {
        let (url, h) = redis_fixture();
        let id = seal(&h, if add { 1 } else { 2 });
        let first = active(&h);
        let second = (!add).then(|| active(&h).id);
        let batch = id.clone();
        let other = url.clone();
        let (proxy, thread) = exec_proxy(
            &url,
            ExecFault::Compete(Box::new(move || {
                let h = open_kv(&other).unwrap();
                if let Some(id) = second {
                    let mut m = state(&h, &id);
                    let old = Snapshot::prepare(&h, &Value::Map(m.clone())).unwrap();
                    set_text(&mut m, "status", "completed");
                    let next = Snapshot::prepare(&h, &Value::Map(m)).unwrap();
                    assert!(conditional::write(
                        &h,
                        &data_key(&id),
                        Some(&old),
                        &next,
                        None,
                        &id,
                        &[],
                        None,
                        true
                    )
                    .unwrap());
                } else {
                    batch::add(&h, &batch, &member(&h, &batch)).unwrap();
                }
            })),
        );
        gated_io(|| finish(&proxy, &first));
        assert_eq!(thread.join().unwrap(), COMMITTED);
        if add {
            check(&h, &id, 1, 1);
            finish(&h, &active(&h));
        }
        check(&h, &id, 0, 2);
    }
}
#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_lost_seal_reply_never_republishes_consumed_readiness() {
    let (url, h) = redis_fixture();
    let id = uuid::Uuid::new_v4().to_string();
    let job = member(&h, &id);
    let other = url.clone();
    let copy = id.clone();
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::LoseAckAfter(Box::new(move || {
            let h = open_kv(&other).unwrap();
            finish(&h, &active(&h));
            check(&h, &copy, 0, 1);
        })),
    );
    let mut uncertain = false;
    let (result, decision) = crate::stdlib::jobs::outcome::perform(|| {
        gated_io(|| {
            batch::seal(
                &proxy,
                &id,
                &summary(&h, &id, 1),
                std::slice::from_ref(&job),
                &mut uncertain,
            )
        })
    });
    assert_eq!(
        decision.reason,
        result.is_err().then_some("child_seal_unconfirmed")
    );
    assert_eq!(thread.join().unwrap(), COMMITTED);
    assert!(uncertain);
    if let Err(e) = result {
        assert!(e.to_string().contains("unconfirmed"));
    }
    assert!(matches!(kv_get(&h, &job.pending).unwrap(), Value::Unit));
    check(&h, &id, 0, 1);
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_unconfirmed_child_seal_retains_original_batch_id() {
    let (url, h) = redis_fixture();
    let id = uuid::Uuid::new_v4().to_string();
    let key = format!("jobs:batch:{id}");
    let other = url.clone();
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::LoseAckAfter(Box::new(move || {
            // Simulate cleanup of an empty seal before the original read-only check.
            let direct = open_kv(&other).unwrap();
            assert!(kv_del(&direct, &key).unwrap());
        })),
    );
    let mut uncertain = false;
    let (result, decision) = crate::stdlib::jobs::outcome::perform(|| {
        gated_io(|| batch::seal(&proxy, &id, &summary(&h, &id, 0), &[], &mut uncertain))
    });
    assert_eq!(thread.join().unwrap(), COMMITTED);
    assert!(uncertain && result.is_err());
    assert_eq!(decision.reason, Some("child_seal_unconfirmed"));
    let mut record = HashMap::new();
    decision.attach(&mut record);
    assert_eq!(
        value_to_json(&record["child_admissions"]),
        serde_json::json!([{"kind":"seal_unconfirmed", "batch_id": id}])
    );
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_duplicate_fence_failure_does_not_report_a_phantom_candidate() {
    let (url, h) = redis_fixture();
    let id = seal(&h, 1);
    let candidate = || {
        let mut m = member(&h, &id);
        m.unique = Some(("jobs:unique:contract".into(), 3600));
        m
    };
    let won = candidate();
    batch::add(&h, &id, &won).unwrap();
    let lost = candidate();
    let (proxy, thread) = exec_proxy(&url, ExecFault::LoseAck);
    let (result, decision) =
        crate::stdlib::jobs::outcome::perform(|| gated_io(|| batch::add(&proxy, &id, &lost)));
    assert_eq!(decision.reason, None);
    let error = result.unwrap_err().to_string();
    assert_eq!(thread.join().unwrap(), COMMITTED);
    assert!(!error.contains(&lost.id), "{error}");
    assert_eq!(batch::add(&h, &id, &lost).unwrap(), Some(won.id));
    check(&h, &id, 2, 0);
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_closure_beats_a_prepared_add_and_survives_lost_finish_reply() {
    let (url, h) = redis_fixture();
    let id = seal(&h, 1);
    let last = active(&h);
    let job = last.id.clone();
    let other = url.clone();
    let add = member(&h, &id);
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::Compete(Box::new(move || {
            let direct = open_kv(&other).unwrap();
            let old = conditional::read(&direct, &data_key(&job))
                .unwrap()
                .unwrap();
            let mut m = state(&direct, &job);
            set_text(&mut m, "status", "completed");
            let next = Snapshot::prepare(&direct, &Value::Map(m)).unwrap();
            let (lost, reply) = exec_proxy(&other, ExecFault::LoseAck);
            assert!(gated_io(|| conditional::write(
                &lost,
                &data_key(&job),
                Some(&old),
                &next,
                None,
                &job,
                &[],
                None,
                true
            ))
            .is_err());
            assert_eq!(reply.join().unwrap(), COMMITTED);
        })),
    );
    let rejected = gated_io(|| batch::add(&proxy, &id, &add)).unwrap_err();
    assert!(rejected.to_string().contains("complete"), "{rejected}");
    // The negative decision needs no writes. Finish the proxy exchange
    // with a separate read fence, after checking the original rejection.
    gated_io(|| {
        transaction(&proxy, |store| {
            store.fence = true;
            store.read(&format!("jobs:batch:{id}"))
        })
    })
    .unwrap();
    assert_eq!(thread.join().unwrap(), COMMITTED);
    check(&h, &id, 0, 1);
    assert!(matches!(
        kv_get(&h, &data_key(&add.id)).unwrap(),
        Value::Unit
    ));
    assert!(matches!(kv_get(&h, &add.pending).unwrap(), Value::Unit));
    let ready = kv_list(&h, Some("jobs:pending:")).unwrap();
    assert_eq!(ready.len(), 2);
    for key in ready {
        kv_del(&h, &key).unwrap();
    }
    finish(&h, &last);
    assert!(kv_list(&h, Some("jobs:pending:")).unwrap().is_empty());
    check(&h, &id, 0, 1);
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_restricted_worker_cannot_start_a_job_it_cannot_settle() {
    let (url, h) = redis_fixture();
    let id = seal(&h, 1);
    let c = take(&h);
    let start = next(&h, &c, "active");
    // This connection can read everything and mutate the original job,
    // its lease and the batch, but not create callback primary keys.
    let user = format!("batch-fixture-{}", uuid::Uuid::new_v4());
    let secret = uuid::Uuid::new_v4().to_string();
    let mut client = reqwest::Url::parse(&url).unwrap();
    client.set_username(&user).unwrap();
    client.set_password(Some(&secret)).unwrap();
    conditional::redis_call(&h, |conn| {
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&user)
            .arg("reset")
            .arg("on")
            .arg(format!(">{secret}"))
            .arg("+@all")
            .arg("%R~*")
            .arg(format!("%W~jobs:data:{}*", c.id))
            .arg("%W~jobs:lease*")
            .arg("%W~jobs:pending:*")
            .arg("%W~jobs:ready*")
            .arg("%W~jobs:batch:*")
            .query::<()>(conn)
    })
    .unwrap();
    let restricted = open_kv(client.as_str()).unwrap();
    // A matching write receipt would only exercise a read fence.
    assert!(renew(&restricted, &c.id, &c.token, 120_000).unwrap());
    assert!(get(&h, &c.id).unwrap().unwrap().deadline_ms > c.deadline_ms);
    let outcomes = ["active", "expired"].map(|status| {
        crate::stdlib::jobs::tests::batch_boundary::retry_claim(&restricted, &c, status)
    });
    conditional::redis_call(&h, |conn| {
        redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&user)
            .query::<i64>(conn)
    })
    .unwrap();
    for outcome in outcomes {
        assert!(
            outcome.is_err_and(|e| conditional::is_permission_error(&e)),
            "denied activation or expiry must return without retrying"
        );
    }
    assert_eq!(text(&state(&h, &c.id), "status"), Some("claimed"));
    assert_eq!(get(&h, &c.id).unwrap().unwrap().phase, "claimed");
    check(&h, &id, 1, 0);
    assert!(write(&h, &c, &start, true));
    assert!(renew(&h, &c.id, &c.token, 240_000).unwrap());
    check(&h, &id, 1, 0);
    assert!(kv_list(&h, Some("jobs:pending:")).unwrap().is_empty());
    finish(
        &h,
        &Claim {
            snapshot: start,
            ..c
        },
    );
    check(&h, &id, 0, 1);
    for kind in ["on_complete", "on_success"] {
        let record = state(&h, &format!("cb-{id}-{kind}"));
        let stamp = text(&record, "created_at").unwrap();
        let key = format!("jobs:pending:50:{stamp}:cb-{id}-{kind}");
        assert_eq!(
            text(&record, "pending_key"),
            Some(key.as_str()),
            "must not backdate callbacks to activation"
        );
        assert!(
            matches!(kv_get(&h, &key).unwrap(), Value::String(s) if s == format!("cb-{id}-{kind}"))
        );
    }
}
#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_one_seal_cannot_split_across_queue_lookups() {
    let (url, h) = redis_fixture();
    conditional::redis_call(&h, ensure_ready_index).unwrap();
    let publish = url.clone();
    let (proxy, th) = exec_proxy(
        &url,
        ExecFault::AtQueueRead(
            b"jobs:paused:bulk".to_vec(),
            Box::new(move || {
                let other = open_kv(&publish).unwrap();
                let bid = uuid::Uuid::new_v4().to_string();
                let members = [("urgent", "05"), ("bulk", "50")].map(|(queue, priority)| {
                    let mut m = member(&other, &bid);
                    let Value::Map(mut data) = m.primary.value() else {
                        panic!()
                    };
                    m.pending = m.pending.replacen(":05:", &format!(":{priority}:"), 1);
                    set_text(&mut data, "pending_key", &m.pending);
                    set_text(&mut data, "queue", queue);
                    m.primary = Snapshot::prepare(&other, &Value::Map(data)).unwrap();
                    m
                });
                batch::seal(
                    &other,
                    &bid,
                    &summary(&other, &bid, 2),
                    &members,
                    &mut false,
                )
                .unwrap();
            }),
        ),
    );
    let queues = ["urgent".to_owned(), "bulk".to_owned()];
    let claim = gated_io(|| {
        claim_for_queues(
            &proxy,
            "jobs:pending:00:",
            "jobs:pending:99:~",
            "worker",
            600_000,
            Some(&queues),
        )
    })
    .unwrap()
    .unwrap();
    conditional::redis_call(&proxy, |conn| redis::cmd("PING").query::<String>(conn)).unwrap();
    assert_eq!(th.join().unwrap(), b"+PONG\r\n");
    assert_eq!(text(&claim.data, "queue"), Some("urgent"));
}
