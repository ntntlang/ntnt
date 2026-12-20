//! Older batches keep separate counters and a bare uniqueness owner. Order
//! membership with the last pending decrement, not the later callback marker.
use super::*;

const RETENTION: i64 = 30 * 24 * 3600;

struct Candidate<'a> {
    batch: &'a str,
    id: &'a str,
    unique: Option<(&'a str, i64)>,
}

enum Decision {
    Reject(&'static str),
    Duplicate(String),
    Add {
        pending: i64,
        total: i64,
        seed: bool,
    },
}

fn integer(s: &Snapshot) -> Option<i64> {
    if s.redis {
        // Dynamic JSON decoding also accepts a malformed map with scalar v.
        // A counter must have an integer tag or be a legacy decimal.
        if let Ok(n) = s.raw.parse() {
            return matches!(s.kind.as_deref(), None | Some("int")).then_some(n);
        }
        let envelope: serde_json::Value = serde_json::from_str(&s.raw).ok()?;
        if envelope.get("__ntnt_t")?.as_str()? != "int" {
            return None;
        }
        envelope.get("v")?.as_i64()
    } else {
        match s.value() {
            Value::Int(n) => Some(n),
            _ => None,
        }
    }
}

// Mirror a normal KV read, except that every value used (including an
// absent key or a necessary type hint) is guarded at publication. Envelopes
// are self-describing; they do not require access to an unrelated side key.
fn read(store: &mut Store<'_>, key: &str) -> R<Option<Snapshot>> {
    if store.sql.is_some() {
        return store.read(key);
    }
    let Some(raw) = store.raw(key)? else {
        return Ok(None);
    };
    let kind = if decode_envelope(&raw).is_some() {
        None
    } else {
        store.raw(&format!("{key}:__type"))?
    };
    Ok(Some(Snapshot {
        raw,
        kind,
        redis: true,
    }))
}

// Keep ordinary caller waits for legacy reads. Avoid MGET (wrong type looks
// absent) and best-effort hints (a failed lookup is not an untyped integer).
fn observe_redis<T>(handle: &Value, read: impl FnOnce(&mut Store<'_>) -> R<T>) -> Result<T> {
    let shared = get_redis_kv(handle)?;
    let mut db = shared.lock().map_err(conditional::error)?;
    if db.reconnecting {
        return Err(conditional::StorageFailure::Connection.intent());
    }
    db.conn.begin()?;
    read(&mut Store::redis(&mut db.conn)).map_err(conditional::error)
}

pub(crate) fn legacy_total(handle: &Value, key: &str) -> Result<Option<i64>> {
    let row = match get_backend_type(handle)? {
        KVBackend::SQLite => conditional::read(handle, key)?,
        KVBackend::Redis => observe_redis(handle, |store| read(store, key))?,
    };
    row.map(|s| {
        integer(&s)
            .filter(|n| *n > 0)
            .ok_or_else(|| IntentError::runtime_error("invalid batch total"))
    })
    .transpose()
}

// A released bare owner is replaced by the publication itself. Never delete
// it on the strength of an earlier read, or accept the reservation alone.
fn prior(store: &mut Store<'_>, batch: &str, key: &str) -> R<Option<Decision>> {
    let Some(owner) = read(store, key)? else {
        return Ok(None);
    };
    let unknown = Some(Decision::Reject(
        "prior job admission unconfirmed; inspect before retrying",
    ));
    let Value::String(id) = owner.value() else {
        return Ok(unknown);
    };
    let Some(record) = read(store, &data_key(&id))? else {
        let done = read(store, &format!("jobs:batch:{batch}:done:{id}"))?;
        return if matches!(done.map(|s| s.value()), Some(Value::Bool(true))) {
            Ok(Some(Decision::Duplicate(id)))
        } else {
            Ok(unknown)
        };
    };
    let Value::Map(data) = record.value() else {
        return Ok(unknown);
    };
    if text(&data, "id") != Some(&id)
        || text(&data, "batch_id") != Some(batch)
        || text(&data, "dedup_key") != Some(key)
    {
        return Ok(unknown);
    }
    match text(&data, "status") {
        Some("cancelled")
            if matches!(
                text(&data, "execution_phase"),
                Some("executing" | "outcome_unknown")
            ) =>
        {
            Ok(unknown)
        }
        Some("dead" | "expired" | "cancelled") => Ok(None),
        Some(_) => Ok(Some(Decision::Duplicate(id))),
        None => Ok(unknown),
    }
}

impl Candidate<'_> {
    fn observe(&self, store: &mut Store<'_>) -> R<Decision> {
        let key = format!("jobs:batch:{}", self.batch);
        let Some(Value::Map(meta)) = read(store, &key)?.map(|s| s.value()) else {
            return Ok(Decision::Reject("not found or expired"));
        };
        if meta.contains_key(batch::VERSION) || text(&meta, "id") != Some(self.batch) {
            return Ok(Decision::Reject("batch identity or format changed"));
        }
        match text(&meta, "status") {
            Some("sealing" | "sealed") => (),
            Some("complete") => return Ok(Decision::Reject("is complete")),
            _ => {
                return Ok(Decision::Reject(
                    "dynamic adds only allowed for sealing/sealed batches",
                ))
            }
        }
        // The closer uses SET NX: even a false or malformed marker precludes closing again.
        if read(store, &format!("{key}:closed"))?.is_some() {
            return Ok(Decision::Reject("is closing"));
        }
        let p = read(store, &format!("{key}:counter:pending"))?;
        let Some(pending) = p.as_ref().and_then(integer).filter(|n| *n > 0) else {
            return Ok(Decision::Reject("is closing or has no valid pending count"));
        };
        let counter = read(store, &format!("{key}:counter:total"))?;
        let total = match &counter {
            Some(s) => integer(s),
            None => match meta.get("total") {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            },
        };
        let Some(total) = total.filter(|n| *n >= pending) else {
            return Ok(Decision::Reject("total counter invalid"));
        };
        if let Some((name, _)) = self.unique {
            if let Some(decision) = prior(store, self.batch, name)? {
                return Ok(decision);
            }
        }
        let Some(total) = total.checked_add(1) else {
            return Ok(Decision::Reject("total counter overflow"));
        };
        Ok(Decision::Add {
            pending: pending + 1,
            total,
            seed: counter.is_none(),
        })
    }

    fn publish(
        &self,
        store: &mut Store<'_>,
        decision: &Decision,
        ready: &str,
        next: &Snapshot,
    ) -> R<()> {
        let Decision::Add {
            pending,
            total,
            seed,
        } = *decision
        else {
            return Ok(());
        };
        store.prefetch(&job_keys(self.id, Some(ready)), false)?;
        let prefix = format!("jobs:batch:{}:counter", self.batch);
        update(store, &format!("{prefix}:pending"), pending, false)?;
        update(store, &format!("{prefix}:total"), total, seed)?;
        insert(store, &data_key(self.id), self.id, ready, next)?;
        if let Some((key, ttl)) = self.unique {
            if store.redis.is_some() {
                store
                    .writes
                    .cmd("SET")
                    .arg(key)
                    .arg(self.id)
                    .arg("EX")
                    .arg(ttl);
            } else {
                let owner = store.snapshot(&Value::String(self.id.into()))?;
                store.put_with_ttl(key, &owner, Some(ttl))?;
            }
        }
        Ok(())
    }
}

fn update(store: &mut Store<'_>, key: &str, count: i64, seed: bool) -> R<()> {
    let value = store.snapshot(&Value::Int(count))?;
    if let Some(db) = store.sql {
        if seed {
            return store.put_with_ttl(key, &value, Some(RETENTION));
        }
        let rows = db
            .execute(
                "UPDATE _kv SET value=? WHERE key=? AND type='int'
            AND (expires_at IS NULL OR expires_at>?)",
                params![value.raw, key, store.expiry_clock.now()],
            )
            .map_err(err)?;
        if rows != 1 {
            return Err(err(()));
        }
    } else {
        store.writes.cmd("SET").arg(key).arg(value.raw);
        if seed {
            store.writes.arg("EX").arg(RETENTION);
        } else {
            store.writes.arg("KEEPTTL");
        }
    }
    Ok(())
}

pub(crate) fn admit_legacy(
    handle: &Value,
    batch: &str,
    id: &str,
    unique: Option<(&str, i64)>,
    prepare: impl Fn() -> Result<(String, Snapshot)>,
) -> Result<Option<String>> {
    if unique.is_some_and(|(_, ttl)| !(1..=i64::MAX / 2000).contains(&ttl)) {
        return Err(IntentError::runtime_error("invalid job uniqueness TTL"));
    }
    let candidate = Candidate { batch, id, unique };
    let decision = match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let (ready, next) = prepare()?;
            guarded_write(
                handle,
                |store| {
                    // Treat every expiry, including a reservation expiring with
                    // its summary, as of one instant under the writer lock.
                    store.expiry_clock.fixed = Some(store.expiry_clock.now());
                    let decision = candidate.observe(store)?;
                    candidate.publish(store, &decision, &ready, &next)?;
                    Ok(decision)
                },
                &mut false,
            )?
        }
        KVBackend::Redis => {
            let mut conflicts = 0;
            loop {
                // Only a definite conflict can start another observation. Keep
                // duplicate proof, including the read-only fence, on ordinary waits.
                let (decision, fenced, cache, guards) = observe_redis(handle, |reads| {
                    let decision = candidate.observe(reads)?;
                    let fenced = if matches!(decision, Decision::Duplicate(_)) {
                        reads.fence = true;
                        reads.try_commit(&mut false)?
                    } else {
                        false
                    };
                    Ok((
                        decision,
                        fenced,
                        std::mem::take(&mut reads.cache),
                        std::mem::take(&mut reads.guards),
                    ))
                })?;
                if fenced || matches!(decision, Decision::Reject(_)) {
                    break decision;
                }
                if matches!(decision, Decision::Add { .. }) {
                    // Start age and ready ordering after the ordinary reads.
                    // An acknowledged conflict did not publish that timestamp.
                    let (ready, next) = prepare()?;
                    let mut uncertain = false;
                    let committed = conditional::redis_call(handle, |conn| {
                        let mut store = Store::redis(conn);
                        store.cache.clone_from(&cache);
                        store.guards.clone_from(&guards);
                        candidate.publish(&mut store, &decision, &ready, &next)?;
                        store.try_commit(&mut uncertain)
                    });
                    if uncertain {
                        // A bare owner is not an independent receipt. Never resend.
                        return confirm(handle, id, None);
                    }
                    if committed? {
                        break decision;
                    }
                }
                conflicts += 1;
                if conflicts == 32 {
                    return Err(conditional::StorageFailure::Conflict.intent());
                }
            }
        }
    };
    match decision {
        Decision::Reject(why) => Err(IntentError::runtime_error(format!("batch '{batch}' {why}"))),
        Decision::Duplicate(owner) => Ok(Some(owner)),
        Decision::Add { .. } => Ok(None),
    }
}
#[test]
fn only_legacy_decimals_and_integer_envelopes_are_counts() {
    let parse = |raw: &str| {
        integer(&Snapshot {
            raw: raw.into(),
            kind: None,
            redis: true,
        })
    };
    assert_eq!(parse("1"), Some(1));
    assert_eq!(parse(r#"{"__ntnt_t":"int","v":1}"#), Some(1));
    assert_eq!(parse(r#"{"__ntnt_t":"map","v":1}"#), None);
}
