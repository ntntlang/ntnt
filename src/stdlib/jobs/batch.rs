//! Turn the open buffer into immutable admission candidates before doing I/O.
use super::*;
use kv::job_leases::batch::{self as store, Member};

pub(super) fn view(meta: &mut HashMap<String, Value>) -> bool {
    if !store::current(meta) {
        return false;
    }
    meta.entry("resolved_non_success".into())
        .or_insert(Value::Int(0));
    meta.retain(|k, _| !k.starts_with('_'));
    true
}

fn prepare(
    h: &Value,
    batch: &str,
    def: &JobDefinition,
    payload: Value,
    when: &str,
) -> Result<Member> {
    let (priority, key, ttl) = job_options(def, &def.name, &payload, Some(batch))?;
    if ttl.is_some_and(|n| n > i64::MAX / 2000) {
        return Err(IntentError::runtime_error("invalid job uniqueness TTL"));
    }
    if !matches!(payload, Value::Map(_)) || !valid_unique_payload(&payload) {
        return Err(IntentError::type_error(
            "tracked batch payload must be a JSON map",
        ));
    }
    let id = Uuid::new_v4().to_string();
    let (mut data, pending) = ready_record(
        def,
        &def.name,
        &id,
        payload,
        priority,
        when,
        None,
        Some(batch),
        key.as_deref(),
    );
    data.insert(store::VERSION.into(), Value::Bool(true));
    let write = history::Prepared::new(h, &format!("jobs:data:{id}"), None, data)?;
    // The job map and Redis envelope consume additional JSON nesting.
    // A decodable payload alone does not prove the job can be claimed.
    if !matches!(write.next.value(), Value::Map(_)) {
        return Err(IntentError::type_error(
            "tracked batch member exceeds the store's JSON nesting limit",
        ));
    }
    Ok(Member {
        id,
        pending,
        primary: write.next,
        unique: key.zip(ttl),
    })
}

fn announced(member: &Member) {
    if let Value::Map(data) = member.primary.value() {
        emit_job_event(
            "job.enqueued",
            &[
                ("job_id", Value::String(member.id.clone())),
                ("type", data["type"].clone()),
                ("queue", data["queue"].clone()),
            ],
        );
    }
}

pub(super) fn add(h: &Value, id: &str, def: &JobDefinition, payload: Value) -> Result<String> {
    if JOB_RUNTIME
        .test_queue
        .lock()
        .map_err(|_| IntentError::runtime_error("job test queue poisoned"))?
        .is_some()
    {
        return Err(IntentError::runtime_error(
            "cannot add to a durable batch in job capture mode",
        ));
    }
    let member = prepare(h, id, def, payload, &timestamp_key())?;
    if member.bytes() > store::MAX_BYTES {
        return Err(too_large());
    }
    if let Some(existing) = store::add(h, id, &member)? {
        return Ok(existing);
    }
    announced(&member);
    Ok(member.id)
}

// Older batches have a bare reservation and separately updated counters.
// Reconnecting must not turn a failed lookup into evidence of absence.
pub(super) fn legacy_owner(h: &Value, batch: &str, key: &str) -> Result<Option<String>> {
    let unknown = || {
        IntentError::runtime_error(format!(
            "batch '{batch}' prior job admission unconfirmed; inspect before retrying"
        ))
    };
    let id = match kv::kv_get(h, key)? {
        Value::Unit => return Ok(None),
        Value::String(id) => id,
        _ => return Err(unknown()),
    };
    let Value::Map(data) = kv::kv_get(h, &format!("jobs:data:{id}"))? else {
        return Err(unknown());
    };
    for (field, expected) in [("id", id.as_str()), ("batch_id", batch), ("dedup_key", key)] {
        if !matches!(data.get(field), Some(Value::String(s)) if s == expected) {
            return Err(unknown());
        }
    }
    let Some(Value::String(status)) = data.get("status") else {
        return Err(unknown());
    };
    if matches!(status.as_str(), "cancelled" | "expired" | "dead") {
        // A normal exhausted attempt can retain its executing phase. Only
        // legacy force-cancellation is ambiguous about execution here.
        if status == "cancelled"
            && matches!(data.get("execution_phase"),
            Some(Value::String(s)) if matches!(s.as_str(), "executing" | "outcome_unknown"))
        {
            return Err(unknown());
        }
        kv::conditional::release(h, key, &id)?;
        return Ok(None);
    }
    Ok(Some(id))
}

pub(super) fn reserve_legacy(
    h: &Value,
    batch: &str,
    key: &str,
    id: &str,
    ttl: i64,
) -> Result<Option<String>> {
    let owner = Value::String(id.to_string());
    // If a competing owner expired between NX and lookup, try once more.
    // A second collision can also have a valid winner.
    for _ in 0..2 {
        match kv::kv_set_nx(h, key, &owner, Some(ttl)) {
            Ok(true) => return Ok(None),
            Ok(false) => {
                if let Some(existing) = legacy_owner(h, batch, key)? {
                    return Ok(Some(existing));
                }
            }
            Err(error) => {
                // The reservation may have landed, but no publication was
                // attempted. Never delete another candidate's reservation.
                let _ = kv::conditional::release(h, key, id);
                return Err(error);
            }
        }
    }
    Err(IntentError::runtime_error(format!(
        "batch '{batch}' reservation not acquired"
    )))
}

pub(super) fn legacy_count(h: &Value, batch: &str, field: &str) -> Result<Option<i64>> {
    let value = kv::kv_get(h, &format!("jobs:batch:{batch}:counter:{field}"))?;
    let count = match value {
        Value::Unit => return Ok(None),
        Value::Int(n) => Some(n),
        // Older Redis counters may have no type hint.
        Value::String(raw) if kv::get_backend_type(h)? == kv::KVBackend::Redis => {
            raw.parse::<i64>().ok()
        }
        _ => None,
    };
    count.filter(|n| *n >= 0).map(Some).ok_or_else(|| {
        IntentError::runtime_error(format!("batch '{batch}' {field} counter invalid"))
    })
}

// Seed only on confirmed absence. A lost SET NX is not proof of a usable
// counter, nor is a write that did not insert a row.
pub(super) fn ensure_legacy_total(
    h: &Value,
    batch: &str,
    seed: impl FnOnce() -> Result<i64>,
) -> Result<()> {
    if legacy_count(h, batch, "total")?.is_some() {
        return Ok(());
    }
    let n = seed()?;
    let key = format!("jobs:batch:{batch}:counter:total");
    if n >= 0
        && (kv::kv_set_nx(h, &key, &Value::Int(n), Some(30 * 24 * 3600))?
            || legacy_count(h, batch, "total")?.is_some())
    {
        return Ok(());
    }
    Err(IntentError::runtime_error(format!(
        "batch '{batch}' total counter not initialized"
    )))
}

pub(super) fn too_large() -> IntentError {
    IntentError::runtime_error(format!(
        "tracked batch exceeds {} buffered items or {} encoded bytes; split before sealing",
        store::MAX_MEMBERS,
        store::MAX_BYTES
    ))
}

// A test queue can be enabled after a durable seal. A capture receipt
// suffices; a miss may consult the old store, but must not create one.
pub(super) fn reseal_store(id: &str) -> Result<Option<Value>> {
    let receipt = JOB_RUNTIME
        .test_queue
        .lock()
        .map_err(|_| IntentError::runtime_error("job test queue poisoned"))?
        .as_ref()
        .map(|test| test.sealed.contains(id));
    match receipt {
        Some(true) => Ok(None),
        Some(false) => JOB_RUNTIME
            .kv_handle_info
            .lock()
            .map_err(|_| IntentError::runtime_error("job KV handle lock poisoned"))?
            .as_ref()
            .map(|h| Some(h.to_value()))
            .ok_or_else(|| IntentError::runtime_error(format!("Batch '{id}' not found"))),
        None => JOB_RUNTIME.get_or_init_kv().map(Some),
    }
}

pub(super) fn seal(state: &BatchState, uncertain: &mut bool) -> Result<()> {
    let id = state.id.as_str();
    // Captures are per input, not durable or deduplicated. Keep the
    // receipt with the test queue, independent of draining captured jobs.
    if let Some(test) = JOB_RUNTIME
        .test_queue
        .lock()
        .map_err(|_| IntentError::runtime_error("job test queue poisoned"))?
        .as_mut()
    {
        let mut jobs = Vec::with_capacity(state.buffered.len());
        for (i, item) in state.buffered.iter().enumerate() {
            // Validate the representation drain_jobs will read, not the
            // more deeply nested primary used only by durable queues.
            serde_json::from_str::<serde_json::Value>(&item.payload_json)
                .map_err(|_| IntentError::runtime_error(format!("Invalid buffered job {i}")))?;
            let def = JOB_RUNTIME.get_job(&item.job_type)?.ok_or_else(|| {
                IntentError::runtime_error(format!("Unknown job type '{}'", item.job_type))
            })?;
            job_priority(&def)?;
            jobs.push(EnqueuedJob {
                id: Uuid::new_v4().to_string(),
                job_type: item.job_type.clone(),
                queue: def.queue,
                payload_json: item.payload_json.clone(),
            });
        }
        test.jobs.extend(jobs);
        test.sealed.insert(id.to_owned());
        return Ok(());
    }
    let h = JOB_RUNTIME.get_or_init_kv()?;
    let start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut members = Vec::new();
    let mut seen = HashSet::new();
    let mut bytes = 0usize;
    for (i, item) in state.buffered.iter().enumerate() {
        let def = JOB_RUNTIME.get_job(&item.job_type)?.ok_or_else(|| {
            IntentError::runtime_error(format!("Unknown job type '{}'", item.job_type))
        })?;
        let payload = serde_json::from_str(&item.payload_json)
            .map(|v| kv::json_to_value_public(&v))
            .map_err(|_| IntentError::runtime_error(format!("Invalid buffered job {i}")))?;
        let member = prepare(&h, id, &def, payload, &format!("{:020}", start + i as u128))?;
        if let Some((key, _)) = &member.unique {
            if !seen.insert(key.clone()) {
                continue;
            }
        }
        bytes = bytes.saturating_add(member.bytes());
        if bytes > store::MAX_BYTES {
            return Err(too_large());
        }
        members.push(member);
    }
    let total = members.len() as i64;
    let empty = members.is_empty();
    let mut summary = build_batch_meta(
        id,
        &state.name,
        &state.created_at,
        if empty { "complete" } else { "sealed" },
        total,
        total,
    );
    summary.insert(store::VERSION.into(), Value::Bool(true));
    summary.insert("expired".into(), Value::Int(0));
    summary.insert("resolved_non_success".into(), Value::Int(0));
    summary.insert("closed".into(), Value::Bool(empty));
    let sealed = Value::String(timestamp_key());
    summary.insert("sealed_at".into(), sealed.clone());
    if empty {
        summary.insert("completed_at".into(), sealed);
        summary.insert("fired_complete".into(), Value::Bool(true));
        summary.insert("fired_success".into(), Value::Bool(true));
    }
    let summary = kv::conditional::Snapshot::prepare(&h, &Value::Map(summary))?;
    if bytes.saturating_add(summary.encoded_len()) > store::MAX_BYTES {
        return Err(too_large());
    }
    store::seal(&h, id, &summary, &members, uncertain)?;
    for item in &members {
        announced(item);
    }
    let batch = Value::String(id.to_string());
    emit_job_event(
        "batch.sealed",
        &[("batch_id", batch.clone()), ("total", Value::Int(total))],
    );
    if empty {
        emit_job_event("batch.complete", &[("batch_id", batch.clone())]);
        emit_job_event("batch.succeeded", &[("batch_id", batch)]);
    }
    Ok(())
}

// Events are best-effort observations. Only the transaction writes the
// durable callback records, including when a commit acknowledgement is lost.
pub(super) fn report(h: &Value, id: &str, job: &str) -> Result<()> {
    let Some(Value::Map(m)) =
        kv::conditional::read(h, &format!("jobs:batch:{id}"))?.map(|s| s.value())
    else {
        return Ok(());
    };
    let owns = |key: &str| matches!(m.get(key),Some(Value::String(s)) if s==job);
    let last = owns("_last_member");
    for (due, event, kind) in [
        (owns("_death_member"), "batch.death", "on_death"),
        (last, "batch.complete", "on_complete"),
        (
            last && matches!(m.get("fired_success"), Some(Value::Bool(true))),
            "batch.succeeded",
            "on_success",
        ),
    ] {
        if due {
            let batch = Value::String(id.to_owned());
            emit_job_event(event, &[("batch_id", batch.clone())]);
            emit_job_event(
                "batch.callback.fired",
                &[
                    ("batch_id", batch),
                    ("callback_type", Value::String(kind.into())),
                    ("job_id", Value::String(format!("cb-{id}-{kind}"))),
                ],
            );
        }
    }
    Ok(())
}
