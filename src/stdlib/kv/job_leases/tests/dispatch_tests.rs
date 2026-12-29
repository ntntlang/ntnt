use super::*;

#[test]
fn sqlite_pause_fences_claim_and_activation() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    let (id, pending) = fixture(&h, "pending");
    let mut data = state(&h, &id);
    set_text(&mut data, "queue", "mail");
    kv_set(&h, &data_key(&id), &Value::Map(data), None).unwrap();
    let pause = || kv_set(&h, "jobs:paused:mail", &Value::String("1".into()), None).unwrap();
    let take = || {
        retry_test_contention(HANG_GUARD, || {
            claim(&h, "jobs:pending:00:", "jobs:pending:99:~", "worker", 60000)
        })
        .unwrap()
    };
    pause();
    assert!(take().is_none(), "paused work must not be claimed");
    assert!(matches!(kv_get(&h, &pending).unwrap(),Value::String(v) if v==id));
    kv_del(&h, "jobs:paused:mail").unwrap();
    let claimed = take().unwrap();
    let active = next(&h, &claimed, "active");
    pause();
    assert!(
        !write(&h, &claimed, &active, true),
        "pause won before authorization"
    );
    assert_eq!(text(&state(&h, &id), "status"), Some("claimed"));
}

const FLOOR: &str = "jobs:pending:00:";
const CEILING: &str = "jobs:pending:99:~";
const FUTURE: u64 = i64::MAX as u64;

fn put(
    h: &Value,
    id: &str,
    queue: &str,
    priority: u8,
    when: u64,
    scheduled: bool,
    expires: bool,
) -> String {
    let marker = if scheduled { "s" } else { "" };
    let key = format!("jobs:pending:{priority:02}:{marker}{when:020}:{id}");
    let mut data = HashMap::from([
        ("id".into(), Value::String(id.into())),
        ("queue".into(), Value::String(queue.into())),
        (
            "status".into(),
            Value::String(if scheduled { "scheduled" } else { "pending" }.into()),
        ),
        ("pending_key".into(), Value::String(key.clone())),
        (
            "created_at".into(),
            Value::String("00000000000000000000".into()),
        ),
    ]);
    if scheduled {
        set_text(&mut data, "scheduled_at", &format!("{when:020}"));
    }
    if expires {
        data.insert("expires".into(), Value::Int(1));
    }
    let snapshot = Snapshot::prepare(h, &Value::Map(data)).unwrap();
    assert_eq!(admit(h, id, &key, &snapshot, None).unwrap(), None);
    key
}

fn pick(h: &Value, names: Option<&[String]>) -> Option<Claim> {
    retry_test_contention(HANG_GUARD, || {
        claim_for_queues(h, FLOOR, CEILING, "slot", 600_000, names)
    })
    .unwrap()
}

fn selection_contract(h: &Value) {
    // A pending job from a pre-index store. More than one migration page of
    // excluded work must not turn the allowlist into an unrestricted claim.
    for n in 0..135 {
        let id = format!("legacy-{n}");
        let key = format!("jobs:pending:01:{n:020}:{id}");
        let mut data = HashMap::new();
        for (name, value) in [
            ("id", id.as_str()),
            ("status", "pending"),
            ("queue", "off"),
            ("pending_key", key.as_str()),
        ] {
            set_text(&mut data, name, value);
        }
        kv_set(h, &data_key(&id), &Value::Map(data), None).unwrap();
        kv_set(h, &key, &Value::String(id), None).unwrap();
    }
    // A pre-upgrade scheduled job can have a numeric key equal to its
    // scheduled_at. It is not an immediate job from a fast producer.
    let legacy_key = format!("jobs:pending:00:{FUTURE:020}:legacy-future");
    let legacy = Value::Map(HashMap::from([
        ("id".into(), Value::String("legacy-future".into())),
        ("status".into(), Value::String("scheduled".into())),
        ("queue".into(), Value::String("legacy".into())),
        (
            "scheduled_at".into(),
            Value::String(format!("{FUTURE:020}")),
        ),
        ("pending_key".into(), Value::String(legacy_key.clone())),
    ]));
    kv_set(h, &data_key("legacy-future"), &legacy, None).unwrap();
    kv_set(h, &legacy_key, &Value::String("legacy-future".into()), None).unwrap();
    let mail = vec!["mail".to_owned()];
    let allowed = vec!["mail".to_owned(), "hold".to_owned(), "legacy".to_owned()];
    let pause = |name: &str| {
        kv_set(
            h,
            &format!("jobs:paused:{name}"),
            &Value::String("1".into()),
            None,
        )
        .unwrap()
    };
    pause("hold");
    put(h, "paused", "hold", 2, 0, false, false);
    put(h, "deferred", "hold", 3, FUTURE, true, true);
    put(h, "age-expired", "hold", 4, 1, true, true);
    put(h, "due", "mail", 40, 3, true, false);
    put(h, "skew", "mail", 40, FUTURE, false, false);
    put(h, "later", "mail", 51, 0, false, false);
    assert!(pick(h, Some(&[])).is_none());
    let expired = pick(h, Some(&allowed)).unwrap();
    assert_eq!(expired.id, "age-expired");
    assert!(!write(h, &expired, &next(h, &expired, "active"), true));
    let select = |at: u64, width| {
        retry_test_contention(HANG_GUARD, || {
            transaction(h, |store| {
                dispatch::select(
                    store,
                    Some(&mail),
                    FLOOR,
                    CEILING,
                    &format!("{at:020}"),
                    width,
                )
            })
        })
        .unwrap()
        .map(|(key, _)| key)
    };
    assert!(select(2, 1).unwrap().ends_with(":skew"));
    assert!(select(3, 1).unwrap().ends_with(":due"));
    // Each fresh selection sees new earlier arrivals despite continuous
    // appends to an excluded queue and the previous skipped prefix.
    for n in 0..3 {
        put(h, &format!("appended-{n}"), "off", 0, n, false, true);
        let id = format!("urgent-{n}");
        put(h, &id, "mail", 5, n, false, false);
        assert!(select(3, CLAIM_SPREAD)
            .unwrap()
            .ends_with(&format!(":{id}")));
        assert_eq!(pick(h, Some(&allowed)).unwrap().id, id);
    }
    kv_del(h, "jobs:paused:hold").unwrap();
    let resumed = pick(h, Some(&allowed)).unwrap();
    assert_eq!(resumed.id, "paused");
    expire(h, &resumed.id);
    let counts = retry_test_contention(HANG_GUARD, || recover(h, MAX_RECOVERY)).unwrap();
    assert_eq!(counts.requeued, 1);
    let reclaimed = pick(h, Some(&allowed)).unwrap();
    assert_eq!(reclaimed.id, resumed.id);
    assert_ne!(reclaimed.token, resumed.token);
    assert!(!write(h, &resumed, &next(h, &resumed, "active"), true));
    for _ in 0..3 {
        assert!(pick(h, Some(&["off".into()]))
            .unwrap()
            .id
            .starts_with("appended-"));
    }
    assert!(pick(h, Some(&["off".into()]))
        .unwrap()
        .id
        .starts_with("legacy-"));
    pause("off");
    pause("mail");
    pause("legacy");
    assert!(
        pick(h, None).is_none(),
        "future work must not expire before its scheduled time"
    );
    kv_del(h, "jobs:paused:mail").unwrap();
    let first = pick(h, None).unwrap();
    let second = pick(h, None).unwrap();
    let mut same_priority = [first.id, second.id];
    same_priority.sort();
    assert_eq!(same_priority, ["due", "skew"]);
    assert_eq!(pick(h, None).unwrap().id, "later");
    assert!(pick(h, None).is_none());
}

#[test]
fn obsolete_legacy_position_does_not_overtake_another_job() {
    let h = open_kv("sqlite::memory:").unwrap();
    let old = "jobs:pending:05:00000000000000000000:retry";
    // An old job without pending_key was manually retried. The primary now
    // identifies the new live position but the original entry survived.
    kv_set(&h, old, &Value::String("retry".into()), None).unwrap();
    put(&h, "intervening", "mail", 5, 1, false, false);
    let current = put(&h, "retry", "mail", 5, 2, false, false);
    let take = || pick(&h, Some(&["mail".into()]));
    let first = take().expect("a repaired stale head must not force an idle poll");
    assert_eq!(first.id, "intervening");
    assert!(matches!(kv_get(&h, old).unwrap(), Value::Unit));
    assert_eq!(
        text(&take().unwrap().data, "pending_key"),
        Some(current.as_str())
    );
}

#[test]
fn sqlite_dispatch_commits_progress_before_the_next_page() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    let db = get_sqlite_kv(&h).unwrap();
    for n in 0..129 {
        let id = format!("old-{n}");
        let key = format!("jobs:pending:01:{n:020}:{id}");
        kv_set(
            &h,
            &data_key(&id),
            &Value::Map(HashMap::from([
                ("id".into(), Value::String(id.clone())),
                ("queue".into(), Value::String("mail".into())),
            ])),
            None,
        )
        .unwrap();
        kv_set(&h, &key, &Value::String(id), None).unwrap();
    }
    db.lock()
        .unwrap()
        .conn
        .execute_batch(
            "CREATE TRIGGER interrupt_backfill BEFORE INSERT ON _kv
         WHEN NEW.key GLOB 'jobs:dispatch:v1:*:old-128'
         BEGIN SELECT RAISE(ABORT, 'page two'); END;",
        )
        .unwrap();
    let names = ["mail".into()];
    assert!(retry_test_contention(HANG_GUARD, || claim_for_queues(
        &h,
        FLOOR,
        CEILING,
        "slot",
        60_000,
        Some(&names)
    ))
    .is_err());
    assert_eq!(kv_list(&h, Some("jobs:dispatch:v1:")).unwrap().len(), 128);
    assert!(matches!(
        kv_get(&h, "jobs:dispatch_initialized:v1").unwrap(),
        Value::Unit
    ));
    db.lock()
        .unwrap()
        .conn
        .execute_batch("DROP TRIGGER interrupt_backfill")
        .unwrap();
    put(&h, "new", "mail", 0, 1, false, false);
    assert_eq!(pick(&h, Some(&names)).unwrap().id, "new");
    assert_eq!(kv_list(&h, Some("jobs:dispatch:v1:")).unwrap().len(), 129);
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
fn redis_migration_renews_in_chunks_and_keeps_progress_on_conflict() {
    let (url, h) = redis_fixture();
    let (_, a) = fixture(&h, "pending");
    let (_, b) = fixture(&h, "pending");
    let mut renewals = 0;
    conditional::redis_call(&h, |conn| {
        let keys = [a.clone(), b.clone()];
        let sizes = [800_000, 800_000];
        for start in 0..2 {
            let count = dispatch::redis_chunk(conn, &keys[start..], &sizes[start..], |_| {
                renewals += 1;
                Ok(())
            })?;
            assert_eq!(count, 1);
        }
        Ok(())
    })
    .unwrap();
    assert!(
        renewals >= 4,
        "large primaries shared one migration lock interval"
    );
    let (_, removed) = fixture(&h, "pending");
    let (_, kept) = fixture(&h, "pending");
    let key = removed.clone();
    let other = url.clone();
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::Compete(Box::new(move || {
            kv_del(&open_kv(&other).unwrap(), &key).unwrap();
        })),
    );
    // One call, not the whole-scan retry wrapper. The conflict must be
    // handled here and the live sibling still published.
    gated_io(|| {
        conditional::redis_call_raw(&proxy, |conn| {
            dispatch::redis_chunk(conn, &[removed, kept.clone()], &[100, 100], |_| Ok(()))
        })
    })
    .unwrap();
    assert_eq!(thread.join().unwrap(), COMMITTED);
    let rows: Vec<String> = conditional::redis_call(&h, |conn| {
        redis::cmd("ZRANGEBYLEX")
            .arg(READY)
            .arg("[jobs:dispatch:v1:")
            .arg("(jobs:dispatch:v1;")
            .query(conn)
    })
    .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|m| m.ends_with(&kept)));
}

fn pause_order(h: &Value) {
    put(h, "before", "mail", 1, 0, false, false);
    let claimed = pick(h, Some(&["mail".into()])).unwrap();
    let dead = next(h, &claimed, "dead");
    kv_set(h, "jobs:paused:mail", &Value::String("paused".into()), None).unwrap();
    assert!(
        !write(h, &claimed, &dead, true),
        "paused unknown job must not die"
    );
    kv_del(h, "jobs:paused:mail").unwrap();
    assert!(write(h, &claimed, &dead, true));
    put(h, "after", "mail", 1, 0, false, false);
    let claimed = pick(h, Some(&["mail".into()])).unwrap();
    let active = next(h, &claimed, "active");
    assert!(write(h, &claimed, &active, true));
    kv_set(h, "jobs:paused:mail", &Value::String("paused".into()), None).unwrap();
    assert!(
        write(h, &claimed, &active, true),
        "a later pause cannot invalidate a committed receipt"
    );
    expire(h, &claimed.id);
    assert!(!write(h, &claimed, &active, true));
}

#[test]
fn sqlite_pause_order() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    pause_order(&h);
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
fn redis_pause_order() {
    let (_, h) = redis_fixture();
    pause_order(&h);
}

#[test]
fn sqlite_queue_selection() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    selection_contract(&h);
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
fn redis_queue_selection() {
    let (_, h) = redis_fixture();
    let now = transaction(&h, |store| store.now()).unwrap();
    REDIS_MS.sync_scope(now, || selection_contract(&h));
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
fn redis_pause_between_selection_and_commit_reselects() {
    let (url, h) = redis_fixture();
    let key = put(&h, "held", "mail", 1, 0, false, false);
    put(&h, "other", "out", 25, 1, false, false);
    conditional::redis_call(&h, ensure_ready_index).unwrap();
    let original = conditional::read(&h, &data_key("held")).unwrap();
    let other = url.clone();
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::Compete(Box::new(move || {
            kv_set(
                &open_kv(&other).unwrap(),
                "jobs:paused:mail",
                &Value::String("1".into()),
                None,
            )
            .unwrap();
        })),
    );
    let claimed = controlled(
        |_, _| {},
        || {
            let before = wait_now();
            let claim = gated_io(|| pick(&proxy, Some(&["mail".into(), "out".into()]))).unwrap();
            assert!(wait_now() > before, "the conflict must cause a retry");
            assert_eq!(
                claim.sent,
                wait_now(),
                "the successful lease must not include prior selection and backoff"
            );
            claim
        },
    );
    assert_eq!(thread.join().unwrap(), COMMITTED);
    assert_eq!(claimed.id, "other");
    assert_eq!(conditional::read(&h, &data_key("held")).unwrap(), original);
    assert!(matches!(kv_get(&h,&key).unwrap(),Value::String(v) if v=="held"));
    assert!(get(&h, "held").unwrap().is_none());
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
fn redis_pause_wins_at_activation_commit() {
    let (url, h) = redis_fixture();
    put(&h, "stop", "mail", 1, 0, false, false);
    let claimed = pick(&h, Some(&["mail".into()])).unwrap();
    let other = url.clone();
    let (proxy, thread) = exec_proxy(
        &url,
        ExecFault::Compete(Box::new(move || {
            kv_set(
                &open_kv(&other).unwrap(),
                "jobs:paused:mail",
                &Value::String("1".into()),
                None,
            )
            .unwrap();
        })),
    );
    let active = next(&h, &claimed, "active");
    gated_io(|| {
        assert!(!write(&proxy, &claimed, &active, true));
        // The proxy checks the first script was rejected. Acknowledge the
        // surviving claim with a guarded read to finish the exchange.
        assert!(write(&proxy, &claimed, &claimed.snapshot, true));
    });
    assert_eq!(thread.join().unwrap(), COMMITTED);
    assert_eq!(text(&state(&h, "stop"), "status"), Some("claimed"));
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
fn redis_dispatch_is_rebuilt_and_a_bad_type_blocks_admission_before_commit() {
    let (_, h) = redis_fixture();
    conditional::redis_call(&h, ensure_ready_index).unwrap();
    let key = put(&h, "rebuild", "mail", 20, 1, false, false);
    conditional::redis_call(&h, |conn| redis::cmd("DEL").arg(READY).query::<()>(conn)).unwrap();
    assert_eq!(pick(&h, Some(&["mail".into()])).unwrap().id, "rebuild");
    assert!(matches!(kv_get(&h, &key).unwrap(), Value::Unit));
    conditional::redis_call(&h, |conn| {
        redis::cmd("SET").arg(READY).arg("bad").query::<()>(conn)
    })
    .unwrap();
    assert!(submit_unique(&h, "refused", "jobs:unique:refused").is_err());
    for key in [
        "jobs:data:refused",
        "jobs:pending:05:00000000000000000000:refused",
        "jobs:unique:refused",
    ] {
        assert!(matches!(kv_get(&h, key).unwrap(), Value::Unit));
    }
}
#[test]
fn invalid_wrapped_primary_cannot_create_invisible_ready_work() {
    let h = open_kv("sqlite::memory:").unwrap();
    let payload = Value::Map(HashMap::from([("deep".into(), Value::Int(1))]));
    let mut primary = Snapshot::prepare(
        &h,
        &Value::Map(HashMap::from([("payload".into(), payload)])),
    )
    .unwrap();
    // Too deep to read back. `prepare` refuses to write this.
    let nested = format!("{}1{}", "[".repeat(126), "]".repeat(126));
    primary.raw = primary.raw.replace('1', &nested);
    let key = "jobs:pending:50:00000000000000000001:deep";
    assert!(admit(&h, "deep", key, &primary, Some(("jobs:unique:deep", 100))).is_err());
    assert!(kv_list(&h, Some("jobs:")).unwrap().is_empty());
}

#[test]
fn sqlite_migration_budgets_examined_rows_even_if_they_are_new() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    let page =
        || retry_test_contention(HANG_GUARD, || transaction(&h, dispatch::sqlite_page)).unwrap();
    for n in 0..128 {
        put(&h, &format!("first-{n}"), "mail", 1, n, false, false);
    }
    put(&h, "tail", "mail", 90, 0, false, false);
    assert!(!page());
    for n in 0..256 {
        put(&h, &format!("new-{n}"), "mail", 30, n, false, false);
    }
    assert!(!page(), "a single page scanned past all newer keys");
    assert!(page() || page());
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_repeated_pause_does_not_invalidate_unrelated_work() {
    let (url, h) = redis_fixture();
    put(&h, "paused", "held", 1, 0, false, false);
    put(&h, "ok", "mail", 5, 0, false, false);
    kv_set(&h, "jobs:paused:held", &Value::String("one".into()), None).unwrap();
    let other = open_kv(&url).unwrap();
    let mut plans = 0;
    transaction(&h, |store| {
        plans += 1;
        let picked = dispatch::select(
            store,
            Some(&["held".into(), "mail".into()]),
            FLOOR,
            CEILING,
            "00000000000000000001",
            1,
        )?
        .unwrap();
        assert!(picked.0.ends_with(":ok"));
        if plans == 1 {
            kv_set(
                &other,
                "jobs:paused:held",
                &Value::String("two".into()),
                None,
            )
            .unwrap();
        }
        store.fence = true;
        Ok(())
    })
    .unwrap();
    assert_eq!(plans, 1, "unrelated pause metadata conflicted");
}
#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_migration_can_finish_after_a_slow_primary_read() {
    let (url, h) = redis_fixture();
    let (id, _) = fixture(&h, "pending");
    let remote = url.clone();
    // Expire the election lock during the actual primary read, not a sleep.
    let (proxy, th) = exec_proxy(
        &url,
        ExecFault::AtQueueRead(
            data_key(&id).into_bytes(),
            Box::new(move || {
                let mut conn = redis::Client::open(remote)
                    .unwrap()
                    .get_connection()
                    .unwrap();
                assert!(redis::cmd("PEXPIREAT")
                    .arg(READY_MIGRATION_LOCK)
                    .arg(1)
                    .query::<bool>(&mut conn)
                    .unwrap());
            }),
        ),
    );
    let result = gated_io(|| conditional::redis_call_raw(&proxy, ensure_ready_index));
    conditional::redis_call(&proxy, |conn| redis::cmd("PING").query::<String>(conn)).unwrap();
    assert_eq!(th.join().unwrap(), b"+PONG\r\n");
    assert!(result.is_ok(), "migration lost progress: {result:?}");
    assert!(conditional::redis_call(&h, ready_index_initialized).unwrap());
}
#[test]
fn paused_exact_claim_never_widens_to_another_job() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    let only = put(&h, "paused", "hold", 25, 1, false, false);
    let peer = put(&h, "other", "mail", 25, 2, false, false);
    kv_set(
        &h,
        "jobs:paused:hold",
        &Value::String("paused".into()),
        None,
    )
    .unwrap();
    let picked =
        retry_test_contention(HANG_GUARD, || claim(&h, &only, &only, "slot", 60_000)).unwrap();
    assert!(picked.is_none(), "exact claim escaped its bounds");
    assert!(matches!(kv_get(&h,&peer).unwrap(), Value::String(s) if s=="other"));
    assert_eq!(pick(&h, None).unwrap().id, "other");
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_malformed_legacy_pairs_do_not_block_other_bands() {
    for configured in [false, true] {
        let (url, h) = redis_fixture();
        let owned = configured.then(|| {
            open_private_queue(
                &url,
                HANG_GUARD,
                KvTimeouts {
                    connect: Some(HANG_GUARD),
                    ..Default::default()
                },
            )
            .unwrap()
        });
        let worker = owned.as_ref().map_or(&h, OwnedKvHandle::value);
        malformed_legacy_pairs(&h, worker);
    }
}

fn malformed_legacy_pairs(h: &Value, worker: &Value) {
    let bad = "jobs:pending:01:00000000000000000000:broken";
    let wrong = "jobs:pending:01:00000000000000000001:wrong";
    let healthy = put(h, "good", "mail", 50, 3, false, false);
    kv_set(h, bad, &Value::String("broken".into()), None).unwrap();
    conditional::redis_call(h, |conn| {
        redis::pipe()
            .cmd("RPUSH")
            .arg("jobs:data:broken")
            .arg("old")
            .ignore()
            .cmd("RPUSH")
            .arg(wrong)
            .arg("old")
            .ignore()
            .del(READY)
            .ignore()
            .query::<()>(conn)
    })
    .unwrap();
    let claimed = claim(
        worker,
        "jobs:pending:50:",
        "jobs:pending:50:~",
        "slot",
        60_000,
    )
    .unwrap()
    .unwrap();
    assert_eq!(claimed.id, "good");
    assert!(matches!(kv_get(h, &healthy).unwrap(), Value::Unit));
    assert!(matches!(kv_get(h,bad).unwrap(),Value::String(s) if s=="broken"));
    conditional::redis_call(h, |conn| {
        for key in ["jobs:data:broken", wrong] {
            assert_eq!(
                redis::cmd("LINDEX").arg(key).arg(0).query::<String>(conn)?,
                "old"
            );
        }
        assert_eq!(
            redis::cmd("ZLEXCOUNT")
                .arg(READY)
                .arg("[jobs:dispatch:v1:")
                .arg("(jobs:dispatch:v1;")
                .query::<usize>(conn)?,
            0
        );
        assert!(ready_index_initialized(conn)?);
        Ok(())
    })
    .unwrap();
}
