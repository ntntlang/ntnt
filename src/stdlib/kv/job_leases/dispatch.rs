//! Secondary ready order. The original pending key and job are authoritative;
//! the index only identifies which pair a guarded claim should examine.
use super::*;

// Redis keeps both orders in the existing zero-score set. The namespaces
// are disjoint, so global claims keep using their jobs:pending: ranges and
// publishing an internal notification needs no new write authority.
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
    let due = text(data, "scheduled_at")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    expiration(data)
        .zip(cutoff.parse().ok())
        .is_some_and(|(at, now)| at.max(due) <= now)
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
        store.ready_index()?;
        if add {
            store
                .writes
                .cmd("ZADD")
                .arg(READY)
                .arg(0)
                .arg(member)
                .ignore();
        } else {
            store.writes.cmd("ZREM").arg(READY).arg(member).ignore();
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

fn publish(store: &mut Store<'_>, pending: &str, job: &Snapshot) -> R<()> {
    if let Value::Map(data) = job.value() {
        track(store, pending, &data, true)?;
    }
    Ok(())
}

impl Store<'_> {
    // Admission and recovery publish the same pair, including for internal
    // records created during batch settlement. Neither order is a receipt.
    pub(super) fn put_ready(&mut self, key: &str, owner: &str, primary: &Snapshot) -> R<()> {
        let ready = self.snapshot(&Value::String(owner.into()))?;
        self.put(key, &ready)?;
        if !is_pending_key(key) {
            return Ok(());
        }
        // New admissions must be decodable in the store's wrapped format.
        // Otherwise the global order could acknowledge a job no scoped
        // worker could ever discover. Legacy backfill cannot fix such rows.
        let Value::Map(data) = primary.value() else {
            return Err(err(()));
        };
        track(self, key, &data, true)
    }
}

pub(super) fn untrack(store: &mut Store<'_>, key: &str, old: Option<&Snapshot>) -> R<()> {
    if is_pending_key(key) {
        if let Some(Value::Map(data)) = old.map(Snapshot::value) {
            track(store, key, &data, false)?;
        }
    }
    Ok(())
}

pub(super) fn redis_chunk(
    conn: &mut redis::Connection,
    keys: &[String],
    sizes: &[usize],
    mut renew: impl FnMut(&mut redis::Connection) -> R<()>,
) -> R<usize> {
    // Primaries travel both ways as commit guards. Process oversized jobs
    // alone, and give the connection back after every chunk.
    if keys.len() != sizes.len() || keys.is_empty() {
        return Err(err(()));
    }
    let mut end = 1;
    let mut bytes = sizes[0];
    while end < keys.len() && end < CLAIM_WINDOW && bytes.saturating_add(sizes[end]) <= 1024 * 1024
    {
        bytes += sizes[end];
        end += 1;
    }
    let mut conflicts = 0;
    loop {
        renew(conn)?;
        let mut store = Store::redis(conn);
        if let Err(e) = backfill(&mut store, &keys[..end]) {
            // Only isolate wrong-type legacy inputs. A denied read, broken
            // connection or bad shared index must never mark the scan complete.
            if e.code() != Some("WRONGTYPE") {
                return Err(e);
            }
            if end > 1 {
                end = 1;
                continue;
            }
            eprintln!("[ntnt] ready index: skipped one wrong-type pending/primary pair; inspect the queue store");
            return Ok(1);
        }
        renew(store.redis.as_deref_mut().ok_or_else(|| err(()))?)?;
        match store.commit() {
            Ok(()) => return Ok(end),
            Err(e)
                if conditional::StorageFailure::from_redis(&e)
                    == conditional::StorageFailure::Conflict
                    && conflicts < 31 =>
            {
                conditional::record_redis_transaction_conflict();
                conflicts += 1;
            }
            Err(e) => return Err(e),
        }
    }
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

fn first(conn: &Connection, clock: ExpiryClock, lo: &str, hi: &str) -> R<Option<String>> {
    conn.prepare_cached(
        "SELECT key FROM _kv WHERE key>=? AND key<?
         AND (expires_at IS NULL OR expires_at>?) ORDER BY key LIMIT 1",
    )
    .map_err(err)?
    .query_row(params![lo, hi, clock.now()], |r| r.get(0))
    .optional()
    .map_err(err)
}

// Commit the cursor with each page so a keeper can renew between pages
// and another worker can resume. New writes already index themselves.
pub(super) fn sqlite_page(store: &mut Store<'_>) -> R<bool> {
    const CURSOR: &str = "jobs:dispatch_cursor:v1";
    if store.read(BUILT)?.is_some() {
        return Ok(true);
    }
    let conn = store.sql.ok_or_else(|| err(()))?;
    // Freeze the rowid horizon, not a key-order cutoff: later writes already
    // publish both orders. Page *before* filtering so even unrelated intervening
    // keys cannot turn a bounded writer transaction into an unbounded scan.
    let (ceiling, after): (i64, i64) = match store.read(CURSOR)? {
        Some(cursor) => serde_json::from_str(&cursor.raw).map_err(err)?,
        None => (
            conn.query_row("SELECT coalesce(max(rowid),0) FROM _kv", [], |r| r.get(0))
                .map_err(err)?,
            0,
        ),
    };
    let mut stmt = conn
        .prepare_cached(
            "SELECT rowid, key FROM _kv WHERE rowid>? AND rowid<=? ORDER BY rowid LIMIT ?",
        )
        .map_err(err)?;
    let page = stmt
        .query_map(params![after, ceiling, PAGE as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(err)?;
    let last = page.last().map(|row| row.0);
    let more = page.len() == PAGE && last.is_some_and(|row| row < ceiling);
    let keys: Vec<_> = page
        .into_iter()
        .map(|(_, key)| key)
        .filter(|k| is_pending_key(k))
        .collect();
    backfill(store, &keys)?;
    if more {
        let cursor =
            serde_json::to_string(&(ceiling, last.ok_or_else(|| err(()))?)).map_err(err)?;
        store.put(CURSOR, &store.snapshot(&Value::String(cursor))?)?;
        return Ok(false);
    }
    store.delete(CURSOR)?;
    store.put(BUILT, &store.snapshot(&Value::String("1".into()))?)?;
    Ok(true)
}

// Redis must compare the allowed queues in one read. A single seal can
// populate two queues between separate reads, making only its less urgent
// member visible to the selector. Do not guard every queue's pause timestamp:
// the claim guards the winning job and its pause state after this snapshot.
static HEADS: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
    redis::Script::new(
        r#"
local prefix, stop, low, high, now = ARGV[1], ARGV[2], ARGV[3], ARGV[4], ARGV[5]
local width, seed = tonumber(ARGV[6]), tonumber(ARGV[7])
local function range(a, b, n)
    return redis.call('ZRANGEBYLEX', KEYS[1], '['..a, '('..b, 'LIMIT', 0, n)
end
local best = {}
local function stream(base, gated)
    local lo = low
    while lo <= high do
        local page = range(base..lo..':', base..high..';', width)
        if not page[1] then return end
        local priority = string.sub(page[1], #base+1, #base+2)
        local found = false
        for _, member in ipairs(page) do
            local order = string.sub(member, #base+1)
            if string.sub(order,1,2) ~= priority then break end
            -- Timestamps are padded to 39 digits, never converted to doubles.
            if gated and string.sub(order,4,42) > now then break end
            if priority < high then high = priority; best = {} end
            best[#best+1] = {order, member}
            found = true
        end
        if found then
            table.sort(best, function(a,b) return a[1] < b[1] end)
            while #best > width do best[#best] = nil end
            return
        end
        -- Skip a whole not-yet-due priority rather than paging over jobs.
        lo = string.format('%02d',tonumber(priority)+1)
        if priority == high then return end
    end
end
local function visit(name, pause)
    local base = prefix..name..':'
    if redis.call('GET',pause) then
        stream(base..'x:',true)
    else
        stream(base..'i:',false)
        stream(base..'s:',true)
    end
end
if #ARGV > 7 then
    for i=8,#ARGV,2 do visit(ARGV[i], ARGV[i+1]) end
else
    -- Global fallback only: jump to the next distinct queue.
    local lo = prefix
    while true do
        local m = range(lo, stop, 1)[1]
        if not m then break end
        local name = string.match(string.sub(m,#prefix+1),'^([0-9a-f]*):')
        local raw = string.gsub(name, '..', function(pair) return string.char(tonumber(pair,16)) end)
        visit(name, 'jobs:paused:'..raw)
        lo = prefix..name..';'
    end
end
if #best == 0 then return {} end
local chosen = best[(seed % #best)+1]
return {string.sub(chosen[1],44), chosen[2]}
"#,
    )
});

pub(super) fn select(
    store: &mut Store<'_>,
    queues: Option<&[String]>,
    floor: &str,
    ceiling: &str,
    cutoff: &str,
    width: usize,
) -> R<Option<(String, String)>> {
    if queues.is_some_and(<[String]>::is_empty) {
        return Ok(None);
    }
    let priority = |s: &str| {
        s.strip_prefix("jobs:pending:")
            .and_then(|p| p.get(..2))
            .and_then(|s| s.parse::<u8>().ok())
    };
    let min = priority(floor).unwrap_or(0);
    let max = priority(ceiling).unwrap_or(99).min(99);
    let now = cutoff.parse::<u128>().map_err(err)?;
    if let Some(conn) = store.redis.as_deref_mut() {
        let mut command = HEADS.prepare_invoke();
        command
            .key(READY)
            .arg(PREFIX)
            .arg(END)
            .arg(format!("{min:02}"))
            .arg(format!("{max:02}"))
            .arg(format!("{now:039}"))
            .arg(width)
            .arg(rand::random::<u32>());
        for q in queues.unwrap_or_default() {
            command.arg(hex::encode(q)).arg(format!("jobs:paused:{q}"));
        }
        let result: Vec<String> = command.invoke(conn)?;
        return match result.as_slice() {
            [] => Ok(None),
            [key, member] if is_pending_key(key) => Ok(Some((key.clone(), member.clone()))),
            _ => Err(err(())),
        };
    }
    // SQLite has the same snapshot across all seeks within BEGIN IMMEDIATE.
    let conn = store.sql.ok_or_else(|| err(()))?;
    let clock = store.expiry_clock;
    let mut best: Option<(u8, u128, String, String)> = None;
    let mut visit = |queue: &str| -> R<()> {
        let held = paused(store, queue)?;
        let kinds: &[char] = if held { &['x'] } else { &['i', 's'] };
        for kind in kinds {
            let base = format!("{PREFIX}{}:{kind}:", hex::encode(queue));
            let high = best.as_ref().map_or(max, |b| b.0);
            let mut lower = min;
            while lower <= high {
                let lo = format!("{base}{lower:02}:");
                let hi = format!("{base}{high:02};");
                let Some(member) = first(conn, clock, &lo, &hi)? else {
                    break;
                };
                let mut fields = member[base.len()..].splitn(3, ':');
                let p: u8 = fields.next().ok_or_else(|| err(()))?.parse().map_err(err)?;
                let time: u128 = fields.next().ok_or_else(|| err(()))?.parse().map_err(err)?;
                if p < lower || p > high {
                    return Err(err(()));
                }
                if *kind != 'i' && time > now {
                    lower = p + 1;
                    continue;
                }
                let key = fields
                    .next()
                    .filter(|v| is_pending_key(v))
                    .ok_or_else(|| err(()))?
                    .to_owned();
                let candidate = (p, time, key, member);
                if best.as_ref().is_none_or(|b| candidate < *b) {
                    best = Some(candidate);
                }
                break;
            }
        }
        Ok(())
    };
    if let Some(names) = queues {
        for q in names {
            visit(q)?;
        }
    } else {
        let mut lo = PREFIX.to_owned();
        while let Some(member) = first(conn, clock, &lo, END)? {
            let (name, _) = member
                .strip_prefix(PREFIX)
                .and_then(|s| s.split_once(':'))
                .ok_or_else(|| err(()))?;
            let queue = String::from_utf8(hex::decode(name).map_err(err)?).map_err(err)?;
            visit(&queue)?;
            lo = format!("{PREFIX}{name};");
        }
    }
    Ok(best.map(|(_, _, key, member)| (key, member)))
}

pub(super) fn matches(member: &str, key: &str, data: &HashMap<String, Value>) -> bool {
    members(key, data).iter().any(|m| m == member)
}

pub(super) fn prune(store: &mut Store<'_>, member: &str) -> R<()> {
    change(store, member, false)
}
