//! Rate counters belong to the current and previous windows only. A charge
//! can outlive its acknowledgement, so expiry must be part of the write.
use super::*;

pub(crate) fn charge(handle: &Value, key: &str, ttl: i64) -> Result<i64> {
    adjust(handle, key, ttl, 1)
}

/// Only for a confirmed charge rejected by the weighted limit. A delayed
/// adjustment must not resurrect a counter that has already expired.
pub(crate) fn undo(handle: &Value, key: &str, ttl: i64) -> Result<()> {
    adjust(handle, key, ttl, -1).map(|_| ())
}

fn adjust(handle: &Value, key: &str, ttl: i64, delta: i64) -> Result<i64> {
    // The key contains only the job type and window. Never log a stored value
    // or arbitrary backend error text in job.rate_limit_error.
    let op = if delta > 0 { "charge" } else { "undo" };
    let fail = |why: &str| IntentError::runtime_error(format!("job rate {op} for {key}: {why}"));
    match get_backend_type(handle).map_err(|_| fail("invalid store"))? {
        KVBackend::SQLite => {
            let db = get_sqlite_kv(handle).map_err(|_| fail("invalid SQLite store"))?;
            let mut db = db.lock().map_err(|_| fail("SQLite lock poisoned"))?;
            let clock = db.clock;
            let tx = db
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| fail("SQLite transaction failed to start"))?;
            let now = clock.now();
            let row: Option<(String, String, Option<i64>)> = tx
                .query_row(
                    "SELECT value, type, expires_at FROM _kv
                     WHERE key=? AND (expires_at IS NULL OR expires_at>?)",
                    params![key, now],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|_| fail("SQLite read failed"))?;
            let (current, expires) = match row {
                None => (0, None),
                Some((raw, kind, expires)) if kind == "int" => (
                    raw.parse::<i64>().map_err(|_| fail("invalid integer"))?,
                    expires,
                ),
                Some(_) => return Err(fail("wrong counter type")),
            };
            if delta < 0 && current == 0 {
                return Ok(0);
            }
            if current < 0 {
                return Err(fail("negative counter"));
            }
            let count = current
                .checked_add(delta)
                .ok_or_else(|| fail("counter overflow"))?;
            let snapshot = Snapshot::prepare(handle, &Value::Int(count))
                .map_err(|_| fail("invalid counter"))?;
            let remaining = expires.map_or(Ok(ttl), |at| {
                at.checked_sub(now).ok_or_else(|| fail("expiry overflow"))
            })?;
            conditional::sql_put(
                &tx,
                ExpiryClock { fixed: Some(now) },
                key,
                &snapshot,
                Some(remaining),
            )
            .map_err(|_| fail("SQLite write failed"))?;
            tx.commit().map_err(|_| fail("SQLite commit failed"))?;
            Ok(count)
        }
        KVBackend::Redis => {
            let db = get_redis_kv(handle).map_err(|_| fail("invalid Redis store"))?;
            let mut db = db.lock().map_err(|_| fail("Redis lock poisoned"))?;
            db.conn
                .begin()
                .map_err(|_| fail("Redis connection unavailable"))?;
            let reply = ADJUST
                .key(key)
                .arg(delta)
                .arg(ttl)
                .invoke::<redis::Value>(&mut db.conn)
                .map_err(|e| {
                    fail(&format!(
                        "Redis {:?}",
                        conditional::StorageFailure::from_redis(&e)
                    ))
                })?;
            match job_reply_data(reply) {
                redis::Value::Int(n) if n > 0 || (delta < 0 && n == 0) => Ok(n),
                _ => Err(fail("invalid Redis counter reply")),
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
            -- Both parsers can round a larger integer to 2^53. Reject that
            -- ambiguous input even on undo, and never charge into it.
            if type(n) ~= 'number' or n < 0 or n % 1 ~= 0 or n >= 2^53 or n + delta >= 2^53 then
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
