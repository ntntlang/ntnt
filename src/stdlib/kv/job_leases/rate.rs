//! Rate counters belong to the current and previous windows only. A charge
//! can outlive its acknowledgement, so expiry must be part of the write.
use super::*;
use conditional::error;

pub(crate) fn charge(handle: &Value, key: &str, ttl: i64) -> Result<i64> {
    adjust(handle, key, ttl, 1)
}

/// Only for a confirmed charge rejected by the weighted limit. A delayed
/// adjustment must not resurrect a counter that has already expired.
pub(crate) fn undo(handle: &Value, key: &str, ttl: i64) -> Result<()> {
    adjust(handle, key, ttl, -1).map(|_| ())
}

fn adjust(handle: &Value, key: &str, ttl: i64, delta: i64) -> Result<i64> {
    match get_backend_type(handle)? {
        KVBackend::SQLite => {
            let db = get_sqlite_kv(handle)?;
            let mut db = db.lock().map_err(error)?;
            let clock = db.clock;
            let tx = db
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(error)?;
            let now = clock.now();
            let row: Option<(String, String, Option<i64>)> = tx
                .query_row(
                    "SELECT value, type, expires_at FROM _kv
                     WHERE key=? AND (expires_at IS NULL OR expires_at>?)",
                    params![key, now],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(error)?;
            let (current, expires) = match row {
                None => (0, None),
                Some((raw, kind, expires)) if kind == "int" => {
                    (raw.parse::<i64>().map_err(error)?, expires)
                }
                Some(_) => return Err(error(())),
            };
            if delta < 0 && current == 0 {
                return Ok(0);
            }
            if current < 0 {
                return Err(error(()));
            }
            let count = current.checked_add(delta).ok_or_else(|| error(()))?;
            let snapshot = Snapshot::prepare(handle, &Value::Int(count))?;
            let remaining =
                expires.map_or(Ok(ttl), |at| at.checked_sub(now).ok_or_else(|| error(())))?;
            conditional::sql_put(
                &tx,
                ExpiryClock { fixed: Some(now) },
                key,
                &snapshot,
                Some(remaining),
            )?;
            tx.commit().map_err(error)?;
            Ok(count)
        }
        KVBackend::Redis => {
            let db = get_redis_kv(handle)?;
            let mut db = db.lock().map_err(error)?;
            db.conn.begin()?;
            let reply = ADJUST
                .key(key)
                .arg(delta)
                .arg(ttl)
                .invoke::<redis::Value>(&mut db.conn)
                .map_err(error)?;
            match job_reply_data(reply) {
                redis::Value::Int(n) if n > 0 || (delta < 0 && n == 0) => Ok(n),
                _ => Err(error(())),
            }
        }
    }
}

// A script isolates commands but does not roll back a SET if a subsequent
// EXPIRE fails. Make SET the only mutation. KEEPTTL avoids rounding or
// restarting a live deadline; EX also repairs old counters with no expiry.
static ADJUST: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
    redis::Script::new(
        r#"
        local key = KEYS[1]
        local delta = tonumber(ARGV[1])
        local raw = redis.call('GET', key)
        local n = 0
        if raw then
            n = tonumber(raw)
            if not n then
                local ok, value = pcall(cjson.decode, raw)
                if ok and type(value) == 'table' and value.__ntnt_t == 'int' then
                    n = value.v
                end
            end
            -- Don't silently round a charge at the edge of Lua's exact integers.
            if type(n) ~= 'number' or n < 0 or n % 1 ~= 0 or n > 2^53 or (n == 2^53 and delta > 0) then
                return redis.error_reply('ERR invalid job rate counter')
            end
        end
        if delta < 0 and n == 0 then return 0 end
        n = n + delta
        local encoded = string.format('{"__ntnt_t":"int","v":%.0f}', n)
        if raw and redis.call('TTL', key) >= 0 then
            redis.call('SET', key, encoded, 'KEEPTTL')
        else
            redis.call('SET', key, encoded, 'EX', ARGV[2])
        end
        return n
    "#,
    )
});
