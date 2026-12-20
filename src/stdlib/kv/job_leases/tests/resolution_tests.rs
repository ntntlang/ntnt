use super::*;
use batch_commits::{active, check, member, summary};
use resolution::{resolve, Decision};

const UNIQUE: &str = "jobs:unique:once";
const AUDIT_TTL: i64 = 90 * 86400;

// Start with a real tracked member, claim it, then let recovery classify
// the expired execution. The pre-C2 summary deliberately lacks the new field.
fn lost(h: &Value) -> (String, Claim, Decision) {
    let id = uuid::Uuid::new_v4().to_string();
    let mut job = member(h, &id);
    let Value::Map(mut data) = job.primary.value() else {
        panic!()
    };
    set_text(&mut data, "dedup_key", UNIQUE);
    job.primary = Snapshot::prepare(h, &Value::Map(data)).unwrap();
    job.unique = Some((UNIQUE.into(), 86400));
    batch::seal(h, &id, &summary(h, &id, 1), &[job], &mut false).unwrap();
    let claim = active(h);
    let allowed = || {
        retry_test_contention(HANG_GUARD, || {
            authorize_failure_handler(h, &claim.id, &claim.token, &claim.snapshot)
        })
        .unwrap()
    };
    assert!(allowed());
    expire(h, &claim.id);
    assert!(!allowed(), "the primary alone still says active");
    let counts = retry_test_contention(HANG_GUARD, || recover(h, 1)).unwrap();
    assert_eq!(counts.unknown, 1);
    let raw = conditional::read(h, &data_key(&claim.id)).unwrap().unwrap();
    let observation_id = resolution::observation(&claim.id, &raw, &state(h, &claim.id)).unwrap();
    let decision = Decision {
        observation_id,
        outcome: "non_success".into(),
        actor: "operator".into(),
        reason: "refused by provider".into(),
        evidence_ref: None,
    };
    check(h, &id, 1, 0);
    (id, claim, decision)
}

fn non_success(h: &Value, bid: &str, claim: &Claim, d: &Decision) {
    let id = &claim.id;
    let saved = resolution::lookup(h, id).unwrap();
    assert!(
        !retry_test_contention(HANG_GUARD, || authorize_failure_handler(
            h,
            id,
            &claim.token,
            &claim.snapshot
        ))
        .unwrap()
    );
    assert_eq!(saved.decision, *d);
    assert_eq!(text(&state(h, id), "status"), Some("resolved_non_success"));
    let summary_key = format!("jobs:batch:{bid}");
    let receipt_key = format!("jobs:resolution:{id}");
    let completion = data_key(&format!("cb-{bid}-on_complete"));
    let before = || {
        [&summary_key, &receipt_key, &completion, &data_key(id)]
            .map(|k| conditional::read(h, k).unwrap().unwrap())
    };
    let original = before();
    for record in [
        original[0].value(),
        state(h, &format!("cb-{bid}-on_complete"))["payload"].clone(),
    ] {
        let Value::Map(m) = record else { panic!() };
        for field in ["pending", "dead", "cancelled", "succeeded", "expired"] {
            assert!(matches!(m[field], Value::Int(0)), "{field}");
        }
        assert!(matches!(m["resolved_non_success"], Value::Int(1)));
        assert_eq!(text(&m, "status"), Some("complete"));
        assert!(!m.contains_key("reason"));
    }
    assert_eq!(kv_list(h, Some("jobs:pending:")).unwrap().len(), 1);
    for kind in ["on_death", "on_success"] {
        assert!(matches!(
            kv_get(h, &data_key(&format!("cb-{bid}-{kind}"))).unwrap(),
            Value::Unit
        ));
    }
    assert!(!write(h, claim, &next(h, claim, "completed"), true));
    assert_eq!(
        resolve(h, id, d, None, 86400).unwrap().decision_id,
        saved.decision_id
    );
    for wrong in [
        Decision {
            reason: "different".into(),
            ..d.clone()
        },
        Decision {
            outcome: "success".into(),
            ..d.clone()
        },
    ] {
        assert!(resolve(h, id, &wrong, None, AUDIT_TTL).is_err());
    }
    assert_eq!(original, before());
}

#[test]
fn sqlite_resolution_rolls_back_all_writes_and_expires_only_the_receipt() {
    let h = open_kv("sqlite::memory:").unwrap();
    set_sqlite_test_time(&h, 100);
    let (bid, c, d) = lost(&h);
    let db = get_sqlite_kv(&h).unwrap();
    for (name, clause) in [
        (
            "receipt",
            "INSERT ON _kv WHEN NEW.key LIKE 'jobs:resolution:%'",
        ),
        ("owner", "DELETE ON _kv WHEN OLD.key LIKE 'jobs:unique:%'"),
    ] {
        db.lock()
            .unwrap()
            .conn
            .execute_batch(&format!(
                "CREATE TRIGGER skip BEFORE {clause} BEGIN SELECT RAISE(IGNORE); END"
            ))
            .unwrap();
        assert!(resolve(&h, &c.id, &d, None, AUDIT_TTL).is_err(), "{name}");
        assert!(resolution::lookup(&h, &c.id).is_err());
        assert!(
            matches!(kv_get(&h,UNIQUE).unwrap(),Value::String(owner) if owner==format!("v1:{}",c.id))
        );
        assert_eq!(text(&state(&h, &c.id), "status"), Some("outcome_unknown"));
        assert!(kv_list(&h, Some("jobs:pending:")).unwrap().is_empty());
        check(&h, &bid, 1, 0);
        db.lock()
            .unwrap()
            .conn
            .execute_batch("DROP TRIGGER skip")
            .unwrap();
    }
    let first = resolve(&h, &c.id, &d, None, AUDIT_TTL).unwrap();
    assert!(matches!(kv_get(&h, UNIQUE).unwrap(), Value::Unit));
    assert_eq!(first.resolved_at_ms, 100_000);
    set_sqlite_test_time(&h, 101);
    non_success(&h, &bid, &c, &d);
    set_sqlite_test_time(&h, 100 + AUDIT_TTL - 1);
    assert_eq!(
        resolution::lookup(&h, &c.id).unwrap().decision_id,
        first.decision_id
    );
    set_sqlite_test_time(&h, 100 + AUDIT_TTL);
    assert!(resolution::lookup(&h, &c.id).is_err());
    assert!(resolve(&h, &c.id, &d, None, AUDIT_TTL).is_err());
    assert_eq!(
        text(&state(&h, &c.id), "status"),
        Some("resolved_non_success")
    );
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_resolution_lost_reply_rechecks_receipt_without_repeating_settlement() {
    let (url, h) = redis_fixture();
    let (bid, c, d) = lost(&h);
    let (proxy, th) = exec_proxy(&url, ExecFault::LoseAck);
    let (result, evidence) = crate::stdlib::jobs::outcome::perform(|| {
        gated_io(|| resolve(&proxy, &c.id, &d, Some(86400), AUDIT_TTL))
    });
    assert_eq!(th.join().unwrap(), COMMITTED);
    assert_eq!(
        evidence.reason,
        result.is_err().then_some("job_control_unconfirmed")
    );
    match result {
        Err(e) => assert!(e.contains("unconfirmed"), "{e}"),
        Ok(receipt) => assert_eq!(
            receipt.decision_id,
            resolution::lookup(&h, &c.id).unwrap().decision_id
        ),
    }
    assert!(matches!(kv_get(&h, UNIQUE).unwrap(), Value::Unit));
    non_success(&h, &bid, &c, &d);
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_competing_resolutions_have_one_winner_and_preserve_uniqueness() {
    let (url, h) = redis_fixture();
    let (bid, c, d) = lost(&h);
    let winner = Decision {
        outcome: "success".into(),
        reason: "provider confirmed".into(),
        ..d.clone()
    };
    let other = url.clone();
    let id = c.id.clone();
    let (proxy, th) = exec_proxy(
        &url,
        ExecFault::Compete(Box::new(move || {
            let direct = open_kv(&other).unwrap();
            resolve(&direct, &id, &winner, Some(86400), AUDIT_TTL).unwrap();
        })),
    );
    let loser = gated_io(|| resolve(&proxy, &c.id, &d, None, AUDIT_TTL)).unwrap_err();
    assert!(loser.contains("different resolution"), "{loser}");
    assert_eq!(th.join().unwrap(), COMMITTED);
    check(&h, &bid, 0, 1);
    assert_eq!(text(&state(&h, &c.id), "status"), Some("completed"));
    assert!(matches!(kv_get(&h,UNIQUE).unwrap(),Value::String(s) if s==format!("v1:{}",c.id)));
    assert_eq!(
        resolution::lookup(&h, &c.id).unwrap().decision.outcome,
        "success"
    );
}

#[test]
#[ignore = "requires disposable NTNT_RETENTION_TEST_REDIS"]
fn redis_resolution_preserves_a_successor_reservation_at_commit() {
    let (url, h) = redis_fixture();
    let (bid, c, d) = lost(&h);
    let other = url.clone();
    let (proxy, th) = exec_proxy(
        &url,
        ExecFault::Compete(Box::new(move || {
            kv_set(
                &open_kv(&other).unwrap(),
                UNIQUE,
                &Value::String("v1:successor".into()),
                None,
            )
            .unwrap();
        })),
    );
    gated_io(|| resolve(&proxy, &c.id, &d, None, AUDIT_TTL)).unwrap();
    assert_eq!(th.join().unwrap(), COMMITTED);
    assert!(matches!(kv_get(&h,UNIQUE).unwrap(),Value::String(s) if s=="v1:successor"));
    non_success(&h, &bid, &c, &d);
}
