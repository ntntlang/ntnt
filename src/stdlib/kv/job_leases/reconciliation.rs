//! Read-only discovery. Never take the claim path: even a failed claim can
//! initialize indexes or repair a pending entry.
use super::*;

const PAGE: usize = 64;
const PREFIX: &str = "jobs:data:";

pub(crate) enum ReadError {
    InvalidCursor,
    Unavailable,
}
impl From<IntentError> for ReadError {
    fn from(_: IntentError) -> Self {
        Self::Unavailable
    }
}
type Read<T> = std::result::Result<T, ReadError>;

pub(crate) struct Page {
    pub ids: Vec<String>,
    pub next: Option<String>,
}

/// A cursor continues a scan, not a snapshot. In particular Redis may
/// return an empty page with a nonzero cursor, or repeat keys across pages.
pub(crate) fn page(handle: &Value, cursor: Option<&str>) -> Read<Page> {
    let invalid = || ReadError::InvalidCursor;
    let (keys, next) = match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let shared = get_sqlite_kv(handle)?;
            let db = wait_for_lock(&shared)?;
            // Bound examined rows, even when there are no matching jobs.
            // New arrivals cannot extend an in-progress walk indefinitely.
            let (after, end): (i64, i64) = match cursor {
                Some(s) => {
                    let (a, b) = s
                        .strip_prefix("s:")
                        .and_then(|c| c.split_once(':'))
                        .ok_or_else(invalid)?;
                    let a = a.parse().map_err(|_| invalid())?;
                    let b = b.parse().map_err(|_| invalid())?;
                    if a <= 0 || b <= a {
                        return Err(invalid());
                    }
                    (a, b)
                }
                None => (
                    0,
                    db.conn
                        .query_row("SELECT coalesce(max(rowid),0) FROM _kv", [], |r| r.get(0))
                        .map_err(conditional::error)?,
                ),
            };
            let sql = "SELECT rowid,key FROM _kv WHERE rowid>? AND rowid<=? ORDER BY rowid LIMIT ?";
            let mut stmt = db.conn.prepare_cached(sql).map_err(conditional::error)?;
            let mut rows = stmt
                .query_map(params![after, end, PAGE as i64 + 1], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(conditional::error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(conditional::error)?;
            let next = if rows.len() > PAGE {
                rows.pop();
                Some(format!("s:{}:{end}", rows[PAGE - 1].0))
            } else {
                None
            };
            (rows.into_iter().map(|(_, k)| k).collect::<Vec<_>>(), next)
        }
        KVBackend::Redis => {
            let start: u64 = match cursor {
                None => 0,
                Some(c) => c
                    .strip_prefix("r:")
                    .and_then(|s| s.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(invalid)?,
            };
            let (pos, mut keys): (u64, Vec<String>) = conditional::redis_call(handle, |conn| {
                redis::cmd("SCAN")
                    .cursor_arg(start)
                    .arg("MATCH")
                    .arg("jobs:data:*")
                    .arg("COUNT")
                    .arg(PAGE)
                    .query(conn)
            })?;
            keys.retain(|k| !k.ends_with(":__type"));
            keys.sort_unstable();
            keys.dedup();
            (keys, (pos != 0).then(|| format!("r:{pos}")))
        }
    };
    let ids = keys
        .into_iter()
        .filter_map(|key| key.strip_prefix(PREFIX).map(str::to_owned))
        .collect();
    Ok(Page { ids, next })
}

// Keep per-record decoding failures separate from storage failure. The job
// may belong to a different queue even when its lease cannot be decoded.
type Record = std::result::Result<Option<Snapshot>, ()>;
pub(crate) struct Pair {
    pub primary: Record,
    pub lease: Record,
    pub ownership_marker: bool,
}

/// Read an attempt and its lease together. A worker finishing between
/// independent reads could otherwise look like an abandoned execution.
pub(crate) fn pair(handle: &Value, id: &str) -> Result<Pair> {
    read_pair(handle, id, true)
}

// Aggregate status needs the same atomic pair but never issues resolution
// observations. Do not require permission to inspect ownership markers.
pub(crate) fn status_pair(handle: &Value, id: &str) -> Result<Pair> {
    read_pair(handle, id, false)
}

fn read_pair(handle: &Value, id: &str, markers: bool) -> Result<Pair> {
    let primary = data_key(id);
    let lease = lease_key(id);
    let active = format!("jobs:active:{id}");
    let auth = auth_key(id);
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let shared = get_sqlite_kv(handle)?;
            let db = wait_for_lock(&shared)?;
            let mut stmt = db
                .conn
                .prepare_cached(
                    "SELECT key, value, type FROM _kv WHERE key IN (?1, ?2, ?3, ?4)
                 AND (expires_at IS NULL OR expires_at > ?5)",
                )
                .map_err(conditional::error)?;
            let mut rows = stmt
                .query(params![
                    primary,
                    lease,
                    markers.then_some(&active),
                    markers.then_some(&auth),
                    db.clock.now()
                ])
                .map_err(conditional::error)?;
            let mut pair = Pair {
                primary: Ok(None),
                lease: Ok(None),
                ownership_marker: false,
            };
            while let Some(row) = rows.next().map_err(conditional::error)? {
                let key: String = row.get(0).map_err(conditional::error)?;
                if key == active || key == auth {
                    pair.ownership_marker = true;
                    continue;
                }
                let record = match (row.get::<_, String>(1), row.get::<_, String>(2)) {
                    (Ok(raw), Ok(kind)) => Ok(Some(Snapshot {
                        raw,
                        kind: Some(kind),
                        redis: false,
                    })),
                    _ => Err(()), // e.g. a BLOB where a text value is required
                };
                if key == primary {
                    pair.primary = record;
                } else {
                    pair.lease = record;
                }
            }
            Ok(pair)
        }
        KVBackend::Redis => {
            // GET, not MGET: a wrong-type lease is not an absent lease.
            // Reserve an integer for a malformed field. Permission errors
            // must fail the request, never masquerade as missing records.
            const READ: &str = r#"#!lua flags=no-writes
                local fields = {}
                for i = 1, 4 do
                    local v = redis.pcall('GET', KEYS[i])
                    if type(v) == 'table' and v.err then
                        if not string.match(v.err, '^WRONGTYPE') then return v end
                        v = 0
                    end
                    fields[i] = v
                end
                fields[5] = #KEYS == 6 and redis.call('EXISTS', KEYS[5], KEYS[6]) or 0
                return fields
            "#;
            let fields: Vec<redis::Value> = conditional::redis_call(handle, |conn| {
                let mut read = |verb: &str| {
                    let mut cmd = redis::cmd(verb);
                    cmd.arg(READ)
                        .arg(if markers { 6 } else { 4 })
                        .arg(&primary)
                        .arg(format!("{primary}:__type"))
                        .arg(&lease)
                        .arg(format!("{lease}:__type"));
                    if markers {
                        cmd.arg(&active).arg(&auth);
                    }
                    cmd.query(conn)
                };
                if markers {
                    return read("EVAL_RO");
                }
                // Status roles may grant EVAL only for the zero-key probe
                // and backlog and EVAL_RO for job keys. The script itself
                // forbids writes. Never retry an ambiguous network failure.
                match read("EVAL") {
                    Err(e)
                        if conditional::StorageFailure::from_redis(&e)
                            == conditional::StorageFailure::Permission =>
                    {
                        read("EVAL_RO")
                    }
                    result => result,
                }
            })?;
            let [raw, kind, lock, lock_kind, markers] =
                fields.try_into().map_err(conditional::error)?;
            Ok(Pair {
                primary: redis_record(raw, kind),
                lease: redis_record(lock, lock_kind),
                ownership_marker: redis::from_redis_value::<i64>(&markers)
                    .map_err(conditional::error)?
                    != 0,
            })
        }
    }
}

// The pending key comes from the decoded primary. Check only that key,
// only for otherwise eligible attempts. Commit still rechecks every guard.
pub(crate) fn pending(handle: &Value, key: &str) -> Result<bool> {
    if !is_pending_key(key) {
        return Ok(false);
    }
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let shared = get_sqlite_kv(handle)?;
            let db = wait_for_lock(&shared)?;
            db.has(key)
        }
        KVBackend::Redis => {
            conditional::redis_call(handle, |conn| redis::cmd("EXISTS").arg(key).query(conn))
        }
    }
}

fn redis_record(raw: redis::Value, hint: redis::Value) -> Record {
    let decode = |field| match field {
        redis::Value::Nil => Ok(None),
        redis::Value::BulkString(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| ()),
        _ => Err(()),
    };
    let Some(raw) = decode(raw)? else {
        return Ok(None);
    };
    Ok(Some(Snapshot {
        raw,
        kind: decode(hint)?,
        redis: true,
    }))
}
