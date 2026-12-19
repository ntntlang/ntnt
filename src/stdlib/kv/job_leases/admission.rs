//! Producer transactions use the same guarded store as claims, but never
//! hold the worker transaction gate while a producer waits for Redis.
use super::*;

enum Admission {
    Created,
    Duplicate(String),
    Unconfirmed,
}

/// Return the prior job ID on deduplication. The candidate ID is generated
/// once by the caller and remains the primary identity across claim/retry.
pub(crate) fn admit(
    handle: &Value,
    id: &str,
    pending: &str,
    next: &Snapshot,
    unique: Option<(&str, i64)>,
) -> Result<Option<String>> {
    // Redis scales EX to milliseconds and adds server time. Leave room for
    // that addition: a script error after its first write cannot roll back.
    if unique.is_some_and(|(_, ttl)| !(1..=i64::MAX / 2000).contains(&ttl)) {
        return Err(IntentError::runtime_error("invalid job uniqueness TTL"));
    }
    let key = data_key(id);
    let decide = |store: &mut Store<'_>| -> R<Admission> {
        let mut keys = job_keys(id, Some(pending));
        if let Some((name, _)) = unique {
            keys.extend([name.to_owned(), format!("{name}:__type")]);
        }
        store.prefetch(&keys, false)?;
        if let Some((name, _)) = unique {
            if let Some(reservation) = store.read(name)? {
                // A read-only result still needs the Redis guards checked.
                store.fence = true;
                return duplicate(store, reservation.value(), name, next);
            }
        }
        if store.read(&key)?.is_some()
            || store.read(pending)?.is_some()
            || store.lease(id)?.is_some()
        {
            return Err(err(()));
        }
        store.put(&key, next)?;
        store.put_ready(pending, id, next)?;
        if let Some((name, ttl)) = unique {
            // Write the proof last. Its lifetime is independent of the job history.
            let receipt = store.snapshot(&Value::String(format!("v1:{id}")))?;
            store.put_with_ttl(name, &receipt, Some(ttl))?;
        }
        Ok(Admission::Created)
    };
    let outcome = match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let db = get_sqlite_kv(handle)?;
            let mut db = db.lock().map_err(conditional::error)?;
            let clock = db.clock;
            let tx = db
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(conditional::error)?;
            let outcome = decide(&mut Store::sql(&tx, clock)).map_err(conditional::error)?;
            tx.commit().map_err(conditional::error)?;
            outcome
        }
        KVBackend::Redis => {
            let mut uncertain = false;
            let result = conditional::redis_call(handle, |conn| {
                let mut store = Store::redis(conn);
                let decision = decide(&mut store)?;
                if let Err(error) = store.commit() {
                    uncertain = matches!(decision, Admission::Created)
                        && matches!(
                            error.kind(),
                            redis::ErrorKind::IoError | redis::ErrorKind::ParseError
                        );
                    return Err(error);
                }
                Ok(decision)
            });
            if uncertain {
                return confirm(handle, id, unique.map(|(name, _)| name));
            }
            result?
        }
    };
    match outcome {
        Admission::Created => Ok(None),
        Admission::Duplicate(prior) => Ok(Some(prior)),
        Admission::Unconfirmed => Err(IntentError::runtime_error(format!(
            "prior job admission unconfirmed; inspect {} before retrying",
            unique.map_or("the reservation", |(key, _)| key)
        ))),
    }
}

fn duplicate(store: &mut Store<'_>, value: Value, key: &str, next: &Snapshot) -> R<Admission> {
    let Value::String(owner) = value else {
        return Ok(Admission::Unconfirmed);
    };
    let id = owner.strip_prefix("v1:").unwrap_or(&owner);
    if !uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id) {
        return Ok(Admission::Unconfirmed);
    }
    if owner.starts_with("v1:") {
        return Ok(Admission::Duplicate(id.into()));
    }

    // A pre-upgrade reservation may precede a failed insert. Require an
    // independently runnable or owned job, not just a plausible status.
    let Some(Value::Map(old)) = store.read(&data_key(id))?.map(|s| s.value()) else {
        return Ok(Admission::Unconfirmed);
    };
    let Value::Map(new) = next.value() else {
        return Err(err(()));
    };
    if text(&old, "id") != Some(id)
        || text(&old, "dedup_key") != Some(key)
        || text(&old, "type") != text(&new, "type")
        || old.contains_key("batch_id")
        || old.get("payload").map(value_to_json) != new.get("payload").map(value_to_json)
    {
        return Ok(Admission::Unconfirmed);
    }
    Ok(if runnable_or_owned(store, id, &old)? {
        Admission::Duplicate(owner)
    } else {
        Admission::Unconfirmed
    })
}

pub(super) fn runnable_or_owned(
    store: &mut Store<'_>,
    id: &str,
    old: &HashMap<String, Value>,
) -> R<bool> {
    let lease = store.lease(id)?;
    Ok(match (text(old, "status"), lease) {
        (Some("pending" | "scheduled" | "retrying" | "failed"), None) => {
            let Some(ready) = text(old, "pending_key") else {
                return Ok(false);
            };
            is_pending_key(ready)
                && ready.ends_with(&format!(":{id}"))
                && matches!(store.read(ready)?.map(|s| s.value()), Some(Value::String(v)) if v == id)
        }
        (Some(status), Some(lease)) => {
            matches!(
                (status, lease.phase.as_str()),
                ("claimed", "claimed") | ("active", "executing")
            ) && text(old, "claim_token") == Some(lease.token.as_str())
                && text(old, "worker_id") == Some(lease.owner.as_str())
                && lease.deadline_ms > store.now()?
                && store.authorized(id, &lease.token)?
        }
        _ => false,
    })
}

/// A lost reply is never permission to rerun the create. An immediate claim
/// may have changed the primary, or a successor may own the unique key.
pub(super) fn confirm(
    handle: &Value,
    id: &str,
    reservation: Option<&str>,
) -> Result<Option<String>> {
    // No usable connection or unreadable evidence also means unconfirmed.
    let read = |key: &str| {
        conditional::read(handle, key)
            .ok()
            .flatten()
            .map(|s| s.value())
    };
    if matches!(read(&data_key(id)), Some(Value::Map(ref m)) if text(m, "id") == Some(id))
        || reservation
            .is_some_and(|k| matches!(read(k), Some(Value::String(s)) if s == format!("v1:{id}")))
    {
        return Ok(None);
    }
    Err(IntentError::runtime_error(format!(
        "job admission unconfirmed for {id}; inspect before retrying"
    )))
}
