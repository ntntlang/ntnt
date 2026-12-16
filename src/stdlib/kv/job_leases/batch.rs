//! Batch state lives in the same transaction as the job that changes it.
//! Never infer that a timed-out write failed or compensate with a second write.
use super::*;
use crate::stdlib::jobs::{emit_job_event, pending_record, timestamp_key};

const OPEN_TTL: i64 = 30 * 86400;
const CLOSED_TTL: i64 = 86400;
const COUNTERS: [&str; 5] = ["pending", "total", "succeeded", "dead", "cancelled"];
type Record = HashMap<String, Value>;

impl Store<'_> {
    fn prefetch_records<'a>(&mut self, keys: impl IntoIterator<Item = &'a String>) -> R<()> {
        if self.redis.is_none() {
            return Ok(());
        }
        let keys: Vec<_> = keys
            .into_iter()
            .flat_map(|key| [key.clone(), format!("{key}:__type")])
            .collect();
        self.prefetch(&keys, false)
    }
    fn put_for(&mut self, key: &str, value: &Value, seconds: i64) -> R<()> {
        let snapshot = self.snapshot(value)?;
        // Redis scripts cannot undo an earlier write after an invalid EX.
        let expiry = self
            .expiry_clock
            .now()
            .checked_add(seconds)
            .filter(|end| seconds > 0 && end.checked_mul(1000).is_some())
            .ok_or_else(|| err(()))?;
        if let Some(conn) = self.sql {
            let rows = conn.execute("INSERT INTO _kv(key,value,type,expires_at) VALUES(?,?,?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value,type=excluded.type,expires_at=excluded.expires_at",
                params![key, snapshot.raw, snapshot.kind, expiry]).map_err(err)?;
            if rows != 1 {
                return Err(err(()));
            }
        } else {
            self.writes
                .cmd("SET")
                .arg(key)
                .arg(snapshot.raw)
                .arg("EX")
                .arg(seconds)
                .del(format!("{key}:__type"));
        }
        Ok(())
    }
    fn read_value(&mut self, key: &str) -> R<Option<Value>> {
        Ok(self.read(key)?.map(|record| record.value()))
    }
    fn flag(&mut self, key: &str) -> R<bool> {
        match self.read_value(key)? {
            None => Ok(false),
            Some(Value::Bool(set)) => Ok(set),
            _ => Err(err(())),
        }
    }
}

/// These are foreground writes like `conditional::write`, not lease claims.
/// Keep the normal SQLite busy policy when the TTL sweeper owns the handle.
fn change<T>(handle: &Value, mut apply: impl FnMut(&mut Store<'_>) -> R<T>) -> Result<T> {
    if get_backend_type(handle)? == KVBackend::Redis {
        // A stalled producer must not hold the global claim/renewal gate.
        // Conflicts retry only the guarded store plan, with a fresh read set.
        return conditional::redis_call(handle, |conn| {
            let mut store = Store::redis(conn);
            let result = apply(&mut store)?;
            store.commit()?;
            Ok(result)
        });
    }
    let shared = get_sqlite_kv(handle)?;
    let mut db = shared.lock().map_err(conditional::error)?;
    let clock = db.clock;
    let tx = db
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(conditional::error)?;
    let result = apply(&mut Store::sql(&tx, clock)).map_err(conditional::error)?;
    tx.commit().map_err(conditional::error)?;
    Ok(result)
}

/// The ID and serialized job are prepared before any store reads. Retrying a
/// conflicted plan never chooses a new identity or reapplies a counter delta.
pub(crate) struct Admission<'a> {
    pub batch: &'a str,
    pub id: &'a str,
    pub pending: &'a str,
    pub next: &'a Snapshot,
    pub unique: Option<(&'a str, i64)>,
}

pub(super) enum Decision {
    Publish,
    Existing(String),
    Reject(&'static str),
}

fn open_batch(store: &mut Store<'_>, root: &str) -> R<std::result::Result<Record, &'static str>> {
    let Some(Value::Map(meta)) = store.read_value(root)? else {
        return Ok(Err("not found or invalid"));
    };
    match text(&meta, "status") {
        Some("sealing" | "sealed") => (),
        Some("complete") => return Ok(Err("is complete")),
        _ => return Ok(Err("cannot accept jobs outside sealing or sealed state")),
    }
    if store.flag(&format!("{root}:closed"))?
        || counter(store, &format!("{root}:counter:pending"), None)? == 0
    {
        return Ok(Err("is closing"));
    }
    Ok(Ok(meta))
}

/// Testing mode captures the job in memory, but still checks the same batch
/// the application named. It must not reserve a durable counter or unique key.
pub(crate) fn validate_capture(handle: &Value, id: &str) -> Result<()> {
    change(handle, |store| {
        store.fence = true;
        open_batch(store, &format!("jobs:batch:{id}")).map(|result| result.map(|_| ()))
    })?
    .map_err(|why| IntentError::runtime_error(format!("batch '{id}' {why}")))
}

impl Admission<'_> {
    pub(crate) fn commit(&self, handle: &Value) -> Result<Option<String>> {
        let decision = change(handle, |store| self.stage(store)).map_err(|e| {
            IntentError::runtime_error(format!(
                "batch '{}' admission unconfirmed for job '{}'; inspect before retrying: {e}",
                self.batch, self.id
            ))
        })?;
        match decision {
            Decision::Publish => Ok(None),
            Decision::Existing(id) => Ok(Some(id)),
            Decision::Reject(why) => Err(IntentError::runtime_error(format!(
                "batch '{}' {why}",
                self.batch
            ))),
        }
    }

    pub(super) fn stage(&self, store: &mut Store<'_>) -> R<Decision> {
        let root = format!("jobs:batch:{}", self.batch);
        let closed = format!("{root}:closed");
        let done = format!("{root}:done:{}", self.id);
        let pending = format!("{root}:counter:pending");
        let total = format!("{root}:counter:total");
        let primary = data_key(self.id);
        let mut keys = vec![&root, &closed, &done, &pending, &total, &primary];
        let unique = self.unique.map(|(k, _)| k.to_owned());
        keys.extend(unique.as_ref());
        store.prefetch_records(keys)?;
        // Even a no-op dedup result must describe one consistent generation.
        store.fence = true;
        if let Some(current) = store.read(&primary)? {
            return if current == *self.next {
                Ok(Decision::Existing(self.id.into()))
            } else {
                Ok(Decision::Reject(
                    "job identity already in use; inspect before retrying",
                ))
            };
        }
        if store.flag(&done)? {
            return Ok(Decision::Reject("job is already complete"));
        }
        let mut meta = match open_batch(store, &root)? {
            Ok(meta) => meta,
            Err(why) => return Ok(Decision::Reject(why)),
        };
        if let Some((key, _)) = self.unique {
            match store.read_value(key)? {
                Some(Value::String(owner)) => {
                    // A completed job can have aged out before the uniqueness
                    // window. Only an explicit terminal release frees its key.
                    let released = matches!(store.read_value(&data_key(&owner))?, Some(Value::Map(job))
                        if matches!(text(&job,"status"), Some("cancelled" | "dead" | "expired" | "failed")));
                    if !released {
                        return Ok(Decision::Existing(owner));
                    }
                }
                None => (),
                _ => return Err(err(())),
            }
        }
        let remaining = counter(store, &pending, None)?;
        let count = counter(store, &total, meta.get("total"))?;
        let increment = |n: i64| n.checked_add(1).map(Value::Int).ok_or_else(|| err(()));
        meta.insert("pending".into(), increment(remaining)?);
        meta.insert("total".into(), increment(count)?);
        let owner = Value::String(self.id.into());
        if let Some((key, ttl)) = self.unique {
            store.put_for(key, &owner, ttl)?;
        }
        store.put_for(&pending, &meta["pending"], OPEN_TTL)?;
        store.put_for(&total, &meta["total"], OPEN_TTL)?;
        store.put_for(&root, &Value::Map(meta), OPEN_TTL)?;
        store.put(&primary, self.next)?;
        store.put(self.pending, &store.snapshot(&owner)?)?;
        Ok(Decision::Publish)
    }
}

/// `seal` publishes the metadata before flushing. Only change its phase;
/// a fast worker may already have closed the batch or updated its counts.
pub(crate) fn mark_sealed(handle: &Value, id: &str) -> Result<()> {
    let key = format!("jobs:batch:{id}");
    change(handle, |store| {
        let Some(Value::Map(mut meta)) = store.read_value(&key)? else {
            return Err(err(()));
        };
        match text(&meta, "status") {
            Some("sealed" | "complete") => return Ok(()),
            Some("sealing") => (),
            _ => return Err(err(())),
        }
        set_text(&mut meta, "status", "sealed");
        set_text(&mut meta, "sealed_at", &timestamp_key());
        // Refreshing just the root here could let it outlive its counters.
        let next = store.snapshot(&Value::Map(meta))?;
        if let Some(conn) = store.sql {
            let rows = conn.execute("INSERT INTO _kv(key,value,type,expires_at) VALUES(?,?,?,NULL) ON CONFLICT(key) DO UPDATE SET value=excluded.value,type=excluded.type",
                params![key, next.raw, next.kind]).map_err(err)?;
            if rows != 1 {
                return Err(err(()));
            }
        } else {
            store
                .writes
                .cmd("SET")
                .arg(&key)
                .arg(next.raw)
                .arg("KEEPTTL")
                .del(format!("{key}:__type"));
        }
        Ok(())
    })
}

// A dead job can be retried after its expiring done key disappears. Only
// embed the receipt when this transaction actually accounted for the death.
// Use the same serialization for exact lost-ack comparisons on both stores.
fn counted_dead(next: &Snapshot) -> Option<Snapshot> {
    let mut value: serde_json::Value = serde_json::from_str(&next.raw).ok()?;
    let record = if next.redis {
        value.get_mut("v")?
    } else {
        &mut value
    };
    let fields = record.as_object_mut()?;
    if fields.get("status")?.as_str()? != "dead" || !fields.get("batch_id")?.is_string() {
        return None;
    }
    fields.insert("_batch_counted".into(), serde_json::Value::Bool(true));
    Some(Snapshot {
        raw: value.to_string(),
        kind: next.kind.clone(),
        redis: next.redis,
    })
}

pub(in crate::stdlib::kv) fn confirms(current: Option<&Snapshot>, next: &Snapshot) -> bool {
    let Some(current) = current else { return false };
    current == next
        || (current.raw.contains("\"_batch_counted\"")
            && counted_dead(next).as_ref() == Some(current))
}

/// Primary and notifications produced by the guarded batch transition.
#[derive(Default)]
pub(in crate::stdlib::kv) struct Events {
    pub(in crate::stdlib::kv) counted: Option<Snapshot>,
    batch: String,
    callbacks: Vec<(&'static str, &'static str, String)>,
}
impl Events {
    pub(in crate::stdlib::kv) fn emit(self) {
        for (event, name, id) in self.callbacks {
            let batch = Value::String(self.batch.clone());
            emit_job_event(event, &[("batch_id", batch.clone())]);
            emit_job_event(
                "job.enqueued",
                &[
                    ("job_id", Value::String(id.clone())),
                    ("type", Value::String("_BatchCallback".into())),
                    ("queue", Value::String("_batch_callbacks".into())),
                ],
            );
            emit_job_event(
                "batch.callback.fired",
                &[
                    ("batch_id", batch),
                    ("callback_type", Value::String(name.into())),
                    ("job_id", Value::String(id)),
                ],
            );
        }
    }
}

fn callback(
    store: &mut Store<'_>,
    events: &mut Events,
    meta: &mut Record,
    name: &'static str,
    event: &'static str,
) -> R<()> {
    let batch = &events.batch;
    let id = format!("cb-{batch}-{name}");
    let fired = format!("jobs:batch:{batch}:fired:{name}");
    let field = format!("fired_{}", name.trim_start_matches("on_"));
    let already = matches!(
        meta.insert(field, Value::Bool(true)),
        Some(Value::Bool(true))
    );
    // Expired callback history does not revoke an existing dispatch decision.
    if already || store.flag(&fired)? || store.read(&data_key(&id))?.is_some() {
        return Ok(());
    }
    let mut payload = meta.clone();
    set_text(&mut payload, "batch_id", batch);
    set_text(&mut payload, "callback_type", name);
    let mut job = pending_record(
        &id,
        "_BatchCallback",
        "_batch_callbacks",
        Value::Map(payload),
        50,
    );
    let pending = format!("jobs:pending:50:{}:{id}", timestamp_key());
    set_text(&mut job, "pending_key", &pending);
    set_text(&mut job, "_job_write_id", &uuid::Uuid::new_v4().to_string());
    store.put(&data_key(&id), &store.snapshot(&Value::Map(job))?)?;
    store.put(&pending, &store.snapshot(&Value::String(id.clone()))?)?;
    store.put_for(&fired, &Value::Bool(true), OPEN_TTL)?;
    events.callbacks.push((event, name, id));
    Ok(())
}

fn counter(store: &mut Store<'_>, key: &str, fallback: Option<&Value>) -> R<i64> {
    // Both adapters classify storage failures. Log the affected counter at
    // the source, without printing user data or any stored value.
    let invalid = |reason: &str| {
        eprintln!("[ntnt] batch counter {key:?}: {reason}");
        err(())
    };
    let n = match store.read_value(key)?.as_ref().or(fallback) {
        Some(Value::Int(n)) => *n,
        Some(Value::String(s)) => s.parse::<i64>().map_err(|e| match e.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                invalid("out of range")
            }
            _ => invalid("invalid integer"),
        })?,
        Some(_) => return Err(invalid("invalid type")),
        None => return Err(invalid("missing")),
    };
    if n < 0 {
        return Err(invalid("negative"));
    }
    Ok(n)
}

pub(in crate::stdlib::kv) fn finish_sql(
    conn: &Connection,
    clock: ExpiryClock,
    key: &str,
    next: &Snapshot,
) -> Result<Events> {
    finish(&mut Store::sql(conn, clock), key, next).map_err(conditional::error)
}

pub(super) fn finish(store: &mut Store<'_>, key: &str, next: &Snapshot) -> R<Events> {
    let mut events = Events::default();
    let Some(id) = key.strip_prefix("jobs:data:") else {
        return Ok(events);
    };
    // Most job writes have no batch. Avoid decoding their payload twice.
    if !next.raw.contains("\"batch_id\"") {
        return Ok(events);
    }
    let Value::Map(job) = next.value() else {
        return Err(err(()));
    };
    let Some(batch) = text(&job, "batch_id") else {
        return Ok(events);
    };
    if matches!(job.get("_batch_counted"), Some(Value::Bool(true))) {
        return Ok(events);
    }
    let outcome = match text(&job, "status") {
        Some("completed") => "succeeded",
        Some("dead") => "dead",
        Some("cancelled") => "cancelled",
        _ => return Ok(events), // Includes retrying and outcome_unknown.
    };
    let root = format!("jobs:batch:{batch}");
    let done = format!("{root}:done:{id}");
    let closed = format!("{root}:closed");
    let mut keys = vec![root.clone(), done.clone(), closed.clone()];
    keys.extend(COUNTERS.map(|name| format!("{root}:counter:{name}")));
    store.prefetch_records(&keys)?;
    if store.flag(&done)? || store.flag(&closed)? {
        return Ok(events);
    }
    let mut meta = match store.read_value(&root)? {
        None => return Ok(events), // Retention may have removed an old batch.
        Some(Value::Map(meta)) => meta,
        _ => return Err(err(())),
    };
    if text(&meta, "status") == Some("complete") {
        return Ok(events);
    }
    // The total key is absent on legacy batches. Read the counters under the
    // same guards as the admission/closure decision, not from a stale copy.
    let mut closing = false;
    for field in COUNTERS {
        let key = format!("{root}:counter:{field}");
        let mut n = counter(store, &key, meta.get(field))?;
        if field == "pending" {
            // A legacy rollback could undercount pending. Never turn a
            // pre-existing zero into a completion or strand the terminal job.
            closing = n == 1;
            n = (n - 1).max(0);
        } else if field == outcome {
            n = n.checked_add(1).ok_or_else(|| err(()))?;
        }
        meta.insert(field.into(), Value::Int(n));
    }
    let ttl = if closing { CLOSED_TTL } else { OPEN_TTL };
    if outcome == "dead" {
        events.counted = Some(counted_dead(next).ok_or_else(|| err(()))?);
    }
    store.put_for(&done, &Value::Bool(true), OPEN_TTL)?;
    for field in COUNTERS {
        store.put_for(&format!("{root}:counter:{field}"), &meta[field], ttl)?;
    }
    if closing {
        set_text(&mut meta, "status", "complete");
        let at = timestamp_key();
        if text(&meta, "sealed_at").is_none() {
            set_text(&mut meta, "sealed_at", &at);
        }
        set_text(&mut meta, "completed_at", &at);
        store.put_for(&closed, &Value::Bool(true), ttl)?;
    }
    events.batch = batch.into();
    if outcome == "dead" && matches!(meta["dead"], Value::Int(1)) {
        callback(store, &mut events, &mut meta, "on_death", "batch.death")?;
    }
    if closing {
        callback(
            store,
            &mut events,
            &mut meta,
            "on_complete",
            "batch.complete",
        )?;
        if outcome == "succeeded"
            && matches!((&meta["succeeded"], &meta["total"]), (Value::Int(a),Value::Int(b)) if a == b)
        {
            callback(
                store,
                &mut events,
                &mut meta,
                "on_success",
                "batch.succeeded",
            )?;
        }
    }
    store.put_for(&root, &Value::Map(meta), ttl)?;
    Ok(events)
}

#[test]
#[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS; run serially"]
fn redis_foreground_batch_writes_leave_the_lease_gate_free() {
    let url = std::env::var("NTNT_RETENTION_TEST_REDIS").unwrap();
    let handle = open_kv(&url).unwrap();
    let other = open_kv(&url).unwrap();
    let key = format!("batch:gate:{}", uuid::Uuid::new_v4());
    kv_set(&handle, &key, &Value::Int(1), None).unwrap();
    let mut reads = Vec::new();
    change(&handle, |store| {
        // Observe the lock during the producer call, not after it returns.
        assert!(
            REDIS_TRANSACTION_GATE.try_lock().is_ok(),
            "producer holds the worker lease gate"
        );
        let n = counter(store, &key, None)?;
        reads.push(n);
        if reads.len() == 1 {
            kv_set(&other, &key, &Value::Int(2), None).map_err(err)?;
        }
        store.put_for(&key, &Value::Int(n + 1), OPEN_TTL)
    })
    .unwrap();
    assert_eq!(reads, [1, 2]);
    assert!(matches!(kv_get(&handle, &key).unwrap(), Value::Int(3)));
}
