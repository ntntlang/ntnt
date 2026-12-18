//! Secondary ready order. The original pending key and job are authoritative;
//! the index only identifies which pair a guarded claim should examine.
use super::*;

pub(super) const INDEX: &str = "jobs:dispatch:v1";
const PREFIX: &str = "jobs:dispatch:v1:";
const END: &str = "jobs:dispatch:v1;";
const BUILT: &str = "jobs:dispatch_initialized:v1";
const PAGE: usize = 128;

pub(super) fn paused(store: &mut Store<'_>, queue: &str) -> R<bool> {
    Ok(store.read(&format!("jobs:paused:{queue}"))?.is_some())
}

fn expiration(data: &HashMap<String, Value>) -> Option<u128> {
    let Value::Int(seconds) = data.get("expires")? else {
        return None;
    };
    if *seconds <= 0 {
        return None;
    }
    text(data, "created_at")?
        .parse::<u128>()
        .ok()?
        .checked_add(*seconds as u128 * 1_000_000_000)
}

pub(super) fn expired(data: &HashMap<String, Value>, cutoff: &str) -> bool {
    expiration(data)
        .zip(cutoff.parse().ok())
        .is_some_and(|(at, now)| at <= now)
}

// The kind precedes priority so a single seek can skip all later schedules
// at one priority. Encode queue names, never parse them as key delimiters.
fn members(key: &str, data: &HashMap<String, Value>) -> Vec<String> {
    let Some((priority, rest)) = key
        .strip_prefix("jobs:pending:")
        .and_then(|s| s.split_once(':'))
    else {
        return vec![];
    };
    let Some((time, _)) = rest.split_once(':') else {
        return vec![];
    };
    let queue = hex::encode(text(data, "queue").unwrap_or_default());
    let marked = time.strip_prefix('s');
    let Some(order) = marked.unwrap_or(time).parse::<u128>().ok() else {
        return vec![];
    };
    // Legacy schedules can carry an unmarked numeric key. A later
    // manual retry after the schedule still orders by its new key.
    let scheduled = text(data, "scheduled_at").and_then(|s| s.parse::<u128>().ok());
    let due = scheduled.unwrap_or(0);
    let (kind, at) = if marked.is_some() || scheduled.is_some_and(|due| due >= order) {
        ('s', order.max(due))
    } else {
        ('i', order)
    };
    // enqueue_in accepts i64 seconds. Use the full u128 width for the
    // secondary order so very distant schedules cannot sort before due ones.
    let member = |kind: char, at: u128| format!("{PREFIX}{queue}:{kind}:{priority}:{at:039}:{key}");
    let mut entries = vec![member(kind, at)];
    // Paused queues can still expire due work behind a non-expiring head.
    if let Some(expiry) = expiration(data) {
        let at = expiry
            .max(due)
            .max(if marked.is_some() { order } else { 0 });
        entries.push(member('x', at));
    }
    entries
}

fn change(store: &mut Store<'_>, member: &str, add: bool) -> R<()> {
    if store.sql.is_some() {
        if add {
            let value = store.snapshot(&Value::String(String::new()))?;
            store.put(member, &value)?;
        } else {
            store.delete(member)?;
        }
    } else {
        if !store.type_checks.contains(&INDEX) {
            store.type_checks.push(INDEX);
        }
        if add {
            store
                .writes
                .cmd("ZADD")
                .arg(INDEX)
                .arg(0)
                .arg(member)
                .ignore();
        } else {
            store.writes.cmd("ZREM").arg(INDEX).arg(member).ignore();
        }
    }
    Ok(())
}

pub(super) fn track(
    store: &mut Store<'_>,
    key: &str,
    data: &HashMap<String, Value>,
    add: bool,
) -> R<()> {
    for member in members(key, data) {
        change(store, &member, add)?;
    }
    Ok(())
}

pub(super) fn publish(store: &mut Store<'_>, pending: &str, job: &Snapshot) -> R<()> {
    if let Value::Map(data) = job.value() {
        track(store, pending, &data, true)?;
    }
    Ok(())
}

pub(super) fn replace(
    store: &mut Store<'_>,
    old: Option<&Snapshot>,
    next: &Snapshot,
    remove: &[String],
    pending: Option<&str>,
) -> R<()> {
    if remove.iter().any(|key| is_pending_key(key)) {
        if let Some(Value::Map(data)) = old.map(Snapshot::value) {
            for key in remove.iter().filter(|k| is_pending_key(k)) {
                track(store, key, &data, false)?;
            }
        }
    }
    if let Some(key) = pending {
        publish(store, key, next)?;
    }
    Ok(())
}

// Backfill only canonical readiness, never retained history. Redis guards the
// primary and pending values against claims and cancellations during migration.
pub(super) fn backfill(store: &mut Store<'_>, keys: &[String]) -> R<()> {
    let mut reads = Vec::new();
    for key in keys {
        if let Some((_, id)) = key.rsplit_once(':') {
            let primary = data_key(id);
            reads.extend([
                key.clone(),
                format!("{key}:__type"),
                format!("{primary}:__type"),
                primary,
            ]);
        }
    }
    store.prefetch(&reads, false)?;
    for key in keys {
        let Some(Value::String(id)) = store.read(key)?.map(|v| v.value()) else {
            continue;
        };
        if let Some(job) = store.read(&data_key(&id))? {
            publish(store, key, &job)?;
        }
    }
    Ok(())
}

fn range(store: &mut Store<'_>, lo: &str, hi: &str, limit: usize) -> R<Vec<String>> {
    if let Some(conn) = store.sql {
        let mut statement = conn.prepare_cached("SELECT key FROM _kv WHERE key>=? AND key<? AND (expires_at IS NULL OR expires_at>?) ORDER BY key LIMIT ?").map_err(err)?;
        let rows = statement
            .query_map(
                params![lo, hi, store.expiry_clock.now(), limit as i64],
                |r| r.get(0),
            )
            .map_err(err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(err)
    } else {
        redis::cmd("ZRANGEBYLEX")
            .arg(INDEX)
            .arg(format!("[{lo}"))
            .arg(format!("({hi}"))
            .arg("LIMIT")
            .arg(0)
            .arg(limit)
            .query(store.redis.as_deref_mut().ok_or_else(|| err(()))?)
    }
}

fn build_sqlite(store: &mut Store<'_>) -> R<()> {
    if store.read(BUILT)?.is_some() {
        return Ok(());
    }
    let mut lo = String::from("jobs:pending:");
    loop {
        let page = range(store, &lo, "jobs:pending;", PAGE)?;
        backfill(store, &page)?;
        if page.len() < PAGE {
            break;
        }
        lo = format!("{}\0", page.last().unwrap());
    }
    let marker = store.snapshot(&Value::String("1".into()))?;
    store.put(BUILT, &marker)
}

struct Candidate {
    priority: u8,
    time: u128,
    key: String,
    member: String,
}

// No scan of skipped jobs: one immediate seek, at most one seek per
// priority for a scheduled (or paused-expiration) stream plus exhaustion.
fn heads(
    store: &mut Store<'_>,
    queue: &str,
    min: u8,
    max: u8,
    now: u128,
    width: usize,
) -> R<Vec<Candidate>> {
    let kinds: &[char] = if paused(store, queue)? {
        &['x']
    } else {
        &['i', 's']
    };
    let mut result = Vec::new();
    for kind in kinds {
        let prefix = format!("{PREFIX}{}:{kind}:", hex::encode(queue));
        let mut lower = min;
        while lower <= max {
            let page = range(
                store,
                &format!("{prefix}{lower:02}:"),
                &format!("{prefix}{max:02};"),
                width,
            )?;
            let mut first = None;
            let mut advance = None;
            for member in page {
                let mut fields = member
                    .strip_prefix(&prefix)
                    .ok_or_else(|| err(()))?
                    .splitn(3, ':');
                let priority: u8 = fields.next().ok_or_else(|| err(()))?.parse().map_err(err)?;
                if priority < lower || priority > max {
                    return Err(err(()));
                }
                if *first.get_or_insert(priority) != priority {
                    break;
                }
                let time = fields
                    .next()
                    .ok_or_else(|| err(()))?
                    .parse::<u128>()
                    .map_err(err)?;
                if *kind != 'i' && time > now {
                    if !result.iter().any(|c: &Candidate| c.priority == priority) {
                        advance = Some(priority + 1);
                    }
                    break;
                }
                let key = fields
                    .next()
                    .filter(|k| is_pending_key(k))
                    .ok_or_else(|| err(()))?
                    .to_owned();
                result.push(Candidate {
                    priority,
                    time,
                    key,
                    member,
                });
            }
            let Some(n) = advance else { break };
            lower = n;
        }
    }
    Ok(result)
}

pub(super) fn select(
    store: &mut Store<'_>,
    queues: Option<&[String]>,
    floor: &str,
    ceiling: &str,
    cutoff: &str,
    width: usize,
) -> R<Option<(String, String)>> {
    if store.sql.is_some() {
        build_sqlite(store)?;
    }
    let priority = |s: &str| {
        s.strip_prefix("jobs:pending:")
            .and_then(|p| p.get(..2))
            .and_then(|s| s.parse::<u8>().ok())
    };
    let min = priority(floor).unwrap_or(0);
    let max = priority(ceiling).unwrap_or(99).min(99);
    let now = cutoff.parse::<u128>().map_err(err)?;
    let mut candidates = Vec::new();
    let mut visit = |store: &mut Store<'_>, queue: &str| -> R<()> {
        candidates.extend(heads(store, queue, min, max, now, width)?);
        candidates.sort_unstable_by(|a, b| {
            (a.priority, a.time, &a.key).cmp(&(b.priority, b.time, &b.key))
        });
        candidates.truncate(width);
        Ok(())
    };
    if let Some(names) = queues {
        for queue in names {
            visit(store, queue)?;
        }
    } else {
        // Only needed if the unrestricted head was paused. Seek directly
        // past each queue, including all of its scheduled or paused backlog.
        let mut lo = PREFIX.to_owned();
        while let Some(member) = range(store, &lo, END, 1)?.pop() {
            let (name, _) = member
                .strip_prefix(PREFIX)
                .and_then(|s| s.split_once(':'))
                .ok_or_else(|| err(()))?;
            let queue = String::from_utf8(hex::decode(name).map_err(err)?).map_err(err)?;
            visit(store, &queue)?;
            lo = format!("{PREFIX}{name};");
        }
    }
    let Some(first) = candidates.first() else {
        return Ok(None);
    };
    let count = candidates
        .iter()
        .take_while(|c| c.priority == first.priority)
        .count();
    let chosen = candidates.swap_remove(rand::random::<u32>() as usize % count);
    Ok(Some((chosen.key, chosen.member)))
}

pub(super) fn matches(member: &str, key: &str, data: &HashMap<String, Value>) -> bool {
    members(key, data).iter().any(|m| m == member)
}

pub(super) fn prune(store: &mut Store<'_>, member: &str) -> R<()> {
    change(store, member, false)
}
