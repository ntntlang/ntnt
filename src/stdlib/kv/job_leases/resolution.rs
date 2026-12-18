//! Settle the inspected attempt, never authorize another execution. All
//! evidence and related writes share the guarded job/batch transaction.
use super::*;
use sha2::{Digest, Sha256};

type Map = HashMap<String, Value>;
type DecisionResult<T> = std::result::Result<T, &'static str>;
const STALE: &str = "job changed or is not resolvable; inspect it again";
const CONFLICT: &str = "a different resolution already exists";
const STORAGE: &str = "resolution storage failure; check the receipt before retrying";

fn storage_error(error: IntentError) -> &'static str {
    if conditional::is_permission_error(&error) {
        "resolution storage permission denied"
    } else if conditional::is_contention_error(&error) {
        "resolution store busy; check the receipt before retrying"
    } else {
        STORAGE
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Decision {
    pub observation_id: String,
    pub outcome: String,
    pub actor: String,
    pub reason: String,
    pub evidence_ref: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Receipt {
    schema_version: u8,
    pub job_id: String,
    pub decision_id: String,
    pub resolved_at_ms: i64,
    prior_status: String,
    attempt_id: Option<String>,
    #[serde(flatten)]
    pub decision: Decision,
}

fn key(id: &str) -> String {
    format!("jobs:resolution:{id}")
}

pub(crate) fn attempt_id(job: &Map) -> Option<String> {
    text(job, "claim_token")
        .filter(|s| !s.is_empty())
        .map(|t| hex::encode(Sha256::digest(t.as_bytes())))
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id.len() <= 256
        && !id.chars().any(char::is_control)
        && !id.ends_with(":__type")
        && !id.starts_with("v1:")
}

// Bind even tokenless legacy observations to the exact encoded state. No
// time-dependent display fields, payload or ownership token cross the API.
pub(crate) fn observation(id: &str, primary: &Snapshot, data: &Map) -> Option<String> {
    if text(data, "id") != Some(id) || !valid_id(id) {
        return None;
    }
    match text(data, "status")? {
        "outcome_unknown" | "active" | "claimed" => (),
        "cancelled"
            if matches!(
                text(data, "execution_phase"),
                Some("executing" | "outcome_unknown")
            ) => {}
        _ => return None,
    }
    // The old split-counter protocol has no atomic membership proof. Never
    // guess whether an old cancellation already counted toward its batch.
    match data.get("batch_id") {
        None if !data.contains_key(batch::VERSION) => (),
        Some(Value::String(b)) if !b.is_empty() && batch::current(data) => (),
        _ => return None,
    }
    let mut hash = Sha256::new();
    hash.update(b"ntnt:job-observation:v1");
    hash.update([u8::from(primary.redis), u8::from(primary.kind.is_some())]);
    for field in [id, primary.kind.as_deref().unwrap_or(""), &primary.raw] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    Some(hex::encode(hash.finalize()))
}

fn decode(id: &str, s: &Snapshot) -> R<Receipt> {
    let r: Receipt = serde_json::from_value(value_to_json(&s.value())).map_err(err)?;
    if r.schema_version != 1 || r.job_id != id {
        return Err(err(()));
    }
    Ok(r)
}

pub(crate) fn lookup(handle: &Value, id: &str) -> DecisionResult<Receipt> {
    let key = key(id);
    let raw = match get_backend_type(handle).map_err(|_| STORAGE)? {
        KVBackend::SQLite => conditional::read(handle, &key),
        // GET distinguishes an invalid receipt from a missing one.
        KVBackend::Redis => conditional::redis_call(handle, |conn| Store::redis(conn).read(&key)),
    }
    .map_err(storage_error)?
    .ok_or("no retained resolution receipt")?;
    decode(id, &raw).map_err(|_| STORAGE)
}

// A successor may already own this reservation. Guard the observed value
// through commit, and require an actual deletion when the owner still matches.
fn release(store: &mut Store<'_>, id: &str, data: &Map) -> R<()> {
    let Some(value) = data.get("dedup_key") else {
        return Ok(());
    };
    let Value::String(key) = value else {
        return Err(err(()));
    };
    if !key.starts_with("jobs:unique:") || key.ends_with(":__type") {
        return Err(err(()));
    }
    let Some(raw) = store.read(key)? else {
        return Ok(());
    };
    let Value::String(owner) = raw.value() else {
        return Err(err(()));
    };
    if owner == id || owner.strip_prefix("v1:") == Some(id) {
        store.delete(key)?;
        if store.sql.is_some() && store.read(key)?.is_some() {
            return Err(err(()));
        }
    }
    Ok(())
}

pub(crate) fn resolve(
    handle: &Value,
    id: &str,
    decision: &Decision,
    history_ttl: Option<i64>,
    receipt_ttl: i64,
) -> DecisionResult<Receipt> {
    let receipt_key = key(id);
    let job_key = data_key(id);
    let mut uncertain = false;
    let decision_id = uuid::Uuid::new_v4().to_string();
    let result = guarded_write(
        handle,
        |store| {
            // Check receipts first: history can have expired or been cleared.
            // A duplicate must not extend either TTL or repeat settlement.
            store.fence = true;
            // SQLite's writer lock excludes other writers, not the passage
            // of time. Never combine a live primary with a marker that only
            // disappears at or after the primary's own expiry.
            if store.sql.is_some() {
                let now = store.now()?;
                store.expiry_clock.fixed = Some(now / 1000);
                store.now_ms = Some(now);
            }
            if let Some(raw) = store.read(&receipt_key)? {
                let prior = decode(id, &raw)?;
                return Ok(if prior.decision == *decision {
                    Ok(prior)
                } else {
                    Err(CONFLICT)
                });
            }
            let Some(primary) = store.read(&job_key)? else {
                return Ok(Err(STALE));
            };
            let Value::Map(old) = primary.value() else {
                return Ok(Err(STALE));
            };
            if observation(id, &primary, &old).as_deref() != Some(decision.observation_id.as_str())
                || store.read(&lease_key(id))?.is_some()
                || store.read(&auth_key(id))?.is_some()
                || store.read(&format!("jobs:active:{id}"))?.is_some()
            {
                return Ok(Err(STALE));
            }
            // Legacy positions need not end in the ID. The primary's status
            // fences any unreferenced stale positions in the claim path.
            if let Some(pending) = text(&old, "pending_key").filter(|k| is_pending_key(k)) {
                if store.read(pending)?.is_some() {
                    return Ok(Err(STALE));
                }
            }
            let now = store.now()?;
            let receipt = Receipt {
                schema_version: 1,
                job_id: id.into(),
                decision_id: decision_id.clone(),
                resolved_at_ms: now,
                prior_status: text(&old, "status").ok_or_else(|| err(()))?.into(),
                attempt_id: attempt_id(&old),
                decision: decision.clone(),
            };
            let mut next = old.clone();
            set_text(&mut next, "execution_phase", "resolved");
            set_text(&mut next, "_job_write_id", &decision_id);
            next.insert("resolved_at_ms".into(), Value::Int(now));
            match decision.outcome.as_str() {
                "success" => {
                    set_text(&mut next, "status", "completed");
                    set_text(
                        &mut next,
                        "completed_at",
                        &format!("{:020}", i128::from(now) * 1_000_000),
                    );
                }
                "non_success" => {
                    set_text(&mut next, "status", "resolved_non_success");
                    release(store, id, &old)?;
                }
                _ => return Err(err(())),
            }
            // From the first write onward all failures abort the transaction.
            batch::settle(store, &old, &next)?;
            let updated = store.snapshot(&Value::Map(next))?;
            let audit =
                store.snapshot(&json_to_value(serde_json::to_value(&receipt).map_err(err)?))?;
            store.put_with_ttl(&job_key, &updated, history_ttl)?;
            store.put_with_ttl(&receipt_key, &audit, Some(receipt_ttl))?;
            Ok(Ok(receipt))
        },
        &mut uncertain,
    );
    if uncertain {
        // Never replay the job or infer success from terminal history.
        if let Ok(saved) = lookup(handle, id) {
            return if saved.decision == *decision {
                Ok(saved)
            } else {
                Err(CONFLICT)
            };
        }
        return Err("resolution unconfirmed; check the receipt or repeat the identical decision");
    }
    result.map_err(storage_error)?
}
