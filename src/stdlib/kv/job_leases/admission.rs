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
        insert(store, &key, id, pending, next)?;
        if let Some((name, ttl)) = unique {
            // Write the proof last. Its lifetime is independent of the job history.
            let receipt = store.snapshot(&Value::String(format!("v1:{id}")))?;
            store.put_with_ttl(name, &receipt, Some(ttl))?;
        }
        Ok(Admission::Created)
    };
    let mut uncertain = false;
    let outcome = guarded_write(handle, decide, &mut uncertain);
    if uncertain {
        return confirm(handle, id, unique.map(|(name, _)| name));
    }
    match outcome? {
        Admission::Created => Ok(None),
        Admission::Duplicate(prior) => Ok(Some(prior)),
        Admission::Unconfirmed => Err(IntentError::runtime_error(format!(
            "prior job admission unconfirmed; inspect {} before retrying",
            unique.map_or("the reservation", |(key, _)| key)
        ))),
    }
}

fn insert(store: &mut Store<'_>, key: &str, id: &str, pending: &str, next: &Snapshot) -> R<()> {
    if store.read(key)?.is_some() || store.read(pending)?.is_some() || store.lease(id)?.is_some() {
        return Err(err(()));
    }
    store.put(key, next)?;
    store.put_ready(pending, id, next)
}

/// Publish a legacy member and its bare reservation together. A false result
/// is a definite guard rejection; the producer can check for a competing owner.
pub(crate) fn admit_legacy(
    handle: &Value,
    id: &str,
    pending: &str,
    next: &Snapshot,
    unique: Option<(&str, i64)>,
    uncertain: &mut bool,
) -> Result<bool> {
    if unique.is_some_and(|(_, ttl)| !(1..=i64::MAX / 2000).contains(&ttl)) {
        return Err(IntentError::runtime_error("invalid job uniqueness TTL"));
    }
    let plan = |store: &mut Store<'_>| -> R<bool> {
        store.prefetch(&job_keys(id, Some(pending)), false)?;
        if let Some((name, _)) = unique {
            if store.sql.is_some() {
                if store.read(name)?.is_some() {
                    return Ok(false);
                }
            } else {
                // The producer observed absence with ordinary KV waits. Recheck
                // in the commit itself, not another timed prefetch of this key.
                store.guards.push(name.to_owned());
                store.cache.insert(name.to_owned(), None);
            }
        }
        insert(store, &data_key(id), id, pending, next)?;
        if let Some((name, ttl)) = unique {
            if store.redis.is_some() {
                // Match the legacy SET ... EX: bare ID, no sidecar delete or
                // extra ACL requirement. The absence guard supplies NX.
                store.writes.cmd("SET").arg(name).arg(id).arg("EX").arg(ttl);
            } else {
                let owner = store.snapshot(&Value::String(id.to_owned()))?;
                store.put_with_ttl(name, &owner, Some(ttl))?;
            }
        }
        Ok(true)
    };
    let result = match get_backend_type(handle)? {
        KVBackend::Redis if unique.is_some() => conditional::redis_call(handle, |conn| {
            let mut store = Store::redis(conn);
            plan(&mut store)?;
            store.try_commit(uncertain)
        }),
        _ => guarded_write(handle, plan, uncertain),
    };
    if *uncertain {
        // A bare reservation is not an independent publication receipt.
        return confirm(handle, id, None).map(|_| true);
    }
    result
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
    let lease = store.lease(id)?;
    let proven = match (text(&old, "status"), lease) {
        (Some("pending" | "scheduled" | "retrying" | "failed"), None) => {
            let Some(ready) = text(&old, "pending_key") else {
                return Ok(Admission::Unconfirmed);
            };
            is_pending_key(ready)
                && ready.ends_with(&format!(":{id}"))
                && matches!(store.read(ready)?.map(|s| s.value()), Some(Value::String(v)) if v == id)
        }
        (Some(status), Some(lease)) => {
            matches!(
                (status, lease.phase.as_str()),
                ("claimed", "claimed") | ("active", "executing")
            ) && text(&old, "claim_token") == Some(lease.token.as_str())
                && text(&old, "worker_id") == Some(lease.owner.as_str())
                && lease.deadline_ms > store.now()?
                && store.authorized(id, &lease.token)?
        }
        _ => false,
    };
    Ok(if proven {
        Admission::Duplicate(owner)
    } else {
        Admission::Unconfirmed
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
    // Only an attempted publication with no read-only proof reaches here.
    // A prefetch error, a rejected write or a lost duplicate fence did not
    // create this candidate. Do not infer uncertainty from their errors.
    crate::stdlib::jobs::outcome::unconfirmed(id);
    Err(IntentError::runtime_error(format!(
        "job admission unconfirmed for {id}; inspect before retrying"
    )))
}
