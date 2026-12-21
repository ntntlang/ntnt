//! New tracked batches have one authority: the versioned summary. Member
//! publication, terminal writes and internal completion records share the
//! existing guarded job transaction. No worker or callback runs in this code.
use super::*;

type Map = HashMap<String, Value>;
pub(crate) const VERSION: &str = "_batch_v1";
pub(crate) const MAX_MEMBERS: usize = 256;
pub(crate) const MAX_BYTES: usize = 1024 * 1024;
const CLOSED_TTL: i64 = 24 * 3600;

pub(crate) struct Member {
    pub id: String,
    pub pending: String,
    pub primary: Snapshot,
    pub unique: Option<(String, i64)>,
}

impl Member {
    pub fn bytes(&self) -> usize {
        self.primary.raw.len()
            + self.pending.len()
            + self.unique.as_ref().map_or(0, |(key, _)| key.len())
    }
    fn keys(&self) -> Vec<String> {
        let mut keys = job_keys(&self.id, Some(&self.pending));
        if let Some((key, _)) = &self.unique {
            keys.extend([key.clone(), format!("{key}:__type")]);
        }
        keys
    }
    fn publish(&self, store: &mut Store<'_>) -> R<()> {
        let key = data_key(&self.id);
        if store.read(&key)?.is_some()
            || store.read(&self.pending)?.is_some()
            || store.lease(&self.id)?.is_some()
        {
            return Err(err(()));
        }
        store.put(&key, &self.primary)?;
        store.put_ready(&self.pending, &self.id, &self.primary)?;
        if let Some((reservation, ttl)) = &self.unique {
            if store.read(reservation)?.is_some() || !(1..=i64::MAX / 2000).contains(ttl) {
                return Err(err(()));
            }
            let receipt = store.snapshot(&Value::String(format!("v1:{}", self.id)))?;
            store.put_with_ttl(reservation, &receipt, Some(*ttl))?;
        }
        Ok(())
    }
}

pub(crate) fn seal(
    handle: &Value,
    id: &str,
    summary: &Snapshot,
    members: &[Member],
    uncertain: &mut bool,
) -> Result<()> {
    let key = format!("jobs:batch:{id}");
    let keys: Vec<_> = members.iter().flat_map(Member::keys).collect();
    let call = StoreCall::begin();
    let result = guarded_write(
        handle,
        |store| {
            if store.read(&key)?.is_some() {
                return Err(err(()));
            }
            for chunk in keys.chunks(64) {
                store.prefetch(chunk, false)?;
            }
            for member in members {
                member.publish(store)?;
            }
            store.put_with_ttl(&key, summary, members.is_empty().then_some(CLOSED_TTL))
        },
        uncertain,
    );
    if *uncertain {
        // A unique, never-reused batch ID identifies this seal, even if
        // workers have already advanced the summary past its first version.
        if matches!(conditional::read(handle,&key),Ok(Some(s)) if matches!(s.value(),Value::Map(ref m) if text(m,"id")==Some(id) && current(m)))
        {
            call.discard_timeout();
            return Ok(());
        }
        crate::stdlib::jobs::outcome::seal_unconfirmed(id);
        return Err(IntentError::runtime_error(format!(
            "batch seal unconfirmed for {id}; inspect before retrying"
        )));
    }
    result
}

pub(crate) fn current(meta: &Map) -> bool {
    matches!(meta.get(VERSION), Some(Value::Bool(true)))
}

// Keep identifying context outside the transaction's backend-error mapping.
// Only print generated job IDs, not arbitrary bytes from a malformed record.
pub(crate) fn unsupported_member(id: &str) -> IntentError {
    match uuid::Uuid::parse_str(id) {
        Ok(job) => IntentError::runtime_error(format!(
            "unsupported batch member jobs:data:{job}; check the job store format"
        )),
        Err(_) => IntentError::runtime_error("unsupported batch member with invalid job ID"),
    }
}

// A member without its protocol tag must never take the ordinary job path.
pub(crate) fn supported_member(data: &Map) -> bool {
    match data.get("batch_id") {
        None => !data.contains_key(VERSION),
        Some(Value::String(id)) => !id.is_empty() && current(data),
        _ => false,
    }
}

fn load(store: &mut Store<'_>, id: &str) -> R<Map> {
    match store.read(&format!("jobs:batch:{id}"))?.map(|s| s.value()) {
        Some(Value::Map(meta)) if current(&meta) && text(&meta, "id") == Some(id) => Ok(meta),
        _ => Err(err(())),
    }
}

fn count(meta: &Map, field: &str) -> R<i64> {
    match meta.get(field) {
        Some(Value::Int(n)) if *n >= 0 => Ok(*n),
        _ => Err(err(())),
    }
}
fn change(meta: &mut Map, field: &str, delta: i64) -> R<i64> {
    let n = count(meta, field)?
        .checked_add(delta)
        .filter(|n| *n >= 0)
        .ok_or_else(|| err(()))?;
    meta.insert(field.into(), Value::Int(n));
    Ok(n)
}

pub(crate) fn add(handle: &Value, id: &str, member: &Member) -> Result<Option<String>> {
    let mut uncertain = false;
    let call = StoreCall::begin();
    let key = format!("jobs:batch:{id}");
    let result = guarded_write(
        handle,
        |store| {
            let mut meta = load(store, id)?;
            if text(&meta, "status") != Some("sealed") || count(&meta, "pending")? == 0 {
                return Ok(Err("batch is complete or closing"));
            }
            store.prefetch(&member.keys(), false)?;
            if let Some((reservation, _)) = &member.unique {
                if let Some(owner) = store.read(reservation)? {
                    store.fence = true;
                    let Value::String(tag) = owner.value() else {
                        return Err(err(()));
                    };
                    let prior = tag
                        .strip_prefix("v1:")
                        .filter(|s| uuid::Uuid::parse_str(s).is_ok())
                        .ok_or_else(|| err(()))?;
                    return Ok(Ok(Some(prior.to_string())));
                }
            }
            member.publish(store)?;
            change(&mut meta, "pending", 1)?;
            change(&mut meta, "total", 1)?;
            store.put(&key, &store.snapshot(&Value::Map(meta))?)?;
            Ok(Ok(None))
        },
        &mut uncertain,
    );
    if uncertain {
        return admission::confirm(
            handle,
            &member.id,
            member.unique.as_ref().map(|(k, _)| k.as_str()),
            call,
        );
    }
    result?.map_err(|why| IntentError::runtime_error(format!("{why}: {id}")))
}

fn notification_keys(batch: &str, kind: &str, stamp: &str) -> (String, String) {
    let id = format!("cb-{batch}-{kind}");
    let pending = format!("jobs:pending:50:{stamp}:{id}");
    (id, pending)
}

// Any member can be the first death or the last finisher. Check the extra
// Redis authority in the activation commit, without reading or reserving a
// future outcome. Settlement still checks its actual writes if ACLs change.
pub(super) fn authorize(store: &mut Store<'_>, old: &Map) -> R<()> {
    if store.redis.is_none() || !current(old) {
        return Ok(());
    }
    let batch = text(old, "batch_id").ok_or_else(|| err(()))?;
    // Publication time is not known until settlement. Workers must have
    // access across timestamps; probe the key family now and validate the
    // actual key at publication. Backdating it can overtake waiting work.
    let stamp = crate::stdlib::jobs::timestamp_key();
    store.ready_index()?;
    let checks = &mut store.acl_only;
    let summary = format!("jobs:batch:{batch}");
    checks
        .cmd("GET")
        .arg(&summary)
        .cmd("GET")
        .arg(format!("{summary}:__type"));
    let mut targets = vec![summary];
    for kind in ["on_death", "on_complete", "on_success"] {
        let (id, pending) = notification_keys(batch, kind, &stamp);
        for key in job_keys(&id, Some(&pending)) {
            checks.cmd("GET").arg(key);
        }
        add_ready(checks, &pending);
        targets.extend([data_key(&id), pending]);
    }
    for key in targets {
        checks
            .cmd("SET")
            .arg(&key)
            .arg("")
            .cmd("DEL")
            .arg(format!("{key}:__type"));
    }
    Ok(())
}

// Only called after a successful primary comparison and lease check. An
// identical receipt bypasses this function even after a sibling has closed.
pub(super) fn settle(store: &mut Store<'_>, old: &Map, next: &Map) -> R<()> {
    if !current(old) {
        return Ok(());
    }
    let outcome = match text(next, "status") {
        Some("completed") => "succeeded",
        Some(s @ ("dead" | "expired" | "cancelled" | "resolved_non_success")) => s,
        _ => return Ok(()),
    };
    let id = text(old, "batch_id").ok_or_else(|| err(()))?;
    let member = text(old, "id").ok_or_else(|| err(()))?;
    let mut meta = load(store, id)?;
    if text(&meta, "status") != Some("sealed") || text(next, "batch_id") != Some(id) {
        return Err(err(()));
    }
    // Earlier v1 summaries predate explicit resolution. They cannot
    // have recorded any non-success decisions yet.
    meta.entry("resolved_non_success".into())
        .or_insert(Value::Int(0));
    let left = change(&mut meta, "pending", -1)?;
    let n = change(&mut meta, outcome, 1)?;
    let close = left == 0;
    let success = close && count(&meta, "succeeded")? == count(&meta, "total")?;
    let death = outcome == "dead" && n == 1;
    let now = crate::stdlib::jobs::timestamp_key();
    if death {
        meta.insert("fired_death".into(), Value::Bool(true));
        set_text(&mut meta, "_death_member", member);
    }
    if close {
        set_text(&mut meta, "status", "complete");
        set_text(&mut meta, "completed_at", &now);
        set_text(&mut meta, "_last_member", member);
        meta.insert("closed".into(), Value::Bool(true));
        meta.insert("fired_complete".into(), Value::Bool(true));
        meta.insert("fired_success".into(), Value::Bool(success));
    }
    for (due, kind) in [
        (death, "on_death"),
        (close, "on_complete"),
        (success, "on_success"),
    ] {
        if due {
            notification(store, id, &meta, kind, &now)?;
        }
    }
    let summary = store.snapshot(&Value::Map(meta))?;
    store.put_with_ttl(
        &format!("jobs:batch:{id}"),
        &summary,
        close.then_some(CLOSED_TTL),
    )
}

// Preserve the existing internal records, not application callbacks. Their
// payload is the very summary committed here, never a later read of counters.
fn notification(store: &mut Store<'_>, batch: &str, meta: &Map, kind: &str, now: &str) -> R<()> {
    let mut payload = meta.clone();
    payload.retain(|key, _| !key.starts_with('_'));
    set_text(&mut payload, "batch_id", batch);
    set_text(&mut payload, "callback_type", kind);
    let (id, pending) = notification_keys(batch, kind, now);
    let mut data = Map::new();
    for (key, value) in [
        ("id", id.as_str()),
        ("pending_key", pending.as_str()),
        ("type", "_BatchCallback"),
        ("status", "pending"),
        ("created_at", now),
        ("queue", "_batch_callbacks"),
        ("band", "normal"),
    ] {
        set_text(&mut data, key, value);
    }
    data.insert("payload".into(), Value::Map(payload));
    data.insert("attempts".into(), Value::Int(0));
    data.insert("priority".into(), Value::Int(50));
    let member = Member {
        id,
        pending,
        primary: store.snapshot(&Value::Map(data))?,
        unique: None,
    };
    store.prefetch(&member.keys(), false)?;
    member.publish(store)
}
