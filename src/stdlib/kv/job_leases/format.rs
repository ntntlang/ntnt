//! The jobs namespace belongs to one storage protocol. Mixed writers are unsupported.
use super::*;

const MARKER: &str = "jobs:format";
const FORMAT: &str = "ntnt-jobs-v1";
pub(crate) const INCOMPATIBLE: &str = "incompatible job store: drain and back up the old queue with its original runtime (0.6.10 or earlier), then select a fresh store; do not copy job keys";

pub(crate) fn incompatible() -> IntentError {
    IntentError::runtime_error(INCOMPATIBLE)
}

// Validate before registration: even a brief registration allows an idle
// sweeper to keep the candidate alive and delete rows after rejection.
pub(in crate::stdlib::kv) fn sqlite(conn: &Connection, initialize: bool) -> Result<()> {
    // The marker and namespace must come from one snapshot. Another opener
    // may install the marker as soon as an empty read returns.
    let state = || {
        conn.query_row(
        "SELECT COALESCE((SELECT CASE WHEN value=?2 AND type='string' AND expires_at IS NULL THEN 1 ELSE -1 END
         FROM _kv WHERE key=?1), CASE WHEN EXISTS(SELECT 1 FROM _kv WHERE key GLOB 'jobs:*') THEN -1 ELSE 0 END)",
        params![MARKER,FORMAT], |row| row.get::<_,i64>(0)).map_err(conditional::error)
    };
    match state()? {
        1 => Ok(()),
        0 if !initialize => Ok(()),
        0 => {
            // The emptiness test and insert are one write, even on competing opens.
            conn.execute(
                "INSERT INTO _kv(key,value,type) SELECT ?1,?2,'string'
                WHERE NOT EXISTS (SELECT 1 FROM _kv WHERE key GLOB 'jobs:*')",
                params![MARKER, FORMAT],
            )
            .map_err(conditional::error)?;
            if state()? == 1 {
                Ok(())
            } else {
                Err(incompatible())
            }
        }
        _ => Err(incompatible()),
    }
}

// Cold monitoring needs reads only, never the writer's EVAL capability.
pub(in crate::stdlib::kv) fn redis(handle: &Value, initialize: bool) -> Result<()> {
    let compatible = conditional::redis_call(handle, |conn| {
        let marker = |c: &mut RedisSocket| -> R<Option<bool>> {
            let (value, ttl): (Option<Vec<u8>>, i64) =
                redis::pipe().get(MARKER).cmd("PTTL").arg(MARKER).query(c)?;
            Ok(value.map(|v| v == FORMAT.as_bytes() && ttl == -1))
        };
        if let Some(valid) = marker(conn)? {
            return Ok(valid);
        }
        // Only first open needs SCAN. Do not collect the keyspace or use
        // KEYS. A concurrent initializer publishes the marker before work.
        let mut cursor = 0u64;
        loop {
            let (next, keys): (u64, Vec<Vec<u8>>) = redis::cmd("SCAN")
                .cursor_arg(cursor)
                .arg("MATCH")
                .arg("jobs:*")
                .arg("COUNT")
                .arg(128)
                .query(conn)?;
            if !keys.is_empty() {
                return Ok(marker(conn)? == Some(true));
            }
            if next == 0 {
                break;
            }
            cursor = next;
        }
        if !initialize {
            return Ok(true);
        }
        let created: Option<String> = redis::cmd("SET")
            .arg(MARKER)
            .arg(FORMAT)
            .arg("NX")
            .query(conn)?;
        Ok(created.is_some() || marker(conn)? == Some(true))
    })?;
    if compatible {
        Ok(())
    } else {
        Err(incompatible())
    }
}

pub(crate) fn inspect(handle: &Value) -> Result<()> {
    match get_backend_type(handle)? {
        KVBackend::Redis => redis(handle, false),
        KVBackend::SQLite => {
            let db = get_sqlite_kv(handle)?;
            let db = db.lock().map_err(conditional::error)?;
            sqlite(&db.conn, false)
        }
    }
}
