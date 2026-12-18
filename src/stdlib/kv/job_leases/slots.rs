//! Per-type concurrency slots owned by execution leases. A slot counts only
//! while the attempt that took it still holds an unexpired lease with the
//! same token: lease renewal keeps a long job's slot, and lease loss (a
//! crash, a partition, recovery) frees it. No slot has a TTL that another
//! attempt could refresh, and no attempt can free a slot it does not own.
use super::*;

/// The result of asking for a slot.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    /// This attempt holds a slot.
    Acquired,
    /// Live leases hold every slot; carries how many.
    Full(usize),
    /// This attempt no longer owns a live executing lease, so it may not
    /// take or keep a slot.
    Lost,
}

/// Every attempt holding a slot of one job type. Job type names cannot
/// contain `:`, so this never names an older release's
/// `jobs:concurrency:<type>` counter, which is neither read nor written.
fn slots_key(job_type: &str) -> String {
    format!("jobs:concurrency:{job_type}:slots")
}

/// Claim token -> job ID for each recorded holder.
fn holders(store: &mut Store<'_>, key: &str) -> R<HashMap<String, String>> {
    let Some(record) = store.read(key)? else {
        return Ok(HashMap::new());
    };
    let Value::Map(record) = record.value() else {
        return Err(err(()));
    };
    record
        .into_iter()
        .map(|(token, id)| match id {
            Value::String(id) => Ok((token, id)),
            _ => Err(err(())),
        })
        .collect()
}

fn save(store: &mut Store<'_>, key: &str, holders: HashMap<String, String>) -> R<()> {
    if holders.is_empty() {
        return store.delete(key);
    }
    let record = Value::Map(
        holders
            .into_iter()
            .map(|(token, id)| (token, Value::String(id)))
            .collect(),
    );
    let snapshot = store.snapshot(&record)?;
    store.put(key, &snapshot)
}

/// Take one of `limit` slots of `job_type` for the executing attempt `token`
/// of job `id`. Holders whose lease has ended are removed in the same
/// transaction. A refused attempt changes nothing that belongs to a live
/// holder.
pub(crate) fn acquire_slot(
    handle: &Value,
    job_type: &str,
    id: &str,
    token: &str,
    limit: usize,
) -> Result<Slot> {
    let key = slots_key(job_type);
    transaction(handle, |store| acquire(store, &key, id, token, limit))
}

fn acquire(store: &mut Store<'_>, key: &str, id: &str, token: &str, limit: usize) -> R<Slot> {
    // One round trip for this attempt's lease and authorization and the slot
    // record, then the server time sampled after them. Every value read is a
    // Redis commit guard: a renewal, recovery or competing acquisition that
    // commits first makes this transaction retry against the new state.
    let own = lease_key(id);
    store.prefetch(
        &[
            own.clone(),
            format!("{own}:__type"),
            auth_key(id),
            key.to_owned(),
            format!("{key}:__type"),
        ],
        true,
    )?;
    let now = store.now()?;
    let owned = store.lease(id)?.is_some_and(|lease| {
        lease.token == token && lease.phase == "executing" && lease.deadline_ms > now
    });
    if !owned || !store.authorized(id, token)? {
        return Ok(Slot::Lost);
    }
    let mut holders = holders(store, key)?;
    if holders.get(token).is_some_and(|holder| holder == id) {
        return Ok(Slot::Acquired);
    }
    let leases: Vec<String> = holders
        .values()
        .flat_map(|holder| {
            let lease = lease_key(holder);
            [format!("{lease}:__type"), lease]
        })
        .collect();
    store.prefetch(&leases, false)?;
    let mut live = 0;
    let mut ended = Vec::new();
    for (holder_token, holder) in &holders {
        // Only renewal moves a deadline, and only before it passes. A new
        // attempt gets a new token. So a holder found ended here stays ended.
        if store
            .lease(holder)?
            .is_some_and(|lease| &lease.token == holder_token && lease.deadline_ms > now)
        {
            live += 1;
        } else {
            ended.push(holder_token.clone());
        }
    }
    for holder_token in &ended {
        holders.remove(holder_token);
    }
    if live >= limit {
        if !ended.is_empty() {
            save(store, key, holders)?;
        }
        return Ok(Slot::Full(live));
    }
    holders.insert(token.to_owned(), id.to_owned());
    save(store, key, holders)?;
    Ok(Slot::Acquired)
}

/// Free the slot held by attempt `token` of job `id`, if it still holds one.
/// No lease is required: an attempt that has finished may always drop its
/// own entry, and it can never remove another attempt's.
pub(crate) fn release_slot(handle: &Value, job_type: &str, id: &str, token: &str) -> Result<bool> {
    let key = slots_key(job_type);
    transaction(handle, |store| {
        let mut holders = holders(store, &key)?;
        if holders.get(token).is_none_or(|holder| holder != id) {
            return Ok(false);
        }
        holders.remove(token);
        save(store, &key, holders)?;
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::REDIS_MS;
    use super::*;
    use crate::system_fixture::HANG_GUARD;
    use std::sync::Barrier;

    const TYPE: &str = "Limited";

    /// The time every transaction of a case sees on one handle: SQLite fixes
    /// whole seconds on the handle; Redis fixes only the sampled transaction
    /// time, set a hang guard ahead of the server so that real PXAT
    /// authorization keys outlive the case.
    #[derive(Clone, Copy)]
    struct Clock {
        base: i64,
        redis: bool,
    }
    impl Clock {
        fn sqlite() -> Self {
            Self {
                base: 100_000,
                redis: false,
            }
        }
        fn redis(handle: &Value) -> Self {
            let now = transaction(handle, |store| store.now()).unwrap();
            Self {
                base: now + HANG_GUARD.as_millis() as i64,
                redis: true,
            }
        }
        fn at<T>(self, handle: &Value, offset: i64, run: impl FnOnce() -> T) -> T {
            let now = self.base + offset;
            if self.redis {
                REDIS_MS.sync_scope(now, run)
            } else {
                assert_eq!(now % 1000, 0, "SQLite test time is in whole seconds");
                set_sqlite_test_time(handle, now / 1000);
                run()
            }
        }
    }

    /// Retry only labelled contention: another connection's SQLite writer
    /// or the TTL sweeper holding the store for a moment.
    fn settled<T>(mut operation: impl FnMut() -> Result<T>) -> T {
        let limit = std::time::Instant::now() + HANG_GUARD;
        loop {
            match operation() {
                Err(error)
                    if conditional::is_contention_error(&error)
                        && std::time::Instant::now() < limit =>
                {
                    std::thread::yield_now()
                }
                result => return result.unwrap(),
            }
        }
    }

    /// A job claimed and authorized to execute, as a worker leaves it before
    /// asking for a slot.
    fn executing(handle: &Value, clock: Clock, at: i64, lease_ms: i64) -> Claim {
        let id = uuid::Uuid::new_v4().to_string();
        let pending = format!("jobs:pending:05:0000000000:{id}");
        let data = Value::Map(HashMap::from([
            ("id".into(), Value::String(id.clone())),
            ("status".into(), Value::String("pending".into())),
            ("pending_key".into(), Value::String(pending.clone())),
        ]));
        kv_set(handle, &data_key(&id), &data, None).unwrap();
        kv_set(handle, &pending, &Value::String(id.clone()), None).unwrap();
        let taken = settled(|| {
            clock.at(handle, at, || {
                claim(handle, &pending, &pending, "worker", lease_ms)
            })
        })
        .expect("the job was not claimable");
        assert_eq!(taken.id, id);
        let mut active = taken.data.clone();
        set_text(&mut active, "status", "active");
        set_text(&mut active, "execution_phase", "executing");
        let next = Snapshot::prepare(handle, &Value::Map(active)).unwrap();
        assert!(clock
            .at(handle, at, || conditional::write(
                handle,
                &data_key(&id),
                Some(&taken.snapshot),
                &next,
                None,
                &id,
                &[],
                None,
                true,
            ))
            .unwrap());
        assert_eq!(
            settled(|| get(handle, &id)).unwrap().phase,
            "executing",
            "activation did not authorize execution"
        );
        taken
    }

    fn take(handle: &Value, clock: Clock, at: i64, job: &Claim, limit: usize) -> Slot {
        settled(|| {
            clock.at(handle, at, || {
                acquire_slot(handle, TYPE, &job.id, &job.token, limit)
            })
        })
    }

    fn release(handle: &Value, job: &Claim) -> bool {
        settled(|| release_slot(handle, TYPE, &job.id, &job.token))
    }

    fn recorded(handle: &Value) -> HashMap<String, String> {
        settled(|| transaction(handle, |store| holders(store, &slots_key(TYPE))))
    }

    fn holding(jobs: &[&Claim]) -> HashMap<String, String> {
        jobs.iter()
            .map(|job| (job.token.clone(), job.id.clone()))
            .collect()
    }

    fn status(handle: &Value, id: &str) -> Option<String> {
        match kv_get(handle, &data_key(id)).unwrap() {
            Value::Map(data) => text(&data, "status").map(str::to_owned),
            _ => None,
        }
    }

    fn slot_contract(handle: &Value, clock: Clock) {
        // A count left by an older release (crashed owners included) is
        // ignored and left alone.
        let legacy = format!("jobs:concurrency:{TYPE}");
        kv_set(handle, &legacy, &Value::Int(5), None).unwrap();
        let owner = executing(handle, clock, 0, 60_000);
        assert_eq!(take(handle, clock, 0, &owner, 1), Slot::Acquired);
        assert_eq!(
            take(handle, clock, 0, &owner, 1),
            Slot::Acquired,
            "asking again must not take a second slot"
        );
        assert_eq!(recorded(handle), holding(&[&owner]));

        let rival = executing(handle, clock, 0, 600_000);
        let newcomer = executing(handle, clock, 0, 600_000);
        let record = conditional::read(handle, &slots_key(TYPE)).unwrap();
        let lease = settled(|| get(handle, &owner.id)).unwrap();
        assert_eq!(take(handle, clock, 1_000, &rival, 1), Slot::Full(1));
        // A refused attempt writes nothing and extends nobody's lease.
        assert_eq!(conditional::read(handle, &slots_key(TYPE)).unwrap(), record);
        let unchanged = settled(|| get(handle, &owner.id)).unwrap();
        assert_eq!(
            (unchanged.token, unchanged.deadline_ms),
            (lease.token, lease.deadline_ms)
        );
        assert_eq!(kv_ttl(handle, &slots_key(TYPE)).unwrap(), None);

        // Renewal keeps a long job's slot past its first deadline.
        assert!(settled(|| clock.at(handle, 50_000, || renew(
            handle,
            &owner.id,
            &owner.token,
            60_000
        ))));
        assert_eq!(take(handle, clock, 60_000, &rival, 1), Slot::Full(1));
        assert_eq!(take(handle, clock, 109_000, &rival, 1), Slot::Full(1));

        // Once the lease is lost the slot is free, even before recovery.
        assert_eq!(take(handle, clock, 110_000, &rival, 1), Slot::Acquired);
        assert_eq!(recorded(handle), holding(&[&rival]));
        let counts = settled(|| clock.at(handle, 110_000, || recover(handle, 10)));
        assert_eq!((counts.requeued, counts.unknown), (0, 1));
        assert_eq!(
            status(handle, &owner.id).as_deref(),
            Some("outcome_unknown")
        );
        let ready = text(&owner.data, "pending_key").unwrap();
        assert!(
            matches!(kv_get(handle, ready).unwrap(), Value::Unit),
            "an ambiguous attempt must not be queued again"
        );

        // The stale owner can neither take its slot back nor free the
        // slot that replaced it.
        assert_eq!(take(handle, clock, 110_000, &owner, 1), Slot::Lost);
        assert!(!release(handle, &owner));
        assert_eq!(recorded(handle), holding(&[&rival]));
        assert_eq!(take(handle, clock, 110_000, &newcomer, 1), Slot::Full(1));

        assert!(release(handle, &rival));
        assert!(!release(handle, &rival), "a slot is freed only once");
        assert!(matches!(
            kv_get(handle, &slots_key(TYPE)).unwrap(),
            Value::Unit
        ));
        assert_eq!(take(handle, clock, 110_000, &newcomer, 1), Slot::Acquired);
        assert_eq!(recorded(handle), holding(&[&newcomer]));

        // Fencing an execution frees its slot without declaring it cancelled.
        let current = conditional::read(handle, &data_key(&newcomer.id))
            .unwrap()
            .unwrap();
        let Value::Map(mut cancelled) = current.value() else {
            panic!("missing job record")
        };
        let mut revoke = |state| {
            set_text(&mut cancelled, "status", state);
            let next = Snapshot::prepare(handle, &Value::Map(cancelled.clone())).unwrap();
            clock
                .at(handle, 110_000, || {
                    conditional::write(
                        handle,
                        &data_key(&newcomer.id),
                        Some(&current),
                        &next,
                        None,
                        &newcomer.id,
                        &[],
                        None,
                        false,
                    )
                })
                .unwrap()
        };
        assert!(!revoke("cancelled"), "execution cannot be settled by force");
        assert!(revoke("outcome_unknown"));
        let last = executing(handle, clock, 110_000, 600_000);
        assert_eq!(take(handle, clock, 110_000, &last, 1), Slot::Acquired);
        assert_eq!(recorded(handle), holding(&[&last]));
        assert!(matches!(kv_get(handle, &legacy).unwrap(), Value::Int(5)));
    }

    /// Eight attempts ask for three slots at once, each on its own connection.
    fn contention(url: &str, clock: impl Fn(&Value) -> Clock) {
        let handle = open_kv(url).unwrap();
        let clock = clock(&handle);
        let jobs: Vec<Claim> = (0..8)
            .map(|_| executing(&handle, clock, 0, 600_000))
            .collect();
        let barrier = Arc::new(Barrier::new(jobs.len()));
        let threads: Vec<_> = jobs
            .iter()
            .map(|job| {
                let (url, id, token) = (url.to_owned(), job.id.clone(), job.token.clone());
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let handle = open_kv(&url).unwrap();
                    barrier.wait();
                    settled(|| {
                        clock.at(&handle, 1_000, || {
                            acquire_slot(&handle, TYPE, &id, &token, 3)
                        })
                    })
                })
            })
            .collect();
        let results: Vec<Slot> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let winners: Vec<&Claim> = jobs
            .iter()
            .zip(&results)
            .filter(|(_, result)| **result == Slot::Acquired)
            .map(|(job, _)| job)
            .collect();
        assert_eq!(winners.len(), 3, "{results:?}");
        assert!(
            results
                .iter()
                .all(|result| matches!(result, Slot::Acquired | Slot::Full(3))),
            "{results:?}"
        );
        assert_eq!(recorded(&handle), holding(&winners));
    }

    #[test]
    fn sqlite_slots_follow_their_owners_leases() {
        slot_contract(&open_kv("sqlite::memory:").unwrap(), Clock::sqlite());
    }

    #[test]
    fn sqlite_slot_limit_holds_under_contention() {
        let dir = tempfile::tempdir().unwrap();
        contention(dir.path().join("slots.db").to_str().unwrap(), |_| {
            Clock::sqlite()
        });
    }

    #[test]
    fn sqlite_unreadable_slot_record_refuses_every_attempt() {
        let handle = open_kv("sqlite::memory:").unwrap();
        let clock = Clock::sqlite();
        let job = executing(&handle, clock, 0, 60_000);
        let key = slots_key(TYPE);
        kv_set(&handle, &key, &Value::String("corrupt".into()), None).unwrap();
        let error = clock
            .at(&handle, 0, || {
                acquire_slot(&handle, TYPE, &job.id, &job.token, 1)
            })
            .unwrap_err();
        assert!(!conditional::is_contention_error(&error));
        assert!(matches!(kv_get(&handle, &key).unwrap(), Value::String(s) if s == "corrupt"));
    }

    fn redis_fixture() -> (String, Value) {
        // A disposable database, flushed by each of these serial cases.
        let url = std::env::var("NTNT_RETENTION_TEST_REDIS").unwrap();
        let handle = open_kv(&url).unwrap();
        conditional::redis_call(&handle, |conn| redis::cmd("FLUSHDB").query::<()>(conn)).unwrap();
        (url, handle)
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_slots_follow_their_owners_leases() {
        let (_, handle) = redis_fixture();
        slot_contract(&handle, Clock::redis(&handle));
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_slot_limit_holds_under_contention() {
        let (url, _) = redis_fixture();
        contention(&url, Clock::redis);
    }

    /// An ended holder's slot is taken through another connection between
    /// this attempt's reads and its commit. The commit guard must refuse the
    /// stale plan, which would have replaced the new holder's entry, and the
    /// retry must count that holder.
    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS"]
    fn redis_acquisition_retries_when_its_slot_record_changes() {
        let (url, handle) = redis_fixture();
        let clock = Clock::redis(&handle);
        let other = open_kv(&url).unwrap();
        let ended = executing(&handle, clock, 0, 10_000);
        assert_eq!(take(&handle, clock, 0, &ended, 1), Slot::Acquired);
        let late = executing(&handle, clock, 0, 600_000);
        let winner = executing(&handle, clock, 0, 600_000);
        let key = slots_key(TYPE);
        let conflicts = conditional::redis_transaction_conflicts();
        let mut attempts = 0;
        let outcome = clock
            .at(&handle, 10_000, || {
                transaction(&handle, |store| {
                    attempts += 1;
                    let planned = acquire(store, &key, &late.id, &late.token, 1)?;
                    if attempts == 1 {
                        assert_eq!(planned, Slot::Acquired);
                        let taken = Value::Map(HashMap::from([(
                            winner.token.clone(),
                            Value::String(winner.id.clone()),
                        )]));
                        kv_set(&other, &key, &taken, None).map_err(err)?;
                    }
                    Ok(planned)
                })
            })
            .unwrap();
        assert_eq!(attempts, 2, "a stale plan was committed");
        assert!(conditional::redis_transaction_conflicts() > conflicts);
        assert_eq!(outcome, Slot::Full(1));
        assert_eq!(recorded(&handle), holding(&[&winner]));
    }
}
