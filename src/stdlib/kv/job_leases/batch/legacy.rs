//! Adding to a pre-upgrade batch must not require a compensating write
//! over the very connection that just failed. Keep its original counter
//! keys and bare owner IDs; do not convert old members or infer outcomes.
use super::*;

fn counter(row: &Snapshot) -> Option<i64> {
    let n = match row.value() {
        Value::Int(n) => n,
        // Redis counters may predate the typed envelope.
        Value::String(raw) if row.redis => raw.parse().ok()?,
        _ => return None,
    };
    (n >= 0).then_some(n)
}

// The caller has read the counter in this transaction. Do not replace
// its original expiry with a fresh window (or make it permanent).
fn increment(store: &mut Store<'_>, key: &str, old: i64) -> R<()> {
    let next = old.checked_add(1).ok_or_else(|| err(()))?;
    if let Some(db) = store.sql {
        if db
            .execute(
                "UPDATE _kv SET value=? WHERE key=? AND type='int'
                 AND (expires_at IS NULL OR expires_at>?)",
                params![next.to_string(), key, store.expiry_clock.now()],
            )
            .map_err(err)?
            != 1
        {
            return Err(err(()));
        }
    } else {
        let next = store.snapshot(&Value::Int(next))?;
        store
            .writes
            .cmd("SET")
            .arg(key)
            .arg(next.raw)
            .arg("KEEPTTL");
    }
    Ok(())
}

enum Reservation {
    Released,
    Existing(String),
    Unconfirmed,
}

// A split writer could reserve a name and then fail to publish. A bare
// ID cannot certify the job. Never release a live retry or unknown attempt.
fn reserved(
    store: &mut Store<'_>,
    id: &str,
    name: &str,
    row: &Snapshot,
    member: &Member,
) -> R<Reservation> {
    let Value::String(owner) = row.value() else {
        return Ok(Reservation::Unconfirmed);
    };
    if !uuid::Uuid::parse_str(&owner).is_ok_and(|v| v.to_string() == owner) {
        return Ok(Reservation::Unconfirmed);
    }
    let Some(Value::Map(job)) = store.read(&data_key(&owner))?.map(|s| s.value()) else {
        return Ok(Reservation::Unconfirmed);
    };
    let Value::Map(next) = member.primary.value() else {
        return Err(err(()));
    };
    if text(&job, "id") != Some(&owner)
        || text(&job, "batch_id") != Some(id)
        || text(&job, "dedup_key") != Some(name)
        || text(&job, "type") != text(&next, "type")
        || job.get("payload").map(value_to_json) != next.get("payload").map(value_to_json)
        || job.contains_key(VERSION)
    {
        return Ok(Reservation::Unconfirmed);
    }
    match text(&job, "status") {
        // As in history cleanup, an old force-cancel may hide execution.
        Some("cancelled")
            if job
                .get("execution_phase")
                .is_some_and(|phase| !matches!(phase, Value::String(s) if s == "claimed")) =>
        {
            Ok(Reservation::Unconfirmed)
        }
        Some("cancelled" | "dead" | "expired") if store.lease(&owner)?.is_none() => {
            Ok(Reservation::Released)
        }
        Some("completed" | "outcome_unknown") => Ok(Reservation::Existing(owner)),
        _ if admission::runnable_or_owned(store, &owner, &job)? => Ok(Reservation::Existing(owner)),
        _ => Ok(Reservation::Unconfirmed),
    }
}

pub(crate) fn add_legacy(handle: &Value, id: &str, member: &Member) -> Result<Option<String>> {
    let key = format!("jobs:batch:{id}");
    let closed = format!("{key}:closed");
    let pending = format!("{key}:counter:pending");
    let total = format!("{key}:counter:total");
    let mut keys = member.keys();
    for k in [&key, &closed, &pending, &total] {
        keys.extend([k.clone(), format!("{k}:__type")]);
    }
    let mut uncertain = false;
    let result = guarded_write(
        handle,
        |store| {
            store.prefetch(&keys, false)?;
            let Some(Value::Map(meta)) = store.read(&key)?.map(|s| s.value()) else {
                return Ok(Err("batch not found".to_owned()));
            };
            if meta.contains_key(VERSION) || text(&meta, "id") != Some(id) {
                return Ok(Err("batch identity or format changed".to_owned()));
            }
            if !matches!(text(&meta, "status"), Some("sealed" | "sealing"))
                || !matches!(
                    store.read(&closed)?.map(|s| s.value()),
                    None | Some(Value::Bool(false))
                )
            {
                return Ok(Err("batch is complete or closing".to_owned()));
            }
            // The last finisher decrements pending before setting closed. Never
            // reopen that gap, or reconstruct membership from stale metadata.
            let Some(row) = store.read(&pending)? else {
                return Ok(Err(format!("missing counter {pending}")));
            };
            let Some(outstanding) = counter(&row) else {
                return Ok(Err(format!("invalid counter {pending}")));
            };
            if outstanding == 0 {
                return Ok(Err("batch is closing".to_owned()));
            }
            if let Some((name, ttl)) = &member.unique {
                if !(1..=i64::MAX / 2000).contains(ttl) {
                    return Err(err(()));
                }
                if let Some(row) = store.read(name)? {
                    match reserved(store, id, name, &row, member)? {
                        Reservation::Released => (),
                        Reservation::Existing(prior) => {
                            store.fence = true;
                            return Ok(Ok(Some(prior)));
                        }
                        Reservation::Unconfirmed => {
                            let owner = uuid::Uuid::parse_str(&row.raw)
                                .ok()
                                .filter(|uuid| uuid.to_string() == row.raw)
                                .map(|uuid| format!(", owner {uuid}"))
                                .unwrap_or_default();
                            return Ok(Err(format!(
                                "prior batch admission unconfirmed for {name}{owner}"
                            )));
                        }
                    }
                }
            }
            let prior_total = store.read(&total)?;
            // Batches sealed before counter:total existed use metadata.
            let Some(admitted) = (match &prior_total {
                Some(row) => counter(row),
                None => count(&meta, "total").ok(),
            }) else {
                return Ok(Err(format!("invalid counter {total}")));
            };
            if outstanding > admitted {
                return Ok(Err(format!("inconsistent counters {pending} and {total}")));
            }
            increment(store, &pending, outstanding)?;
            if prior_total.is_some() {
                increment(store, &total, admitted)?;
            } else {
                let next =
                    store.snapshot(&Value::Int(admitted.checked_add(1).ok_or_else(|| err(()))?))?;
                store.put_with_ttl(&total, &next, Some(30 * 86400))?;
            }
            member.publish_job(store)?;
            if let Some((name, ttl)) = &member.unique {
                let receipt = store.snapshot(&Value::String(member.id.clone()))?;
                store.put_with_ttl(name, &receipt, Some(*ttl))?;
            }
            Ok(Ok(None))
        },
        &mut uncertain,
    );
    if uncertain {
        return admission::confirm(handle, &member.id, None);
    }
    result?.map_err(|why| IntentError::runtime_error(format!("{why}: {id}")))
}

#[test]
fn sqlite_legacy_increment_rechecks_the_counter_expiry() {
    let kv = SQLiteKV::new(":memory:").unwrap();
    kv.conn
        .execute("INSERT INTO _kv VALUES ('pending','1','int',10)", [])
        .unwrap();
    let mut store = Store::sql(&kv.conn, ExpiryClock { fixed: Some(9) });
    let row = store.read("pending").unwrap().unwrap();
    let old = counter(&row).unwrap();
    store.expiry_clock.fixed = Some(10);
    assert!(increment(&mut store, "pending", old).is_err());
    store.expiry_clock.fixed = Some(9);
    assert_eq!(store.read("pending").unwrap(), Some(row));
}
