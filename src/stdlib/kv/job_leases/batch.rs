//! Batch state lives in the same transaction as the job that changes it.
//! Never infer that a timed-out write failed or compensate with a second write.
//!
//! A terminal write records each callback it makes due as an obligation:
//! the prepared callback job, under `jobs:callback_owed:<batch>:<kind>`.
//! Publication is a separate transaction that creates the job, its ready
//! entry and the fired receipt, and removes the obligation. A store that
//! rejects the callback job leaves it owed; the member keeps its result.
use super::*;
use crate::stdlib::jobs::{emit_job_event, pending_record, timestamp_key};

const OPEN_TTL: i64 = 30 * 86400;
const CLOSED_TTL: i64 = 86400;
const COUNTERS: [&str; 5] = ["pending", "total", "succeeded", "dead", "cancelled"];
/// Redis discovery index of obligation keys (all scored 0, read by lex).
/// SQLite discovers the same keys by their prefix range.
const OWED: &str = "jobs:callback_owed";
const OWED_PREFIX: &str = "jobs:callback_owed:";
const KINDS: [&str; 3] = ["on_death", "on_complete", "on_success"];
type Record = HashMap<String, Value>;

pub(crate) fn owed_key(batch: &str, kind: &str) -> String {
    format!("{OWED_PREFIX}{batch}:{kind}")
}

fn parse_owed(key: &str) -> Option<(&str, &'static str)> {
    let (batch, kind) = key.strip_prefix(OWED_PREFIX)?.rsplit_once(':')?;
    let kind = KINDS.into_iter().find(|k| *k == kind)?;
    (!batch.is_empty()).then_some((batch, kind))
}

fn fired_field(kind: &str) -> String {
    format!("fired_{}", kind.trim_start_matches("on_"))
}

impl Store<'_> {
    fn owed_index(&mut self) {
        if self.redis.is_some() && !self.type_checks.contains(&OWED) {
            self.type_checks.push(OWED);
        }
    }
    /// No TTL: history and batch retention never discharge an obligation.
    fn owe(&mut self, key: &str, record: &Snapshot) -> R<()> {
        self.put(key, record)?;
        if self.redis.is_some() {
            self.owed_index();
            self.writes.cmd("ZADD").arg(OWED).arg(0).arg(key).ignore();
        }
        Ok(())
    }
    fn retire(&mut self, key: &str) -> R<()> {
        if let Some(conn) = self.sql {
            // An ignored delete must not let the callback publish twice.
            if conn
                .execute("DELETE FROM _kv WHERE key=?", [key])
                .map_err(err)?
                != 1
            {
                return Err(err(()));
            }
        } else {
            self.owed_index();
            self.writes
                .cmd("DEL")
                .arg(key)
                .arg(format!("{key}:__type"))
                .ignore();
            self.writes.cmd("ZREM").arg(OWED).arg(key).ignore();
        }
        Ok(())
    }
    /// Replace a value read in this transaction without changing its expiry.
    fn put_keep_ttl(&mut self, key: &str, value: &Value) -> R<()> {
        let next = self.snapshot(value)?;
        if let Some(conn) = self.sql {
            let rows = conn
                .execute(
                    "UPDATE _kv SET value=?,type=? WHERE key=?",
                    params![next.raw, next.kind, key],
                )
                .map_err(err)?;
            if rows != 1 {
                return Err(err(()));
            }
        } else {
            self.writes
                .cmd("SET")
                .arg(key)
                .arg(next.raw)
                .arg("KEEPTTL")
                .ignore()
                .del(format!("{key}:__type"))
                .ignore();
        }
        Ok(())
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
    /// Lifecycle transitions this transaction decided.
    decided: Vec<&'static str>,
    /// Obligations it recorded, published only after it commits.
    owed: Vec<String>,
}
impl Events {
    /// Call after the terminal transaction commits. A failed publication
    /// leaves the callback owed for worker recovery; the result stands.
    pub(in crate::stdlib::kv) fn emit(self, handle: &Value) {
        for event in self.decided {
            emit_job_event(event, &[("batch_id", Value::String(self.batch.clone()))]);
        }
        for key in self.owed {
            match publish(handle, &key) {
                Ok(Outcome::Corrupt) => report_corrupt(&key),
                Ok(_) => (),
                Err(error) => report_deferred(&key, &error),
            }
        }
    }
}

fn report_corrupt(key: &str) {
    eprintln!(
        "[ntnt] batch callback obligation {key:?} is unreadable; left in place for inspection"
    );
}

fn report_deferred(key: &str, error: &IntentError) {
    let (batch, kind) = parse_owed(key).unwrap_or((key, "callback"));
    eprintln!("[ntnt] batch '{batch}': {kind} callback is owed; publication deferred: {error}");
}

/// Record a callback this decision makes due. Nothing is marked fired until
/// publication; the record keeps the batch snapshot taken at the decision.
fn owe(
    store: &mut Store<'_>,
    events: &mut Events,
    meta: &Record,
    name: &'static str,
    event: &'static str,
) -> R<()> {
    events.decided.push(event);
    let batch = events.batch.clone();
    let id = format!("cb-{batch}-{name}");
    let fired = format!("jobs:batch:{batch}:fired:{name}");
    let owed = owed_key(&batch, name);
    let data = data_key(&id);
    let keys = [&fired, &owed, &data].map(|k| [k.clone(), format!("{k}:__type")]);
    store.prefetch(keys.as_flattened(), false)?;
    // Expired callback history does not revoke an existing dispatch decision.
    if matches!(meta.get(&fired_field(name)), Some(Value::Bool(true)))
        || store.flag(&fired)?
        || store.read(&owed)?.is_some()
        || store.read(&data)?.is_some()
    {
        return Ok(());
    }
    let mut payload = meta.clone();
    set_text(&mut payload, "batch_id", &batch);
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
    store.owe(&owed, &store.snapshot(&Value::Map(job))?)?;
    events.owed.push(owed);
    Ok(())
}

/// What one publication attempt found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Nothing owed: another publisher retired it, or it never existed.
    Absent,
    /// The obligation cannot be published as recorded. It stays in place.
    Corrupt,
    /// The callback job already existed. The obligation was retired without
    /// replacing it.
    Retired,
    Published,
}

/// Publish one owed callback: the callback job, its ready entry and the
/// fired receipt, and retire the obligation, in one guarded commit. A
/// repeated or competing attempt finds nothing owed.
pub(crate) fn publish(handle: &Value, key: &str) -> Result<Outcome> {
    let mut fired = None;
    let outcome = change(handle, |store| {
        fired = None;
        publish_in(store, key, &mut fired)
    })?;
    if let Some((batch, kind, id)) = fired {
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
                ("batch_id", Value::String(batch)),
                ("callback_type", Value::String(kind.into())),
                ("job_id", Value::String(id)),
            ],
        );
    }
    Ok(outcome)
}

fn publish_in(
    store: &mut Store<'_>,
    key: &str,
    published: &mut Option<(String, &'static str, String)>,
) -> R<Outcome> {
    let Some((batch, kind)) = parse_owed(key) else {
        return Ok(Outcome::Corrupt);
    };
    let id = format!("cb-{batch}-{kind}");
    let data = data_key(&id);
    let fired = format!("jobs:batch:{batch}:fired:{kind}");
    let root = format!("jobs:batch:{batch}");
    let keys = [key, &data, &fired, &root].map(|k| [k.to_owned(), format!("{k}:__type")]);
    store.prefetch(keys.as_flattened(), false)?;
    let Some(record) = store.read(key)? else {
        // Drop a stale discovery entry, if the record is still absent at commit.
        if store.redis.is_some() {
            store.owed_index();
            store.writes.cmd("ZREM").arg(OWED).arg(key).ignore();
        }
        return Ok(Outcome::Absent);
    };
    let Value::Map(job) = record.value() else {
        return Ok(Outcome::Corrupt);
    };
    let ready = match (
        text(&job, "id"),
        text(&job, "status"),
        text(&job, "pending_key"),
    ) {
        (Some(owner), Some("pending"), Some(ready))
            if owner == id && is_pending_key(ready) && ready.ends_with(&format!(":{id}")) =>
        {
            ready.to_owned()
        }
        _ => return Ok(Outcome::Corrupt),
    };
    let receipt = match store.read_value(&fired)? {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return Ok(Outcome::Corrupt),
    };
    store.retire(key)?;
    if receipt || store.read(&data)?.is_some() {
        // Never replace or requeue a callback job that already exists, even if
        // it has been claimed or finished since.
        if !receipt {
            store.put_for(&fired, &Value::Bool(true), OPEN_TTL)?;
        }
        return Ok(Outcome::Retired);
    }
    store.put(&data, &record)?;
    store.put(&ready, &store.snapshot(&Value::String(id.clone()))?)?;
    store.put_for(&fired, &Value::Bool(true), OPEN_TTL)?;
    // Batch metadata may already have expired; the receipt is authoritative.
    if let Some(Value::Map(mut meta)) = store.read_value(&root)? {
        meta.insert(fired_field(kind), Value::Bool(true));
        store.put_keep_ttl(&root, &Value::Map(meta))?;
    }
    *published = Some((batch.to_owned(), kind, id));
    Ok(Outcome::Published)
}

/// Each callback kind's `(kind, owed, fired)` state.
pub(crate) type CallbackFlags = [(&'static str, bool, bool); 3];

/// A batch's metadata with each callback's owed and fired state, from one
/// snapshot. Separate reads could straddle a publication and report a
/// callback as neither owed nor fired, or as both.
pub(crate) fn callback_snapshot(
    handle: &Value,
    batch: &str,
) -> Result<(Option<Value>, CallbackFlags)> {
    change(handle, |store| {
        // SQLite reads inside one transaction; Redis/Valkey recheck every
        // value read at commit and read again if one changed.
        store.fence = true;
        let meta = store.read_value(&format!("jobs:batch:{batch}"))?;
        let mut flags = [("", false, false); 3];
        for (slot, kind) in flags.iter_mut().zip(KINDS) {
            let owed = store.read(&owed_key(batch, kind))?.is_some();
            let fired = matches!(
                store.read_value(&format!("jobs:batch:{batch}:fired:{kind}"))?,
                Some(Value::Bool(true))
            );
            *slot = (kind, owed, fired);
        }
        Ok((meta, flags))
    })
}

/// One bounded publication pass over owed callbacks.
#[derive(Debug, Default)]
pub(crate) struct Dispatch {
    pub published: usize,
    pub deferred: usize,
    pub corrupt: usize,
    /// A full page was read; more obligations may follow the cursor.
    pub more: bool,
    pub first_problem: Option<String>,
}

/// Publish at most `limit` owed callbacks, in key order after `cursor`.
/// The cursor moves past entries that cannot be published, so one bad
/// record never holds up the rest; a short page wraps it to the start.
/// A failed publication ends the pass: an unavailable store costs one
/// failed write per pass, not one per waiting callback.
pub(crate) fn dispatch(
    handle: &Value,
    cursor: &mut Option<String>,
    limit: usize,
) -> Result<Dispatch> {
    let keys = owed_page(handle, cursor.as_deref(), limit)?;
    let mut pass = Dispatch {
        more: limit > 0 && keys.len() == limit,
        ..Dispatch::default()
    };
    let mut last = keys.last();
    for key in &keys {
        match publish(handle, key) {
            Ok(Outcome::Published) => pass.published += 1,
            Ok(Outcome::Absent | Outcome::Retired) => (),
            Ok(Outcome::Corrupt) => {
                pass.corrupt += 1;
                pass.first_problem
                    .get_or_insert_with(|| format!("{key:?} is unreadable"));
            }
            Err(error) => {
                pass.deferred += 1;
                pass.first_problem
                    .get_or_insert_with(|| format!("{key:?}: {error}"));
                pass.more = true;
                last = Some(key);
                break;
            }
        }
    }
    *cursor = if pass.more { last.cloned() } else { None };
    Ok(pass)
}

/// One page of obligation keys from an index range read; never a scan of
/// job history.
fn owed_page(handle: &Value, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let shared = get_sqlite_kv(handle)?;
            let db = shared.lock().map_err(conditional::error)?;
            let mut query = db
                .conn
                .prepare_cached(
                    "SELECT key FROM _kv WHERE key>? AND key<? \
                     AND (expires_at IS NULL OR expires_at>?) ORDER BY key LIMIT ?",
                )
                .map_err(conditional::error)?;
            let rows = query
                .query_map(
                    params![
                        after.unwrap_or(OWED_PREFIX),
                        format!("{OWED};"),
                        db.clock.now(),
                        i64::try_from(limit).unwrap_or(i64::MAX)
                    ],
                    |r| r.get(0),
                )
                .map_err(conditional::error)?;
            rows.collect::<std::result::Result<Vec<String>, _>>()
                .map_err(conditional::error)
        }
        KVBackend::Redis => conditional::redis_call(handle, |conn| {
            redis::cmd("ZRANGEBYLEX")
                .arg(OWED)
                .arg(after.map_or_else(|| "-".to_owned(), |key| format!("({key}")))
                .arg("+")
                .arg("LIMIT")
                .arg(0)
                .arg(limit)
                .query(conn)
        }),
    }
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
    keys.extend(keys.clone().iter().map(|k| format!("{k}:__type")));
    store.prefetch(&keys, false)?;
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
        owe(store, &mut events, &meta, "on_death", "batch.death")?;
    }
    if closing {
        owe(store, &mut events, &meta, "on_complete", "batch.complete")?;
        if outcome == "succeeded"
            && matches!((&meta["succeeded"], &meta["total"]), (Value::Int(a),Value::Int(b)) if a == b)
        {
            owe(store, &mut events, &meta, "on_success", "batch.succeeded")?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Record an obligation through the terminal path's own helper, without
    /// publishing it.
    fn owe_now(handle: &Value, batch: &str, kind: &'static str) {
        let meta: Record = HashMap::from([("status".into(), Value::String("complete".into()))]);
        change(handle, |store| {
            let mut events = Events {
                batch: batch.into(),
                ..Events::default()
            };
            owe(store, &mut events, &meta, kind, "batch.complete")?;
            assert_eq!(events.owed, [owed_key(batch, kind)]);
            Ok(())
        })
        .unwrap();
    }

    fn present(handle: &Value, key: &str) -> bool {
        !matches!(kv_get(handle, key).unwrap(), Value::Unit)
    }

    /// Write a record that no terminal write produced; Redis discovers it only
    /// through the index.
    fn plant(handle: &Value, key: &str, value: Value) {
        kv_set(handle, key, &value, None).unwrap();
        if get_backend_type(handle).unwrap() == KVBackend::Redis {
            conditional::redis_call(handle, |conn| {
                redis::cmd("ZADD")
                    .arg(OWED)
                    .arg(0)
                    .arg(key)
                    .query::<()>(conn)
            })
            .unwrap();
        }
    }

    #[test]
    fn sqlite_dispatch_is_bounded_and_moves_past_an_unreadable_obligation() {
        dispatch_contract(&open_kv("sqlite::memory:").unwrap());
    }

    #[test]
    #[ignore = "requires a disposable Redis database via NTNT_RETENTION_TEST_REDIS; run serially"]
    fn redis_dispatch_is_bounded_and_moves_past_an_unreadable_obligation() {
        let handle = open_kv(&std::env::var("NTNT_RETENTION_TEST_REDIS").unwrap()).unwrap();
        conditional::redis_call(&handle, |conn| redis::cmd("FLUSHDB").query::<()>(conn)).unwrap();
        dispatch_contract(&handle);
        // A stale index entry without its record is dropped, not published.
        let stale = owed_key("gone", "on_complete");
        conditional::redis_call(&handle, |conn| {
            redis::cmd("ZADD")
                .arg(OWED)
                .arg(0)
                .arg(&stale)
                .query::<()>(conn)
        })
        .unwrap();
        assert_eq!(publish(&handle, &stale).unwrap(), Outcome::Absent);
        let left: Vec<String> = conditional::redis_call(&handle, |conn| {
            redis::cmd("ZRANGE").arg(OWED).arg(0).arg(-1).query(conn)
        })
        .unwrap();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(!left.contains(&stale));
        assert!(!present(&handle, "jobs:data:cb-gone-on_complete"));
    }

    fn dispatch_contract(handle: &Value) {
        // Key order: a (unreadable), b and c (valid), z (an unknown kind).
        let unreadable = owed_key("a", "on_complete");
        plant(handle, &unreadable, Value::String("garbage".into()));
        owe_now(handle, "b", "on_complete");
        owe_now(handle, "c", "on_death");
        let unknown = format!("{OWED_PREFIX}z:on_retry");
        plant(handle, &unknown, Value::Int(1));
        let handle = handle.clone();
        let mut cursor = None;
        let pass = |cursor: &mut Option<String>| dispatch(&handle, cursor, 1).unwrap();
        let first = pass(&mut cursor);
        assert_eq!((first.published, first.corrupt, first.more), (0, 1, true));
        assert_eq!(cursor.as_deref(), Some(unreadable.as_str()));
        assert!(first.first_problem.unwrap().contains(&unreadable));
        for (batch, kind) in [("b", "on_complete"), ("c", "on_death")] {
            let next = pass(&mut cursor);
            assert_eq!((next.published, next.more), (1, true), "{batch}");
            assert!(!present(&handle, &owed_key(batch, kind)));
            assert!(present(&handle, &format!("jobs:data:cb-{batch}-{kind}")));
            assert!(matches!(
                kv_get(&handle, &format!("jobs:batch:{batch}:fired:{kind}")).unwrap(),
                Value::Bool(true)
            ));
        }
        let last = pass(&mut cursor);
        assert_eq!((last.published, last.corrupt, last.more), (0, 1, true));
        let end = pass(&mut cursor);
        assert_eq!((end.published, end.corrupt, end.more), (0, 0, false));
        assert_eq!(cursor, None, "a short page restarts from the first key");
        let wrapped = pass(&mut cursor);
        assert_eq!((wrapped.published, wrapped.corrupt), (0, 1));
        // Unreadable records stay for inspection; nothing was published twice.
        assert!(present(&handle, &unreadable) && present(&handle, &unknown));
        assert_eq!(
            kv_list(&handle, Some("jobs:pending:")).unwrap().len(),
            2,
            "one ready entry per published callback"
        );
        let all = dispatch(&handle, &mut None, 16).unwrap();
        assert_eq!((all.published, all.corrupt, all.more), (0, 2, false));
    }

    #[test]
    fn sqlite_failed_publication_ends_the_pass_and_the_next_resumes_after_it() {
        let handle = open_kv("sqlite::memory:").unwrap();
        for batch in ["b", "c", "d"] {
            owe_now(&handle, batch, "on_complete");
        }
        get_sqlite_kv(&handle)
            .unwrap()
            .lock()
            .unwrap()
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_c BEFORE INSERT ON _kv
                 WHEN NEW.key='jobs:data:cb-c-on_complete'
                 BEGIN SELECT RAISE(ABORT,'unavailable'); END",
            )
            .unwrap();
        // One failed write per pass, however many obligations wait behind it.
        let mut cursor = None;
        let first = dispatch(&handle, &mut cursor, 16).unwrap();
        assert_eq!((first.published, first.deferred, first.more), (1, 1, true));
        assert_eq!(cursor, Some(owed_key("c", "on_complete")));
        assert!(present(&handle, &owed_key("d", "on_complete")));
        let second = dispatch(&handle, &mut cursor, 16).unwrap();
        assert_eq!(
            (second.published, second.deferred, second.more),
            (1, 0, false)
        );
        assert_eq!(cursor, None);
        get_sqlite_kv(&handle)
            .unwrap()
            .lock()
            .unwrap()
            .conn
            .execute_batch("DROP TRIGGER reject_c")
            .unwrap();
        let third = dispatch(&handle, &mut cursor, 16).unwrap();
        assert_eq!((third.published, third.deferred), (1, 0));
        assert!(kv_list(&handle, Some(OWED_PREFIX)).unwrap().is_empty());
        assert_eq!(kv_list(&handle, Some("jobs:pending:")).unwrap().len(), 3);
    }

    #[test]
    fn sqlite_existing_callback_job_retires_its_obligation_unchanged() {
        let handle = open_kv("sqlite::memory:").unwrap();
        owe_now(&handle, "legacy", "on_success");
        // An older worker already published this callback, then it ran.
        let job = "jobs:data:cb-legacy-on_success";
        let done = Value::Map(HashMap::from([(
            "status".into(),
            Value::String("completed".into()),
        )]));
        kv_set(&handle, job, &done, None).unwrap();
        let before = conditional::read(&handle, job).unwrap();
        assert_eq!(
            publish(&handle, &owed_key("legacy", "on_success")).unwrap(),
            Outcome::Retired
        );
        assert_eq!(conditional::read(&handle, job).unwrap(), before);
        assert!(!present(&handle, &owed_key("legacy", "on_success")));
        assert!(kv_list(&handle, Some("jobs:pending:")).unwrap().is_empty());
        assert!(matches!(
            kv_get(&handle, "jobs:batch:legacy:fired:on_success").unwrap(),
            Value::Bool(true)
        ));
        assert_eq!(
            publish(&handle, &owed_key("legacy", "on_success")).unwrap(),
            Outcome::Absent
        );
    }
}
