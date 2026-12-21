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
                return Ok(duplicate(reservation.value()));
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
    let call = StoreCall::begin();
    let outcome = guarded_write(handle, decide, &mut uncertain);
    if uncertain {
        return confirm(handle, id, unique.map(|(name, _)| name), call);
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

fn duplicate(value: Value) -> Admission {
    if let Value::String(owner) = value {
        if let Some(id) = owner.strip_prefix("v1:") {
            if uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id) {
                return Admission::Duplicate(id.into());
            }
        }
    }
    Admission::Unconfirmed
}

/// A lost reply is never permission to rerun the create. An immediate claim
/// may have changed the primary, or a successor may own the unique key.
pub(super) fn confirm(
    handle: &Value,
    id: &str,
    reservation: Option<&str>,
    call: StoreCall,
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
        call.discard_timeout();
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
