use super::*;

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
    let claimed = gated_io(|| pick(&proxy, Some(&["mail".into(), "out".into()]))).unwrap();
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
    conditional::redis_call(&h, |conn| {
        redis::cmd("DEL").arg(dispatch::INDEX).query::<()>(conn)
    })
    .unwrap();
    assert_eq!(pick(&h, Some(&["mail".into()])).unwrap().id, "rebuild");
    assert!(matches!(kv_get(&h, &key).unwrap(), Value::Unit));
    conditional::redis_call(&h, |conn| {
        redis::cmd("SET")
            .arg(dispatch::INDEX)
            .arg("bad")
            .query::<()>(conn)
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
