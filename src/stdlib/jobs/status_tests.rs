//! Snapshot tests for `ntnt jobs status`: one store-clock sample, waits
//! measured from eligibility rather than creation, and read-only, bounded
//! lease inspection. Every case passes the sample explicitly.
use super::lease_tests::retry_local_busy;
use super::status::snapshot;
use super::*;

const SECOND: u128 = 1_000_000_000;
/// The status sample: 1,000 seconds after the epoch on the store clock.
const NOW: u128 = 1_000 * SECOND;
/// Never printed: status must not read payloads into its output.
const CANARY: &str = "payload-canary";

fn store() -> Value {
    kv::open_kv(":memory:").unwrap()
}

fn record(handle: &Value, id: &str, status: &str, fields: Vec<(&str, Value)>) {
    let payload = HashMap::from([("token".to_owned(), Value::String(CANARY.into()))]);
    let mut data = HashMap::from([
        ("id".to_owned(), Value::String(id.into())),
        ("status".to_owned(), Value::String(status.into())),
        // Created long before any eligibility time below.
        ("created_at".to_owned(), Value::String(format!("{:020}", 1))),
        ("payload".to_owned(), Value::Map(payload)),
    ]);
    for (key, value) in fields {
        data.insert(key.to_owned(), value);
    }
    kv::kv_set(handle, &format!("jobs:data:{id}"), &Value::Map(data), None).unwrap();
}

/// A queued job whose ready key carries `ready`, optionally with `scheduled_at`.
fn queued(handle: &Value, id: &str, status: &str, ready: u128, scheduled: Option<u128>) {
    let pending = format!("jobs:pending:50:{ready:020}:{id}");
    let mut fields = vec![("pending_key", Value::String(pending.clone()))];
    if let Some(at) = scheduled {
        fields.push(("scheduled_at", Value::String(format!("{at:020}"))));
    }
    record(handle, id, status, fields);
    kv::kv_set(handle, &pending, &Value::String(id.into()), None).unwrap();
}

fn read(handle: &Value, now: u128, lease_limit: usize) -> JobStatusSnapshot {
    let status = retry_local_busy("status", || snapshot(handle, now, lease_limit)).unwrap();
    assert!(!format!("{status:?}").contains(CANARY));
    assert!(!status.due_work_lines().concat().contains(CANARY));
    status
}

fn lines(status: &JobStatusSnapshot) -> Vec<String> {
    status.due_work_lines()
}

#[test]
fn pending_order_is_not_a_delay_and_scheduled_keys_are_readable() {
    let handle = store();
    queued(&handle, "fast", "pending", NOW + SECOND, None);
    queued(
        &handle,
        "retry",
        "pending",
        NOW + SECOND,
        Some(NOW - SECOND),
    );
    for (id, when) in [("ready", NOW - SECOND), ("later", NOW + 1)] {
        let key = format!("jobs:pending:50:s{when:020}:{id}");
        record(
            &handle,
            id,
            "scheduled",
            vec![
                ("scheduled_at", Value::String(format!("{when:020}"))),
                ("pending_key", Value::String(key.clone())),
            ],
        );
        kv::kv_set(&handle, &key, &Value::String(id.into()), None).unwrap();
    }
    let due = read(&handle, NOW, 8).due;
    assert_eq!(
        due,
        DueWork {
            due_now: 3,
            oldest_wait_ns: Some(SECOND),
            unclassified: 0
        }
    );
}

#[test]
fn empty_store_has_nothing_due() {
    let status = read(&store(), NOW, 8);
    assert_eq!(
        status,
        JobStatusSnapshot {
            counts: JobStatusCounts::default(),
            sampled_at_ns: NOW,
            due: DueWork::default(),
            recovery: Ok(RecoveryBacklog::default()),
        }
    );
    assert_eq!(
        lines(&status),
        [
            "Due now:    0",
            "Oldest due: none",
            "Recovery:   0 expired claims awaiting recovery",
        ]
    );
}

#[test]
fn due_work_is_measured_from_eligibility_at_one_sample() {
    let handle = store();
    // Due exactly at the sample; one nanosecond later is not due.
    queued(&handle, "at-sample", "pending", NOW, None);
    queued(&handle, "next-ns", "scheduled", NOW + 1, Some(NOW + 1));
    // The oldest due job: eligible 30 s before the sample.
    queued(&handle, "waiting", "pending", NOW - 30 * SECOND, None);
    // Scheduled 5 s ago, and a retry whose backoff ended 7 s ago. Both were
    // created long before; only eligibility counts.
    let scheduled = NOW - 5 * SECOND;
    queued(
        &handle,
        "scheduled",
        "scheduled",
        scheduled,
        Some(scheduled),
    );
    let backoff = NOW - 7 * SECOND;
    queued(&handle, "retry", "retrying", backoff, Some(backoff));
    // Still backing off, and scheduled past the 20-digit range.
    let later = NOW + 60 * SECOND;
    queued(&handle, "backing-off", "retrying", later, Some(later));
    let far = 10_u128.pow(25);
    queued(&handle, "far", "scheduled", far, Some(far));
    // Retried by hand 2 s ago after an old backoff: the new ready time counts.
    queued(
        &handle,
        "manual",
        "pending",
        NOW - 2 * SECOND,
        Some(NOW - 100 * SECOND),
    );
    // Retried by hand during a backoff: workers still wait for scheduled_at.
    queued(
        &handle,
        "early-retry",
        "pending",
        NOW - 40 * SECOND,
        Some(NOW + 10 * SECOND),
    );
    // Terminal history keeps its old ready key but is not queued.
    let old_key = format!("jobs:pending:50:{:020}:done", 1);
    record(
        &handle,
        "done",
        "completed",
        vec![("pending_key", Value::String(old_key))],
    );

    let status = read(&handle, NOW, 8);
    assert_eq!(
        status,
        JobStatusSnapshot {
            counts: JobStatusCounts {
                pending: 4,
                scheduled: 3,
                retrying: 2,
                completed: 1,
                total: 10,
                ..JobStatusCounts::default()
            },
            sampled_at_ns: NOW,
            due: DueWork {
                due_now: 5,
                oldest_wait_ns: Some(30 * SECOND),
                unclassified: 0,
            },
            recovery: Ok(RecoveryBacklog::default()),
        }
    );
    assert_eq!(
        lines(&status),
        [
            "Due now:    5",
            "Oldest due: 30s since eligible",
            "Recovery:   0 expired claims awaiting recovery",
        ]
    );
    // Only the two plain enqueues are due before every explicit schedule.
    let early = read(&handle, 0, 8);
    assert_eq!(
        early.due,
        DueWork {
            due_now: 2,
            oldest_wait_ns: Some(0),
            unclassified: 0
        }
    );
}

#[test]
fn expired_claims_are_reported_apart_from_unknown_outcomes() {
    let handle = store();
    kv::set_sqlite_test_time(&handle, 100);
    let claim = |id: &str| {
        queued(&handle, id, "pending", NOW, None);
        let claim = retry_local_busy("claim", || {
            kv::job_leases::claim(&handle, "jobs:pending:", "jobs:pending:~", "w", 12_000)
        })
        .unwrap()
        .expect("seeded job was not claimable");
        assert_eq!(claim.id, id);
        claim
    };
    // Claimed at 100 s with 12 s leases: due at exactly 112 s.
    claim("expired");
    let running = claim("running");
    let mut active = running.data.clone();
    active.insert("status".into(), Value::String("active".into()));
    let key = "jobs:data:running";
    let start = history::Prepared::new(&handle, key, Some(running.snapshot), active).unwrap();
    assert!(retry_local_busy("activate", || start.apply_owned(&handle)).unwrap());
    // Renewed at 104 s: due at 116 s instead.
    let renewed = claim("renewed");
    kv::set_sqlite_test_time(&handle, 104);
    let renew = || kv::job_leases::renew(&handle, "renewed", &renewed.token, 12_000);
    assert!(retry_local_busy("renew", renew).unwrap());
    // Already recovered: counted as Unknown, never as awaiting recovery.
    record(&handle, "unknown", "outcome_unknown", vec![]);

    let counts = JobStatusCounts {
        claimed: 2,
        active: 1,
        outcome_unknown: 1,
        total: 4,
        ..JobStatusCounts::default()
    };
    let before = read(&handle, 112 * SECOND - 1_000_000, 8);
    assert_eq!(before.counts, counts);
    assert_eq!(before.recovery, Ok(RecoveryBacklog::default()));
    let at = read(&handle, 112 * SECOND, 8);
    assert_eq!(
        at,
        JobStatusSnapshot {
            counts: counts.clone(),
            sampled_at_ns: 112 * SECOND,
            due: DueWork::default(),
            recovery: Ok(RecoveryBacklog {
                unstarted: 1,
                executing: 1,
                ..RecoveryBacklog::default()
            }),
        }
    );
    assert_eq!(
        lines(&at)[2],
        "Recovery:   2 expired claims awaiting recovery \
         (1 unstarted, 1 will need reconciliation)"
    );
    let later = read(&handle, 116 * SECOND, 8);
    assert_eq!(later.counts, counts);
    assert_eq!(
        later.recovery,
        Ok(RecoveryBacklog {
            unstarted: 2,
            executing: 1,
            ..RecoveryBacklog::default()
        })
    );
    // Inspection recovered nothing: recovery itself still finds all three.
    kv::set_sqlite_test_time(&handle, 116);
    let recovered = retry_local_busy("recover", || kv::job_leases::recover(&handle, 64)).unwrap();
    assert_eq!((recovered.requeued, recovered.unknown), (2, 1));
    // Requeued claims are due again from their original ready time.
    let after = read(&handle, NOW, 8);
    assert_eq!(after.recovery, Ok(RecoveryBacklog::default()));
    assert_eq!(after.due.due_now, 2);
    assert_eq!(after.counts.outcome_unknown, 2);
}

#[test]
fn lease_index_beyond_the_bound_is_a_lower_bound() {
    let handle = store();
    kv::set_sqlite_test_time(&handle, 100);
    for id in ["a", "b", "c"] {
        queued(&handle, id, "pending", NOW, None);
        retry_local_busy("claim", || {
            kv::job_leases::claim(&handle, "jobs:pending:", "jobs:pending:~", "w", 12_000)
        })
        .unwrap()
        .expect("seeded job was not claimable");
    }
    let status = read(&handle, 112 * SECOND, 2);
    let report = status.report().unwrap();
    assert_eq!(report["complete"], false);
    assert_eq!(report["counts"]["claimed"]["quality"], "exact");
    assert_eq!(report["recovery"]["truncated"], true);
    assert_eq!(
        report["recovery"]["unstarted"],
        serde_json::json!({"value":2,"quality":"lower_bound"})
    );
    assert_eq!(
        report["recovery"]["executing"],
        serde_json::json!({"value":null,"quality":"unknown"})
    );
    assert_eq!(
        status.recovery,
        Ok(RecoveryBacklog {
            unstarted: 2,
            truncated: true,
            ..RecoveryBacklog::default()
        })
    );
    assert_eq!(
        lines(&status)[2],
        "Recovery:   at least 2 expired claims awaiting recovery \
         (2 unstarted, 0 will need reconciliation; more due entries not inspected)"
    );
}

#[test]
fn unreadable_records_make_every_count_a_lower_bound() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.db");
    let handle = kv::open_kv(path.to_str().unwrap()).unwrap();
    queued(&handle, "due", "pending", NOW - 3 * SECOND, None);
    // Records that do not decode as job maps.
    kv::kv_set(
        &handle,
        "jobs:data:text",
        &Value::String("text".into()),
        None,
    )
    .unwrap();
    record(&handle, "corrupt", "pending", vec![]);
    let raw = rusqlite::Connection::open(&path).unwrap();
    let changed = raw
        .execute(
            "UPDATE _kv SET value = '{' WHERE key = 'jobs:data:corrupt'",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    // Queued records without a usable eligibility time.
    record(&handle, "no-key", "pending", vec![]);
    let bad_key = Value::String("jobs:pending:50:soon:bad-key".into());
    record(
        &handle,
        "bad-key",
        "retrying",
        vec![("pending_key", bad_key)],
    );
    let key = Value::String(format!("jobs:pending:50:{NOW:020}:bad-time"));
    let time = Value::String("+5".into());
    record(
        &handle,
        "bad-time",
        "scheduled",
        vec![("pending_key", key), ("scheduled_at", time)],
    );
    // A due member whose lease is gone is stale; an undecodable lease is not.
    let member = |id: &str| format!("jobs:lease_due:{:020}:{id}:token", 1);
    for id in ["ghost", "broken"] {
        kv::kv_set(&handle, &member(id), &Value::String(id.into()), None).unwrap();
    }
    let lease = Value::String("not a lease".into());
    kv::kv_set(&handle, "jobs:lease:broken", &lease, None).unwrap();

    let status = read(&handle, NOW, 8);
    assert_eq!(
        status,
        JobStatusSnapshot {
            counts: JobStatusCounts {
                pending: 2,
                scheduled: 1,
                retrying: 1,
                unreadable: 2,
                total: 6,
                ..JobStatusCounts::default()
            },
            sampled_at_ns: NOW,
            due: DueWork {
                due_now: 1,
                oldest_wait_ns: Some(3 * SECOND),
                unclassified: 5,
            },
            recovery: Ok(RecoveryBacklog {
                unreadable: 1,
                ..RecoveryBacklog::default()
            }),
        }
    );
    assert_eq!(
        lines(&status),
        [
            "Due now:    at least 1 (5 job records could not be classified)",
            "Oldest due: at least 3s since eligible",
            "Recovery:   unknown (1 lease entry unreadable)",
        ]
    );
    let report = status.report().unwrap();
    for (field, value) in [("now", 1), ("oldest_wait_ms", 3000)] {
        assert_eq!(
            report["due"][field],
            serde_json::json!({"value":value,"quality":"lower_bound"})
        );
    }
    // Removing the due job leaves no known wait, but still no exact count.
    kv::kv_del(&handle, "jobs:data:due").unwrap();
    let status = read(&handle, NOW, 8);
    assert_eq!(
        lines(&status)[..2],
        [
            "Due now:    unknown (5 job records could not be classified)",
            "Oldest due: unknown",
        ]
    );
}

#[test]
fn undecodable_lease_of_a_claimed_job_is_counted_as_unreadable() {
    let handle = store();
    kv::set_sqlite_test_time(&handle, 100);
    queued(&handle, "claimed", "pending", NOW, None);
    retry_local_busy("claim", || {
        kv::job_leases::claim(&handle, "jobs:pending:", "jobs:pending:~", "w", 12_000)
    })
    .unwrap()
    .expect("seeded job was not claimable");
    // A pending manual retry still in backoff at the first sample.
    queued(&handle, "due", "pending", NOW - SECOND, Some(NOW - SECOND));
    // The job record is intact; only its lease no longer decodes.
    let lease = Value::String("not a lease".into());
    kv::kv_set(&handle, "jobs:lease:claimed", &lease, None).unwrap();
    let status = read(&handle, 112 * SECOND, 8);
    assert_eq!(
        status,
        JobStatusSnapshot {
            counts: JobStatusCounts {
                pending: 1,
                unreadable: 1,
                total: 2,
                ..JobStatusCounts::default()
            },
            sampled_at_ns: 112 * SECOND,
            due: DueWork {
                due_now: 0,
                oldest_wait_ns: None,
                unclassified: 1,
            },
            recovery: Ok(RecoveryBacklog {
                unreadable: 1,
                ..RecoveryBacklog::default()
            }),
        }
    );
    // A due job and an unreadable one: the wait is a lower bound to the ms.
    let status = read(&handle, NOW - SECOND + 250_000_000, 8);
    assert_eq!(
        lines(&status)[..2],
        [
            "Due now:    at least 1 (1 job record could not be classified)",
            "Oldest due: at least 250ms since eligible",
        ]
    );
}

#[test]
fn status_reads_the_committed_claim_while_a_writer_changes_its_lease() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.db");
    let handle = kv::open_kv(path.to_str().unwrap()).unwrap();
    queued(&handle, "claimed", "pending", NOW, None);
    retry_local_busy("claim", || {
        kv::job_leases::claim(&handle, "jobs:pending:", "jobs:pending:~", "w", 12_000)
    })
    .unwrap()
    .expect("seeded job was not claimable");
    // The previous status path used the lease writer, which needed BEGIN
    // IMMEDIATE. A reader can still see the committed pair during a write.
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        writer
            .execute("DELETE FROM _kv WHERE key='jobs:lease:claimed'", [])
            .unwrap(),
        1
    );
    let during = read(&handle, NOW, 8);
    assert_eq!(during.counts.claimed, 1);
    assert_eq!(during.counts.unreadable, 0);
    writer.execute_batch("COMMIT").unwrap();
    let after = read(&handle, NOW, 8);
    assert_eq!(after.counts.claimed, 0);
    assert_eq!(after.counts.outcome_unknown, 1);
}

#[test]
fn unreadable_lease_index_keeps_the_counts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.db");
    let handle = kv::open_kv(path.to_str().unwrap()).unwrap();
    queued(&handle, "due", "pending", NOW - 3 * SECOND, None);
    // A due entry whose value is not text fails the whole lease read, as it
    // fails recovery's own selection.
    let member = format!("jobs:lease_due:{:020}:blob:token", 1);
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute(
        "INSERT INTO _kv (key, value, type) VALUES (?1, x'00ff', 'string')",
        [&member],
    )
    .unwrap();
    let status = read(&handle, NOW, 8);
    assert_eq!(
        status,
        JobStatusSnapshot {
            counts: JobStatusCounts {
                pending: 1,
                total: 1,
                ..JobStatusCounts::default()
            },
            sampled_at_ns: NOW,
            due: DueWork {
                due_now: 1,
                oldest_wait_ns: Some(3 * SECOND),
                unclassified: 0,
            },
            recovery: Err("Runtime error: job state storage operation failed".into()),
        }
    );
    assert_eq!(
        lines(&status)[2],
        "Recovery:   unavailable (Runtime error: job state storage operation failed)"
    );
}

#[test]
fn waits_print_their_two_largest_units() {
    let mut status = read(&store(), NOW, 8);
    status.due.due_now = 1;
    for (wait, text) in [
        (0, "0ms"),
        (SECOND - 1, "999ms"),
        (59 * SECOND, "59s"),
        (125 * SECOND, "2m 5s"),
        (3_600 * SECOND, "1h 0m"),
        (3_725 * SECOND, "1h 2m"),
        ((4 * 86_400 + 3 * 3_600 + 7) * SECOND, "4d 3h"),
    ] {
        status.due.oldest_wait_ns = Some(wait);
        assert_eq!(
            lines(&status)[1],
            format!("Oldest due: {text} since eligible")
        );
    }
}
