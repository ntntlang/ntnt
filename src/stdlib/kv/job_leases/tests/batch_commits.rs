use super::*;
use batch::Member;

fn member(h: &Value, bid: &str) -> Member {
    let id = uuid::Uuid::new_v4().to_string();
    let pending = format!("jobs:pending:05:00000000000000000000:{id}");
    let mut job = HashMap::new();
    for (name, value) in [
        ("id", id.as_str()),
        ("batch_id", bid),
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
fn summary(h: &Value, id: &str, n: i64) -> Snapshot {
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
fn check(h: &Value, id: &str, pending: i64, succeeded: i64) {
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
fn active(h: &Value) -> Claim {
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
    let result = gated_io(|| {
        batch::seal(
            &proxy,
            &id,
            &summary(&h, &id, 1),
            std::slice::from_ref(&job),
            &mut uncertain,
        )
    });
    assert_eq!(thread.join().unwrap(), COMMITTED);
    assert!(uncertain);
    if let Err(e) = result {
        assert!(e.to_string().contains("unconfirmed"));
    }
    assert!(matches!(kv_get(&h, &job.pending).unwrap(), Value::Unit));
    check(&h, &id, 0, 1);
}
