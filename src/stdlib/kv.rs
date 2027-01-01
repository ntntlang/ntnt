//! Key-Value Store module for NTNT
//!
//! Provides a unified KV interface with SQLite (bundled) and Redis/Valkey backends.
//!
//! Example usage:
//! ```ntnt
//! import { open, get, set, del, has, list, expire, ttl, flush } from "std/kv"
//!
//! let cache = open("cache.db")?
//! set(cache, "user:123", map { "name": "Alice" }, map { "ttl": 3600 })?
//! let user = get(cache, "user:123")?
//! ```

pub(crate) mod conditional;
#[cfg(test)]
mod deadline_tests;
pub(crate) mod job_leases;
mod transport;

use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use crate::stdlib::data::unpack;
use crate::stdlib::json::parse_json_text;
use crate::stdlib::plain_data::plain_data;
pub(super) use crate::stdlib::redis_setup::KvTimeouts;
use redis::Commands;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use transport::RedisSocket;

// Language handles are copyable maps. An integer ID alone must not authorize
// closing another store, especially an internal job worker's connection.
struct Entry<T> {
    store: Arc<Mutex<T>>,
    /// Kept here, not in the handle: it can hold a password, and an app can
    /// print its handle or turn it into JSON.
    url: String,
    close_key: Option<u128>,
}

type Registry<T> = std::sync::LazyLock<Mutex<HashMap<u64, Entry<T>>>>;
static SQLITE_KV_REGISTRY: Registry<SQLiteKV> = std::sync::LazyLock::new(Default::default);
static REDIS_KV_REGISTRY: Registry<RedisKV> = std::sync::LazyLock::new(Default::default);

fn next_id() -> Result<u64> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
        (id <= i64::MAX as u64).then_some(id + 1)
    })
    .map_err(|_| IntentError::runtime_error("KV store IDs exhausted"))
}

fn register<T>(registry: &Registry<T>, id: u64, url: &str, store: T, close_key: Option<u128>) {
    let entry = Entry {
        store: Arc::new(Mutex::new(store)),
        url: url.to_string(),
        close_key,
    };
    registry
        .lock()
        .expect("KV registry poisoned while opening store")
        .insert(id, entry);
}

fn detach<T>(
    registry: &Registry<T>,
    id: u64,
    key: Option<u128>,
) -> std::result::Result<bool, &'static str> {
    let removed = {
        let mut stores = registry
            .lock()
            .expect("KV registry poisoned while closing store");
        let Some(entry) = stores.get(&id) else {
            return Ok(false);
        };
        if entry.close_key != key {
            return Err("Invalid KV close handle");
        }
        stores.remove(&id)
    };
    // Operations that already cloned the Arc can finish. Never take the store
    // lock or destroy a backend while holding the registry lock.
    Ok(removed.is_some())
}

/// A registry-backed handle whose connection is removed when its owner exits.
/// Used by private worker connections and scoped public stores.
pub(crate) struct OwnedKvHandle {
    handle: Value,
    owner: Owner,
}

enum Owner {
    Worker(u64),
    Scope,
}

impl OwnedKvHandle {
    pub(crate) fn value(&self) -> &Value {
        &self.handle
    }
}

impl Drop for OwnedKvHandle {
    fn drop(&mut self) {
        match self.owner {
            Owner::Worker(id) => {
                let _ = detach(&REDIS_KV_REGISTRY, id, None);
            }
            Owner::Scope => {
                let _ = close_public_kv(&self.handle);
            }
        }
    }
}

const SQLITE_TTL_BATCH_SIZE: usize = 256;
const SQLITE_TTL_INTERVAL: Duration = Duration::from_secs(1);
static SQLITE_TTL_MAINTENANCE: OnceLock<std::result::Result<(), String>> = OnceLock::new();

/// One process-wide worker; TTL deletion also runs when callers leave KV idle.
fn start_sqlite_ttl_maintenance() -> Result<()> {
    SQLITE_TTL_MAINTENANCE
        .get_or_init(|| {
            std::thread::Builder::new()
                .name("ntnt-kv-ttl".into())
                .spawn(|| loop {
                    std::thread::sleep(SQLITE_TTL_INTERVAL);
                    sweep_sqlite_ttl();
                })
                .map(|_| ())
                .map_err(|e| format!("Failed to start KV TTL maintenance: {e}"))
        })
        .as_ref()
        .map(|_| ())
        .map_err(|e| IntentError::runtime_error(e.clone()))
}

fn sweep_sqlite_ttl() {
    let stores: Vec<_> = match SQLITE_KV_REGISTRY.try_lock() {
        Ok(registry) => registry
            .values()
            .map(|entry| Arc::clone(&entry.store))
            .collect(),
        Err(_) => return,
    };
    // Never hold the registry during SQL, or wait behind an active store.
    for store in stores {
        if let Ok(kv) = store.try_lock() {
            // Contention/errors are retried on the next tick, not in a job queue.
            let _ = kv.delete_expired(kv.clock.now());
        }
    }
}

/// Backend type identifier
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KVBackend {
    SQLite,
    Redis,
}

// serde_json accepts 127 nested containers on read.
pub(super) const JSON_DEPTH: usize = 127;

impl KVBackend {
    pub(super) fn value_depth_limit(self) -> usize {
        match self {
            Self::SQLite => JSON_DEPTH,
            Self::Redis => JSON_DEPTH - 1, // type envelope
        }
    }

    fn check_write_depth(self, key: &str, value: &Value) -> Result<()> {
        let limit = self.value_depth_limit();
        if !fits_json_depth(value, limit) {
            return Err(IntentError::type_error(format!(
                "{} exceeds the JSON nesting limit of {limit} maps or lists",
                named(key)
            )));
        }
        Ok(())
    }
}

// Check before recursive conversion. Packed byte lists have no nested items.
pub(super) fn fits_json_depth(value: &Value, remaining: usize) -> bool {
    match unpack(value) {
        Ok(Some(Value::Array(items))) => {
            remaining > 0
                && items
                    .dense_values()
                    .is_none_or(|items| items.iter().all(|v| fits_json_depth(v, remaining - 1)))
        }
        Ok(Some(Value::Map(fields) | Value::Struct { fields, .. })) => {
            remaining > 0 && fields.values().all(|v| fits_json_depth(v, remaining - 1))
        }
        // Leave rejection of non-data values to the existing serializer.
        _ => true,
    }
}

/// Wrapper for SQLite connection
pub struct SQLiteKV {
    conn: Connection,
    clock: ExpiryClock,
}

// Live stores use wall time. A transaction can pin its local copy to one
// expiry sample without changing the shared clock or background sweeper.
#[derive(Clone, Copy, Default)]
struct ExpiryClock {
    fixed: Option<i64>,
}

impl ExpiryClock {
    fn now(self) -> i64 {
        self.fixed.unwrap_or_else(now_unix)
    }
}

#[cfg(test)]
pub(crate) fn set_sqlite_test_time(handle: &Value, now: i64) {
    get_sqlite_kv(handle).unwrap().lock().unwrap().clock.fixed = Some(now);
}

/// Wrapper for Redis connection
pub struct RedisKV {
    conn: RedisSocket,
}

/// Get current Unix timestamp
fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Serialize a Value to string for storage. `what` names it in an error.
fn serialize_value(what: &str, value: &Value) -> Result<(String, String)> {
    if value.contains_secret() {
        return Err(IntentError::type_error(
            "Secret values cannot be persisted in std/kv".to_string(),
        ));
    }

    // A float on its own is stored as text, which has NaN and infinity.
    if let Ok(Some(Value::Float(n))) = unpack(value) {
        return Ok((n.to_string(), "float".to_string()));
    }
    let value = plain_data(value, what)?;
    let value = value.as_ref();
    Ok(match value {
        Value::String(s) => (s.clone(), "string".to_string()),
        Value::Int(i) => (i.to_string(), "int".to_string()),
        Value::Bool(b) => (b.to_string(), "bool".to_string()),
        Value::Array(_) => {
            let json = serde_json::to_string(&value_to_json(value)).unwrap_or_default();
            (json, "array".to_string())
        }
        Value::Map(_) => {
            let json = serde_json::to_string(&value_to_json(value)).unwrap_or_default();
            (json, "map".to_string())
        }
        _ => return Err(no_value(what)),
    })
}

/// The first text after every key that starts with `prefix`, in byte order. A
/// damaged key with that prefix must still be found and reported. No byte of
/// valid text is 0xff, so the last one can always be raised.
fn prefix_end(prefix: &str) -> Vec<u8> {
    let mut end = prefix.as_bytes().to_vec();
    match end.last_mut() {
        Some(last) => *last += 1,
        None => end = vec![0xff; 8],
    }
    end
}

/// A prefix is text, even where Redis would read a pattern.
fn escape_pattern(prefix: &str) -> String {
    let mut escaped = String::with_capacity(prefix.len());
    for c in prefix.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// `:__type` keys said what another key held, and still do for old values. An
/// app that stored one could change how the other key is read.
fn check_key_name(key: &str) -> Result<()> {
    if key.ends_with(":__type") {
        return Err(IntentError::runtime_error(
            "KV keys can't end in ':__type'".to_string(),
        ));
    }
    Ok(())
}

/// Serialize a Value to a JSON envelope for Redis storage.
/// Non-string types get wrapped: {"__ntnt_t":"<type>","v":<json_value>}
/// Plain strings are stored as-is for backward compatibility and efficiency.
fn serialize_value_envelope(what: &str, value: &Value) -> Result<String> {
    if value.contains_secret() {
        return Err(IntentError::type_error(
            "Secret values cannot be persisted in std/kv".to_string(),
        ));
    }

    let value = plain_data(value, what)?;
    let value = value.as_ref();
    Ok(match value {
        // Text that looks like an envelope would come back as what it describes.
        Value::String(s) if looks_like_envelope(s) => {
            serde_json::json!({"__ntnt_t": "string", "v": s}).to_string()
        }
        Value::String(s) => s.clone(),
        Value::Int(i) => serde_json::json!({"__ntnt_t": "int", "v": i}).to_string(),
        Value::Float(f) => serde_json::json!({"__ntnt_t": "float", "v": f}).to_string(),
        Value::Bool(b) => serde_json::json!({"__ntnt_t": "bool", "v": b}).to_string(),
        Value::Array(_) | Value::Map(_) => {
            let type_name = match value {
                Value::Array(_) => "array",
                Value::Map(_) => "map",
                _ => unreachable!(),
            };
            let json_val = value_to_json(value);
            serde_json::json!({"__ntnt_t": type_name, "v": json_val}).to_string()
        }
        _ => return Err(no_value(what)),
    })
}

fn no_value(what: &str) -> IntentError {
    IntentError::type_error(format!(
        "{what} can't store this value: there is nothing in it"
    ))
}

fn named(key: &str) -> String {
    format!("KV key \"{key}\"")
}

/// Deserialize a Redis value using envelope format, with backward compatibility.
/// Detects envelope `{"__ntnt_t":...,"v":...}` or falls back to legacy `__type` hint.
fn deserialize_value_envelope(data: &str, legacy_type_hint: Option<&str>) -> Value {
    decode_envelope(data).unwrap_or_else(|| decode_legacy(data, legacy_type_hint))
}

// Readers can disagree about a number at the edge of the Float range.
// Look for the envelope keys without converting any numbers on write.
fn looks_like_envelope(data: &str) -> bool {
    use serde_json::value::RawValue;
    serde_json::from_str::<HashMap<String, &RawValue>>(data)
        .is_ok_and(|obj| obj.contains_key("__ntnt_t") && obj.contains_key("v"))
}

fn decode_envelope(data: &str) -> Option<Value> {
    let parsed = serde_json::from_str::<serde_json::Value>(data).ok()?;
    let t = parsed.get("__ntnt_t")?.as_str()?;
    let v = parsed.get("v")?;
    // Older Redis Lua writers emitted either key order and stored large counters
    // in scientific notation. Check the whole token, not just the last `v`.
    if t == "int" {
        let raw = data
            .strip_prefix(r#"{"__ntnt_t":"int","v":"#)
            .and_then(|s| s.strip_suffix('}'))
            .or_else(|| {
                data.strip_prefix(r#"{"v":"#)?
                    .strip_suffix(r#","__ntnt_t":"int"}"#)
            })?;
        if let Ok(n) = raw.parse::<i64>() {
            return Some(Value::Int(n));
        }
        let decimal = rust_decimal::Decimal::from_scientific(raw).ok()?;
        if !decimal.fract().is_zero() {
            return None;
        }
        return i64::try_from(decimal).ok().map(Value::Int);
    }
    // Before float_roundtrip, numbers just beyond f64::MAX could make the
    // writer store an envelope-shaped string verbatim. Only the compact JSON
    // emitted by the writer is a typed value.
    if serde_json::to_vec(&parsed).ok()? != data.as_bytes() {
        return None;
    }
    Some(match t {
        "float" => v.as_f64().map(Value::Float).unwrap_or(Value::Unit),
        "bool" => v.as_bool().map(Value::Bool).unwrap_or(Value::Unit),
        "string" => Value::String(v.as_str().unwrap_or(data).to_string()),
        "array" | "map" => json_to_value(v.clone()),
        _ => Value::String(data.to_string()),
    })
}

fn decode_legacy(data: &str, legacy_type_hint: Option<&str>) -> Value {
    // Fall back to legacy format (separate __type key)
    match legacy_type_hint {
        Some(hint) => deserialize_value(data, hint),
        None => Value::String(data.to_string()),
    }
}

/// Convert Value to serde_json::Value for serialization
/// Public wrapper for value_to_json, used by std/jobs for test queue serialization.
pub fn value_to_json_public(value: &Value) -> serde_json::Value {
    value_to_json(value)
}

pub fn json_to_value_public(json: &serde_json::Value) -> Value {
    json_to_value(json.clone())
}

fn value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Unit => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(i) => serde_json::Value::Number((*i).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Secret(_) => serde_json::Value::String(crate::secret::REDACTED_SECRET.to_string()),
        Value::Array(arr) => serde_json::Value::Array(arr.iter().map(value_to_json).collect()),
        Value::Map(map) => {
            let obj: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect();
            serde_json::Value::Object(obj)
        }
        _ => serde_json::Value::Null,
    }
}

/// Convert serde_json::Value to Value
fn json_to_value(json: serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::Unit,
        serde_json::Value::Bool(b) => Value::Bool(b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(f) = n.as_f64() {
                Value::Float(f)
            } else {
                Value::Unit
            }
        }
        serde_json::Value::String(s) => Value::String(s),
        serde_json::Value::Array(arr) => Value::Array(arr.into_iter().map(json_to_value).collect()),
        serde_json::Value::Object(obj) => {
            let map: HashMap<String, Value> = obj
                .into_iter()
                .map(|(k, v)| (k, json_to_value(v)))
                .collect();
            Value::Map(map)
        }
    }
}

/// Deserialize a stored value back to Value
fn deserialize_value(data: &str, type_hint: &str) -> Value {
    match type_hint {
        "string" => Value::String(data.to_string()),
        "int" => data.parse::<i64>().map(Value::Int).unwrap_or(Value::Unit),
        "float" => data.parse::<f64>().map(Value::Float).unwrap_or(Value::Unit),
        "bool" => Value::Bool(data == "true"),
        "array" | "map" => serde_json::from_str(data)
            .map(json_to_value)
            .unwrap_or(Value::Unit),
        _ => Value::String(data.to_string()),
    }
}

// ============================================================================
// SQLite Backend Implementation
// ============================================================================

impl SQLiteKV {
    /// Create a new SQLite KV store
    pub fn new(path: &str) -> Result<Self> {
        let conn = if path == ":memory:" {
            Connection::open_in_memory()
        } else {
            Connection::open(path)
        }
        .map_err(|e| IntentError::runtime_error(format!("Failed to open KV store: {}", e)))?;

        // Create the KV table if it doesn't exist
        conn.execute(
            "CREATE TABLE IF NOT EXISTS _kv (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                type TEXT NOT NULL DEFAULT 'string',
                expires_at INTEGER
            )",
            [],
        )
        .map_err(|e| IntentError::runtime_error(format!("Failed to create KV table: {}", e)))?;

        // Create indices for performance
        conn.execute(
            "CREATE INDEX IF NOT EXISTS _kv_expires ON _kv(expires_at) WHERE expires_at IS NOT NULL",
            [],
        )
        .ok();

        conn.execute("CREATE INDEX IF NOT EXISTS _kv_prefix ON _kv(key)", [])
            .ok();

        start_sqlite_ttl_maintenance()?;
        Ok(SQLiteKV {
            conn,
            clock: ExpiryClock::default(),
        })
    }

    /// Bounded, indexed deletion in one statement keeps renewed keys safe.
    fn delete_expired(&self, now: i64) -> rusqlite::Result<usize> {
        // A lock held by another connection must not stall all other stores.
        // SQLite reports the timeout as a non-negative integer (milliseconds).
        let timeout: i64 = self
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        let timeout = u64::try_from(timeout).unwrap_or(0);
        self.conn.busy_timeout(Duration::ZERO)?;
        #[cfg(test)]
        tests::observe_delete(&self.conn);
        let deleted = self.conn.execute(
            "DELETE FROM _kv WHERE key IN (
                SELECT key FROM _kv WHERE expires_at <= ?
                ORDER BY expires_at LIMIT ?
            )",
            params![now, SQLITE_TTL_BATCH_SIZE as i64],
        );
        self.conn.busy_timeout(Duration::from_millis(timeout))?;
        deleted
    }

    /// Get a value by key
    pub fn get(&self, key: &str) -> Result<Option<Value>> {
        let now = self.clock.now();

        let result: std::result::Result<(String, String), rusqlite::Error> = self.conn.query_row(
            "SELECT value, type FROM _kv WHERE key = ? AND (expires_at IS NULL OR expires_at > ?)",
            params![key, now],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );

        match result {
            Ok((value, type_hint)) => Ok(Some(deserialize_value(&value, &type_hint))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(IntentError::runtime_error(format!("KV get error: {}", e))),
        }
    }

    /// Set a value with optional TTL
    pub fn set(&self, key: &str, value: &Value, ttl_seconds: Option<i64>) -> Result<()> {
        KVBackend::SQLite.check_write_depth(key, value)?;
        // Setting nothing deletes the key
        if matches!(unpack(value), Ok(None)) {
            return self.del(key).map(|_| ());
        }

        let (serialized, type_hint) = serialize_value(&named(key), value)?;
        let expires_at = ttl_seconds.map(|ttl| self.clock.now() + ttl);

        self.conn
            .execute(
                "INSERT OR REPLACE INTO _kv (key, value, type, expires_at) VALUES (?, ?, ?, ?)",
                params![key, serialized, type_hint, expires_at],
            )
            .map_err(|e| IntentError::runtime_error(format!("KV set error: {}", e)))?;

        Ok(())
    }

    /// Set a key only if it doesn't already exist (atomic NX operation).
    ///
    /// First deletes any expired entry for the key, then attempts INSERT OR IGNORE.
    /// Returns `Ok(true)` if the key was set, `Ok(false)` if it already existed (and is not expired).
    pub fn set_nx(&self, key: &str, value: &Value, ttl_seconds: Option<i64>) -> Result<bool> {
        KVBackend::SQLite.check_write_depth(key, value)?;
        let now = self.clock.now();

        // Delete any expired entry for this key first (treat expired as non-existent)
        self.conn
            .execute(
                "DELETE FROM _kv WHERE key = ? AND expires_at IS NOT NULL AND expires_at <= ?",
                params![key, now],
            )
            .map_err(|e| {
                IntentError::runtime_error(format!("KV set_nx delete expired error: {}", e))
            })?;

        let (serialized, type_hint) = serialize_value(&named(key), value)?;
        let expires_at = ttl_seconds.map(|ttl| now + ttl);

        let changes = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO _kv (key, value, type, expires_at) VALUES (?, ?, ?, ?)",
                params![key, serialized, type_hint, expires_at],
            )
            .map_err(|e| IntentError::runtime_error(format!("KV set_nx error: {}", e)))?;

        Ok(changes > 0)
    }

    /// Delete a key
    pub fn del(&self, key: &str) -> Result<bool> {
        let changes = self
            .conn
            .execute("DELETE FROM _kv WHERE key = ?", params![key])
            .map_err(|e| IntentError::runtime_error(format!("KV del error: {}", e)))?;

        Ok(changes > 0)
    }

    /// Check if a key exists (and is not expired)
    pub fn has(&self, key: &str) -> Result<bool> {
        let now = self.clock.now();

        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM _kv WHERE key = ? AND (expires_at IS NULL OR expires_at > ?)",
                params![key, now],
                |row| row.get(0),
            )
            .map_err(|e| IntentError::runtime_error(format!("KV has error: {}", e)))?;

        Ok(count > 0)
    }

    /// List keys with optional prefix
    pub fn list(&self, prefix: Option<&str>) -> Result<Vec<String>> {
        let now = self.clock.now();

        let mut stmt = match prefix {
            Some(_) => self
                .conn
                .prepare(
                    "SELECT key FROM _kv WHERE key >= ? AND key < CAST(? AS TEXT) AND (expires_at IS NULL OR expires_at > ?)",
                )
                .map_err(|e| IntentError::runtime_error(format!("KV list error: {}", e)))?,
            None => self
                .conn
                .prepare("SELECT key FROM _kv WHERE expires_at IS NULL OR expires_at > ?")
                .map_err(|e| IntentError::runtime_error(format!("KV list error: {}", e)))?,
        };

        let keys: Vec<String> = match prefix {
            Some(p) => stmt
                .query_map(params![p, prefix_end(p), now], |row| row.get(0))
                .map_err(|e| IntentError::runtime_error(format!("KV list error: {}", e)))?
                .collect::<rusqlite::Result<_>>(),
            None => stmt
                .query_map(params![now], |row| row.get(0))
                .map_err(|e| IntentError::runtime_error(format!("KV list error: {}", e)))?
                .collect::<rusqlite::Result<_>>(),
        }
        .map_err(|e| IntentError::runtime_error(format!("KV list error: {e}")))?;

        // Filter out internal type metadata keys (consistent with Redis impl)
        let filtered: Vec<String> = keys
            .into_iter()
            .filter(|k| !k.ends_with(":__type"))
            .collect();

        Ok(filtered)
    }

    /// Set TTL on existing key
    pub fn expire(&self, key: &str, seconds: i64) -> Result<bool> {
        let now = self.clock.now();
        let expires_at = now + seconds;

        let changes = self
            .conn
            .execute(
                "UPDATE _kv SET expires_at = ? WHERE key = ? AND (expires_at IS NULL OR expires_at > ?)",
                params![expires_at, key, now],
            )
            .map_err(|e| IntentError::runtime_error(format!("KV expire error: {}", e)))?;

        Ok(changes > 0)
    }

    /// Get remaining TTL in seconds
    pub fn ttl(&self, key: &str) -> Result<Option<i64>> {
        let now = self.clock.now();

        let result: std::result::Result<Option<i64>, rusqlite::Error> = self.conn.query_row(
            "SELECT expires_at FROM _kv WHERE key = ? AND (expires_at IS NULL OR expires_at > ?)",
            params![key, now],
            |row| row.get(0),
        );

        match result {
            Ok(Some(expires_at)) => Ok(Some((expires_at - now).max(0))),
            Ok(None) => Ok(None), // Key exists but has no expiry
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None), // Key doesn't exist
            Err(e) => Err(IntentError::runtime_error(format!("KV ttl error: {}", e))),
        }
    }

    /// Delete all keys
    pub fn flush(&self) -> Result<()> {
        self.conn
            .execute("DELETE FROM _kv", [])
            .map_err(|e| IntentError::runtime_error(format!("KV flush error: {}", e)))?;

        Ok(())
    }

    /// Atomically increment an integer value. Creates key if missing; preserves existing TTL.
    pub fn incr(&self, key: &str, amount: i64) -> Result<i64> {
        let now = self.clock.now();

        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| IntentError::runtime_error(format!("KV incr begin error: {}", e)))?;

        let row: std::result::Result<(String, String), rusqlite::Error> = self.conn.query_row(
            "SELECT value, type FROM _kv WHERE key = ? AND (expires_at IS NULL OR expires_at > ?)",
            params![key, now],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );

        let new_val: i64 = match row {
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                // Key doesn't exist or is expired — delete any expired row first to avoid
                // unique constraint violation, then insert fresh.
                let _ = self
                    .conn
                    .execute("DELETE FROM _kv WHERE key = ?", params![key]);
                let ins = self.conn.execute(
                    "INSERT INTO _kv (key, value, type, expires_at) VALUES (?, ?, 'int', NULL)",
                    params![key, amount.to_string()],
                );
                if let Err(e) = ins {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(IntentError::runtime_error(format!(
                        "KV incr insert error: {}",
                        e
                    )));
                }
                amount
            }
            Ok((value_str, type_hint)) => {
                if type_hint != "int" {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(IntentError::runtime_error(format!(
                        "kv_incr() requires an integer value, but key '{}' has type '{}'",
                        key, type_hint
                    )));
                }
                let current = match value_str.parse::<i64>() {
                    Ok(n) => n,
                    Err(_) => {
                        let _ = self.conn.execute_batch("ROLLBACK");
                        return Err(IntentError::runtime_error(format!(
                            "kv_incr() requires an integer value, but key '{}' has unparseable value '{}'",
                            key, value_str
                        )));
                    }
                };
                let new_val = match current.checked_add(amount) {
                    Some(n) => n,
                    None => {
                        let _ = self.conn.execute_batch("ROLLBACK");
                        return Err(IntentError::runtime_error(format!(
                            "kv_incr() value is out of range for key '{}'",
                            key
                        )));
                    }
                };
                let upd = self.conn.execute(
                    "UPDATE _kv SET value = ? WHERE key = ?",
                    params![new_val.to_string(), key],
                );
                if let Err(e) = upd {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(IntentError::runtime_error(format!(
                        "KV incr update error: {}",
                        e
                    )));
                }
                new_val
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(IntentError::runtime_error(format!("KV incr error: {}", e)));
            }
        };

        self.conn.execute_batch("COMMIT").map_err(|e| {
            let _ = self.conn.execute_batch("ROLLBACK");
            IntentError::runtime_error(format!("KV incr commit error: {}", e))
        })?;
        Ok(new_val)
    }

    /// Atomically claim the first key matching a prefix: SELECT + DELETE in one transaction.
    /// Returns the key and its raw (value, type) pair, or None if no matching key exists.
    ///
    /// `floor`: if provided, only claim keys where `key >= floor`. Used by band workers
    /// to restrict claims to their priority range.
    ///
    /// `ceiling`: if provided, only claim keys where `key <= ceiling`. This filters
    /// future-scheduled jobs at the SQL level — no claim+re-enqueue cycle needed.
    pub fn claim(
        &self,
        prefix: &str,
        floor: Option<&str>,
        ceiling: Option<&str>,
    ) -> Result<Option<(String, Value)>> {
        let now = self.clock.now();
        let end = prefix_end(prefix);

        // BEGIN IMMEDIATE ensures no other writer can interleave
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| IntentError::runtime_error(format!("KV claim begin error: {}", e)))?;

        let row: std::result::Result<(String, String, String), rusqlite::Error> =
            match (floor, ceiling) {
                (Some(fl), Some(ceil)) => self.conn.query_row(
                    "SELECT key, value, type FROM _kv WHERE key >= ? AND key < CAST(? AS TEXT) AND key >= ? AND key <= ? AND (expires_at IS NULL OR expires_at > ?) ORDER BY key LIMIT 1",
                    params![prefix, end, fl, ceil, now],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ),
                (Some(fl), None) => self.conn.query_row(
                    "SELECT key, value, type FROM _kv WHERE key >= ? AND key < CAST(? AS TEXT) AND key >= ? AND (expires_at IS NULL OR expires_at > ?) ORDER BY key LIMIT 1",
                    params![prefix, end, fl, now],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ),
                (None, Some(ceil)) => self.conn.query_row(
                    "SELECT key, value, type FROM _kv WHERE key >= ? AND key < CAST(? AS TEXT) AND key <= ? AND (expires_at IS NULL OR expires_at > ?) ORDER BY key LIMIT 1",
                    params![prefix, end, ceil, now],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ),
                (None, None) => self.conn.query_row(
                    "SELECT key, value, type FROM _kv WHERE key >= ? AND key < CAST(? AS TEXT) AND (expires_at IS NULL OR expires_at > ?) ORDER BY key LIMIT 1",
                    params![prefix, end, now],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ),
            };

        match row {
            Ok((key, value, type_hint)) => {
                self.conn
                    .execute("DELETE FROM _kv WHERE key = ?", params![key])
                    .map_err(|e| {
                        let _ = self.conn.execute_batch("ROLLBACK");
                        IntentError::runtime_error(format!("KV claim delete error: {}", e))
                    })?;
                self.conn.execute_batch("COMMIT").map_err(|e| {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    IntentError::runtime_error(format!("KV claim commit error: {}", e))
                })?;
                Ok(Some((key, deserialize_value(&value, &type_hint))))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.conn.execute_batch("COMMIT").map_err(|e| {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    IntentError::runtime_error(format!("KV claim commit error: {}", e))
                })?;
                Ok(None)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(IntentError::runtime_error(format!("KV claim error: {}", e)))
            }
        }
    }
}

// ============================================================================
// Redis/Valkey Backend Implementation
// ============================================================================

// A complete RESP frame is not necessarily an acknowledgement. Do not let
// permissive conversion (notably to Unit) turn a bad reply into success.
fn job_reply_data(mut value: redis::Value) -> redis::Value {
    while let redis::Value::Attribute { data, .. } = value {
        value = *data;
    }
    value
}

fn bad_job_reply() -> redis::RedisError {
    (
        redis::ErrorKind::ParseError,
        "invalid job write acknowledgement",
    )
        .into()
}

// Single-key DEL and the conditional commit script both return exactly 0 or 1.
fn job_write_bit(value: redis::Value) -> redis::RedisResult<bool> {
    match job_reply_data(value) {
        redis::Value::Int(0) => Ok(false),
        redis::Value::Int(1) => Ok(true),
        _ => Err(bad_job_reply()),
    }
}

impl RedisKV {
    /// Create a new Redis/Valkey connection within the default connect deadline.
    pub fn new(url: &str) -> Result<Self> {
        Self::with_timeouts(url, Default::default())
    }

    fn with_timeouts(url: &str, policy: KvTimeouts) -> Result<Self> {
        Ok(Self {
            conn: RedisSocket::public(url, policy)?,
        })
    }

    fn queue(id: u64, url: &str, timeouts: KvTimeouts, ceiling: Option<Duration>) -> Result<Self> {
        if timeouts == KvTimeouts::default() {
            return Self::job_store_with_timeout(
                id,
                url,
                ceiling.unwrap_or_else(crate::stdlib::redis_tls::default_connect_timeout),
            );
        }
        Ok(Self {
            conn: RedisSocket::configured_job(id, url, timeouts, ceiling)?,
        })
    }

    fn job_store(id: u64, url: &str) -> Result<Self> {
        Self::job_store_with_timeout(id, url, crate::stdlib::redis_tls::default_connect_timeout())
    }

    // Temporary, never registered. It cannot reconnect or be shared with a producer.
    pub(crate) fn renewal_socket(
        url: &str,
        setup: Duration,
        wait: Duration,
        stop: tokio::sync::watch::Receiver<()>,
    ) -> Option<Self> {
        let connection =
            crate::stdlib::redis_setup::Connection::connect_renewal(url, setup, wait, stop)?;
        Some(Self {
            conn: RedisSocket::Renewal(connection),
        })
    }

    /// Job workers supply their own setup budget and own reconnects.
    fn job_store_with_timeout(id: u64, url: &str, timeout: std::time::Duration) -> Result<Self> {
        // valkey:// and valkeys:// map to the redis crate's redis:// and rediss://;
        // TLS URLs verify the server against the host CA store.
        let client = crate::stdlib::redis_tls::client(url).map_err(|e| {
            IntentError::runtime_error(format!("Failed to create Redis client: {}", e))
        })?;

        let conn = crate::stdlib::redis_tls::connection(&client, timeout).map_err(|e| {
            IntentError::runtime_error(format!("Failed to connect to Redis: {}", e))
        })?;

        Ok(RedisKV {
            conn: RedisSocket::Job {
                id,
                client: Arc::new(transport::JobClient::Default(client)),
                state: transport::JobState::Ready(Box::new(conn)),
            },
        })
    }

    // Pause and resume use ordinary SET and DEL. Observe only the primary
    // command, not setup, a rejected call, or cleanup after a confirmed reply.
    fn observe_control_error(error: &redis::RedisError) {
        if matches!(
            error.kind(),
            redis::ErrorKind::IoError | redis::ErrorKind::ParseError
        ) {
            crate::stdlib::jobs::outcome::control_unconfirmed();
        }
    }

    /// Get a value by key
    pub fn get(&mut self, key: &str) -> Result<Option<Value>> {
        self.conn.begin()?;
        let value: Option<String> = self
            .conn
            .get(key)
            .inspect_err(|e| {
                self.conn.observe_queue_read(e);
            })
            .map_err(|e| IntentError::runtime_error(format!("Redis get error: {}", e)))?;

        match value {
            Some(data) => {
                if let Some(value) = decode_envelope(&data) {
                    return Ok(Some(value));
                }
                // An interrupted hint lookup is not evidence that a legacy
                // integer or map was a plain string.
                let hint = self.conn.legacy_hint(key)?;
                Ok(Some(decode_legacy(&data, hint.as_deref())))
            }
            None => Ok(None),
        }
    }

    fn encode_for_write(&self, key: &str, value: &Value) -> Result<String> {
        let raw = serialize_value_envelope(&named(key), value)?;
        // Only text can be bare. An old :__type=int hint may outlive the
        // primary key or still exist between SET and cleanup. Protect new
        // public text in the write itself without changing job queue records.
        if matches!(self.conn, RedisSocket::Public { .. }) && raw.parse::<i64>().is_ok() {
            return Ok(serde_json::json!({"__ntnt_t": "string", "v": raw}).to_string());
        }
        Ok(raw)
    }

    /// Set a value with optional TTL
    pub fn set(&mut self, key: &str, value: &Value, ttl_seconds: Option<i64>) -> Result<()> {
        KVBackend::Redis.check_write_depth(key, value)?;
        // Setting nothing deletes the key
        if matches!(unpack(value), Ok(None)) {
            return self.del(key).map(|_| ());
        }

        // Use envelope format — single key, no __type sibling
        let serialized = self.encode_for_write(key, value)?;
        self.conn.begin()?;

        if job_leases::is_pending_key(key) {
            let type_key = format!("{key}:__type");
            job_leases::check_ready_index_type(&mut self.conn)
                .map_err(|e| IntentError::runtime_error(format!("Redis set error: {e}")))?;
            let mut tx = redis::pipe();
            tx.atomic().cmd("SET").arg(key).arg(&serialized);
            if let Some(ttl) = ttl_seconds {
                tx.arg("EX").arg(ttl);
            }
            tx.ignore().del(&type_key).ignore();
            job_leases::add_ready(&mut tx, key);
            self.conn
                .pipeline::<()>(&tx)
                .map_err(|e| IntentError::runtime_error(format!("Redis set error: {e}")))?;
        } else {
            match ttl_seconds {
                Some(ttl) => self
                    .conn
                    .set_ex::<_, _, ()>(key, &serialized, ttl as u64)
                    .map_err(|e| IntentError::runtime_error(format!("Redis set error: {e}")))?,
                None if matches!(self.conn, RedisSocket::Job { .. }) => self
                    .conn
                    .set::<_, _, redis::Value>(key, &serialized)
                    .and_then(|reply| match job_reply_data(reply) {
                        redis::Value::Okay => Ok(()),
                        _ => Err(bad_job_reply()),
                    })
                    .inspect_err(Self::observe_control_error)
                    .map_err(|e| IntentError::runtime_error(format!("Redis set error: {e}")))?,
                None => self
                    .conn
                    .set::<_, _, ()>(key, &serialized)
                    .map_err(|e| IntentError::runtime_error(format!("Redis set error: {e}")))?,
            }
            self.conn.cleanup_hint(key, "set")?;
        }

        Ok(())
    }

    /// Set a key only if it doesn't already exist (atomic NX operation).
    ///
    /// Uses `SET key value NX [EX ttl]` — atomic in Redis.
    /// Returns `Ok(true)` if set, `Ok(false)` if the key already existed.
    pub fn set_nx(&mut self, key: &str, value: &Value, ttl_seconds: Option<i64>) -> Result<bool> {
        KVBackend::Redis.check_write_depth(key, value)?;
        let serialized = self.encode_for_write(key, value)?;
        self.conn.begin()?;

        let result: Option<String> = if job_leases::is_pending_key(key) {
            let inserted: i32 = redis::Script::new(
                r#"
                    local kind = redis.call('TYPE', KEYS[2])
                    if type(kind) == 'table' then kind = kind['ok'] end
                    if kind ~= 'none' and kind ~= 'zset' then
                        return redis.error_reply('WRONGTYPE job ready index must be a sorted set')
                    end
                    local result
                    if ARGV[2] == '' then
                        result = redis.call('SET', KEYS[1], ARGV[1], 'NX')
                    else
                        result = redis.call('SET', KEYS[1], ARGV[1], 'NX', 'EX', ARGV[2])
                    end
                    if result then redis.call('ZADD', KEYS[2], 0, KEYS[1]); return 1 end
                    return 0
                "#,
            )
            .key(key)
            .key(job_leases::READY)
            .arg(&serialized)
            .arg(ttl_seconds.map_or_else(String::new, |ttl| ttl.to_string()))
            .invoke(&mut self.conn)
            .map_err(|e| IntentError::runtime_error(format!("Redis set_nx error: {e}")))?;
            return Ok(inserted == 1);
        } else {
            match ttl_seconds {
                Some(ttl) => redis::cmd("SET")
                    .arg(key)
                    .arg(&serialized)
                    .arg("NX")
                    .arg("EX")
                    .arg(ttl)
                    .query(&mut self.conn)
                    .map_err(|e| {
                        IntentError::runtime_error(format!("Redis set_nx error: {}", e))
                    })?,
                None => redis::cmd("SET")
                    .arg(key)
                    .arg(&serialized)
                    .arg("NX")
                    .query(&mut self.conn)
                    .map_err(|e| {
                        IntentError::runtime_error(format!("Redis set_nx error: {}", e))
                    })?,
            }
        };

        // Redis returns "OK" if set, nil if key existed
        Ok(result.as_deref() == Some("OK"))
    }

    /// Delete a key
    pub fn del(&mut self, key: &str) -> Result<bool> {
        self.conn.begin()?;
        if job_leases::is_pending_key(key) {
            let type_key = format!("{key}:__type");
            job_leases::check_ready_index_type(&mut self.conn)
                .map_err(|e| IntentError::runtime_error(format!("Redis del error: {e}")))?;
            let mut tx = redis::pipe();
            tx.atomic().del(key).del(&type_key);
            job_leases::remove_ready(&mut tx, key);
            let deleted: Vec<i32> = self
                .conn
                .pipeline(&tx)
                .map_err(|e| IntentError::runtime_error(format!("Redis del error: {e}")))?;
            return Ok(deleted.first().copied().unwrap_or_default() > 0);
        }
        let deleted = if matches!(self.conn, RedisSocket::Job { .. }) {
            self.conn
                .del::<_, redis::Value>(key)
                .and_then(job_write_bit)
                .inspect_err(Self::observe_control_error)
        } else {
            self.conn.del::<_, i32>(key).map(|n| n > 0)
        }
        .map_err(|e| IntentError::runtime_error(format!("Redis del error: {e}")))?;
        self.conn.cleanup_hint(key, "del")?;
        Ok(deleted)
    }

    /// Check if a key exists
    pub fn has(&mut self, key: &str) -> Result<bool> {
        self.conn.begin()?;
        let exists: bool = self
            .conn
            .exists(key)
            .map_err(|e| IntentError::runtime_error(format!("Redis exists error: {}", e)))?;
        Ok(exists)
    }

    /// List keys with optional prefix (uses SCAN instead of KEYS to avoid blocking Redis)
    pub fn list(&mut self, prefix: Option<&str>) -> Result<Vec<String>> {
        self.conn.begin()?;
        let pattern = match prefix {
            Some(p) => format!("{}*", escape_pattern(p)),
            None => "*".to_string(),
        };

        let mut all_keys: Vec<String> = Vec::new();
        let mut cursor: u64 = 0;

        loop {
            let (next_cursor, batch): (u64, Vec<String>) = redis::cmd("SCAN")
                .cursor_arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(100)
                .query(&mut self.conn)
                .inspect_err(|e| {
                    self.conn.observe_queue_read(e);
                })
                .map_err(|e| IntentError::runtime_error(format!("Redis scan error: {}", e)))?;

            all_keys.extend(batch);
            cursor = next_cursor;

            if cursor == 0 {
                break;
            }
        }

        // Deduplicate keys (SCAN may return duplicates across iterations)
        all_keys.sort_unstable();
        all_keys.dedup();

        // Filter out internal type keys
        let filtered: Vec<String> = all_keys
            .into_iter()
            .filter(|k| !k.ends_with(":__type"))
            .collect();

        Ok(filtered)
    }

    /// Set TTL on existing key
    pub fn expire(&mut self, key: &str, seconds: i64) -> Result<bool> {
        self.conn.begin()?;
        let success: bool = self
            .conn
            .expire(key, seconds)
            .map_err(|e| IntentError::runtime_error(format!("Redis expire error: {}", e)))?;

        Ok(success)
    }

    /// Get remaining TTL in seconds
    pub fn ttl(&mut self, key: &str) -> Result<Option<i64>> {
        self.conn.begin()?;
        let ttl: i64 = self
            .conn
            .ttl(key)
            .map_err(|e| IntentError::runtime_error(format!("Redis ttl error: {}", e)))?;

        match ttl {
            -2 => Ok(None), // Key doesn't exist
            -1 => Ok(None), // Key exists but has no expiry (return None to match SQLite behavior)
            t => Ok(Some(t)),
        }
    }

    /// Delete all keys (FLUSHDB)
    pub fn flush(&mut self) -> Result<()> {
        self.conn.begin()?;
        redis::cmd("FLUSHDB")
            .query::<()>(&mut self.conn)
            .map_err(|e| IntentError::runtime_error(format!("Redis flush error: {}", e)))?;
        Ok(())
    }

    /// Atomically claim the first key matching a prefix (sorted lexicographically).
    /// Uses a Lua script executed via EVAL for atomicity — no other Redis command
    /// can interleave, preventing double-claim under concurrent workers.
    ///
    /// `floor`: if provided, only claim keys where `key >= floor`. Used by band workers
    /// to restrict claims to their priority range.
    ///
    /// `ceiling`: if provided, only claim keys where `key <= ceiling`. This filters
    /// future-scheduled jobs at the Redis level.
    pub fn claim(
        &mut self,
        prefix: &str,
        floor: Option<&str>,
        ceiling: Option<&str>,
    ) -> Result<Option<(String, Value)>> {
        let result: redis::Value = if prefix.starts_with("jobs:pending:") {
            self.conn.begin()?;
            job_leases::ensure_ready_index(&mut self.conn)
                .map_err(|e| IntentError::runtime_error(format!("Redis claim error: {e}")))?;
            let prefix_ceiling = format!("{prefix}~");
            let min = floor.map(|value| value.max(prefix)).unwrap_or(prefix);
            let max = ceiling
                .map(|value| value.min(prefix_ceiling.as_str()))
                .unwrap_or(prefix_ceiling.as_str());
            let min = format!("[{min}");
            let max = format!("[{max}");
            redis::cmd("EVAL")
                .arg(
                    r#"
                        local candidates = redis.call('ZRANGEBYLEX', KEYS[1], ARGV[1], ARGV[2], 'LIMIT', 0, 256)
                        for _, key in ipairs(candidates) do
                            local val = redis.call('GET', key)
                            redis.call('ZREM', KEYS[1], key)
                            if val then
                                local type_hint = redis.call('GET', key .. ':__type')
                                redis.call('DEL', key)
                                redis.call('DEL', key .. ':__type')
                                if type_hint then return {key, val, type_hint} end
                                return {key, val}
                            end
                        end
                        return nil
                    "#,
                )
                .arg(1)
                .arg(job_leases::READY)
                .arg(min)
                .arg(max)
                .query(&mut self.conn)
                .map_err(|e| IntentError::runtime_error(format!("Redis claim error: {e}")))?
        } else {
            let candidates: Vec<String> = self
                .list(Some(prefix))?
                .into_iter()
                .filter(|key| {
                    floor.is_none_or(|value| key.as_str() >= value)
                        && ceiling.is_none_or(|value| key.as_str() <= value)
                })
                .collect();
            if candidates.is_empty() {
                return Ok(None);
            }
            let mut command = redis::cmd("EVAL");
            command
                .arg(
                    r#"
                        for _, key in ipairs(ARGV) do
                            local val = redis.call('GET', key)
                            if val then
                                local type_hint = redis.call('GET', key .. ':__type')
                                redis.call('DEL', key)
                                redis.call('DEL', key .. ':__type')
                                if type_hint then return {key, val, type_hint} end
                                return {key, val}
                            end
                        end
                        return nil
                    "#,
                )
                .arg(0)
                .arg(candidates);
            command
                .query(&mut self.conn)
                .map_err(|e| IntentError::runtime_error(format!("Redis claim error: {e}")))?
        };

        match result {
            redis::Value::Array(ref items) if items.len() >= 2 => {
                let key = match &items[0] {
                    redis::Value::BulkString(bytes) => {
                        String::from_utf8(bytes.clone()).map_err(|e| {
                            IntentError::runtime_error(format!(
                                "Redis claim key UTF-8 error: {}",
                                e
                            ))
                        })?
                    }
                    redis::Value::SimpleString(s) => s.clone(),
                    other => {
                        return Err(IntentError::runtime_error(format!(
                            "Redis claim: unexpected key type in Lua response: {:?}",
                            other
                        )))
                    }
                };
                let data = match &items[1] {
                    redis::Value::BulkString(bytes) => {
                        String::from_utf8(bytes.clone()).map_err(|e| {
                            IntentError::runtime_error(format!(
                                "Redis claim data UTF-8 error: {}",
                                e
                            ))
                        })?
                    }
                    redis::Value::SimpleString(s) => s.clone(),
                    other => {
                        return Err(IntentError::runtime_error(format!(
                            "Redis claim: unexpected data type in Lua response: {:?}",
                            other
                        )))
                    }
                };
                // Third element is the legacy type hint (if the key had one)
                let legacy_hint = items.get(2).and_then(|v| match v {
                    redis::Value::BulkString(bytes) => String::from_utf8(bytes.clone()).ok(),
                    redis::Value::SimpleString(s) => Some(s.clone()),
                    _ => None,
                });
                Ok(Some((
                    key,
                    deserialize_value_envelope(&data, legacy_hint.as_deref()),
                )))
            }
            redis::Value::Nil => Ok(None),
            other => Err(IntentError::runtime_error(format!(
                "Redis claim: unexpected Lua response type: {:?}",
                other
            ))),
        }
    }

    /// Atomically increment an integer value. Creates key if missing; preserves existing TTL.
    pub fn incr(&mut self, key: &str, amount: i64) -> Result<i64> {
        self.conn.begin()?;
        static INCR: std::sync::LazyLock<redis::Script> =
            std::sync::LazyLock::new(|| redis::Script::new(include_str!("kv/counter.lua")));
        let new_val: i64 = INCR
            .key(key)
            .arg(amount)
            .invoke(&mut self.conn)
            .map_err(|e| {
                let message = e.to_string();
                if matches!(
                    e.kind(),
                    redis::ErrorKind::ResponseError | redis::ErrorKind::ExtensionError | redis::ErrorKind::TypeError
                ) && message.contains("value is not an integer or out of range")
                {
                    IntentError::runtime_error(format!(
                        "kv_incr() requires an integer value, but key '{}' is not an integer or is out of range",
                        key
                    ))
                } else {
                    IntentError::runtime_error(format!("Redis incr error: {}", e))
                }
            })?;
        Ok(new_val)
    }
}

// ============================================================================
// Backend Detection and Dispatch
// ============================================================================

/// Determine backend type from handle
pub(crate) fn get_backend_type(handle: &Value) -> Result<KVBackend> {
    match handle {
        Value::Map(map) => {
            if let Some(Value::String(backend)) = map.get("_backend") {
                match backend.as_str() {
                    "sqlite" => Ok(KVBackend::SQLite),
                    "redis" | "valkey" => Ok(KVBackend::Redis),
                    _ => Err(IntentError::type_error(format!(
                        "Unknown KV backend: {}",
                        backend
                    ))),
                }
            } else {
                Err(IntentError::type_error(
                    "Expected a KV store handle".to_string(),
                ))
            }
        }
        Value::EnumValue {
            enum_name, variant, ..
        } if enum_name == "Result" && (variant == "Ok" || variant == "Err") => {
            Err(IntentError::type_error(
                "Expected a KV store handle, got a Result — did you forget to unwrap() the open() call? \
                 Use: let kv = unwrap(open(\"...\"))"
                    .to_string(),
            ))
        }
        _ => Err(IntentError::type_error(
            "Expected a KV store handle".to_string(),
        )),
    }
}

/// The address an open store was opened with. It can hold a password, so it is
/// for reconnecting only, never for a message or a value an app can see.
pub(crate) fn store_url(handle: &Value) -> Result<String> {
    fn find<T>(registry: &Registry<T>, id: u64) -> Option<String> {
        let stores = registry.lock().ok()?;
        stores.get(&id).map(|entry| entry.url.clone())
    }
    let backend = get_backend_type(handle)?;
    let id = match handle {
        Value::Map(map) => match map.get("_kv_store_id") {
            Some(Value::Int(id)) => *id as u64,
            _ => 0,
        },
        _ => 0,
    };
    match backend {
        KVBackend::SQLite => find(&SQLITE_KV_REGISTRY, id),
        KVBackend::Redis => find(&REDIS_KV_REGISTRY, id),
    }
    .ok_or_else(|| IntentError::runtime_error("Invalid or closed KV store"))
}

/// Get SQLite KV store from the registry
fn get_sqlite_kv(handle: &Value) -> Result<Arc<Mutex<SQLiteKV>>> {
    match handle {
        Value::Map(map) => {
            if let Some(Value::Int(id)) = map.get("_kv_store_id") {
                if let Ok(registry) = SQLITE_KV_REGISTRY.lock() {
                    if let Some(kv) = registry.get(&(*id as u64)) {
                        return Ok(Arc::clone(&kv.store));
                    }
                }
                Err(IntentError::runtime_error(
                    "Invalid or closed KV store".to_string(),
                ))
            } else {
                Err(IntentError::type_error(
                    "Expected a KV store handle".to_string(),
                ))
            }
        }
        _ => Err(IntentError::type_error(
            "Expected a KV store handle".to_string(),
        )),
    }
}

/// Clone the entry before taking the store lock or doing any network I/O.
fn registered_redis_kv(id: u64) -> Result<Arc<Mutex<RedisKV>>> {
    let registry = REDIS_KV_REGISTRY
        .lock()
        .map_err(|_| IntentError::runtime_error("Redis KV registry lock poisoned"))?;
    registry
        .get(&id)
        .map(|entry| Arc::clone(&entry.store))
        .ok_or_else(|| IntentError::runtime_error("Invalid or closed KV store"))
}

fn get_redis_kv(handle: &Value) -> Result<Arc<Mutex<RedisKV>>> {
    match handle {
        Value::Map(map) => {
            if let Some(Value::Int(id)) = map.get("_kv_store_id") {
                registered_redis_kv(*id as u64)
            } else {
                Err(IntentError::type_error(
                    "Expected a KV store handle".to_string(),
                ))
            }
        }
        _ => Err(IntentError::type_error(
            "Expected a KV store handle".to_string(),
        )),
    }
}

// Only the caller waiting for this handle may leave. In particular, a
// cancelled job must not shut down the connection another caller owns.
fn lock_public_redis(store: &Mutex<RedisKV>) -> Result<std::sync::MutexGuard<'_, RedisKV>> {
    use std::sync::TryLockError;
    let Some(stop) = crate::stdlib::jobs::outcome::invocation_cancel() else {
        return store
            .lock()
            .map_err(|e| IntentError::runtime_error(format!("KV lock error: {e}")));
    };
    while !stop.is_cancelled() {
        match store.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(e)) => {
                return Err(IntentError::runtime_error(format!("KV lock error: {e}")))
            }
            Err(TryLockError::WouldBlock) => {
                #[cfg(test)]
                if deadline_tests::CANCEL_ON_CONTENTION.take() {
                    stop.cancel();
                }
                // A contention retry, not a budget for the operation.
                if stop.wait_timeout(Duration::from_millis(1)) {
                    break;
                }
            }
        }
    }
    Err(IntentError::runtime_error(
        "job cancelled before acquiring Redis KV store",
    ))
}

/// Apply an atomic counter delta for native std/kv counter helpers.
fn native_counter_delta(handle: &Value, key: &str, amount: i64) -> Result<Value> {
    let backend = get_backend_type(handle)?;
    let new_val = match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.incr(key, amount)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = lock_public_redis(&kv_arc)?;
            kv.incr(key, amount)
        }
    };

    match new_val {
        Ok(new_val) => Ok(Value::ok(Value::Int(new_val))),
        Err(e) => {
            if let Some(message) = counter_domain_error_message(&e) {
                Ok(Value::err(Value::String(message)))
            } else {
                Err(e)
            }
        }
    }
}

fn counter_domain_error_message(error: &IntentError) -> Option<String> {
    let message = match error {
        IntentError::RuntimeError { message, .. } | IntentError::TypeError { message, .. } => {
            message
        }
        _ => return None,
    };

    if message.contains("kv_incr() requires an integer value")
        || message.contains("kv_incr() value is out of range")
    {
        Some(message.clone())
    } else {
        None
    }
}

fn parse_counter_key(args: &[Value], function_name: &str) -> Result<String> {
    match &args[1] {
        Value::String(s) => check_key_name(s).map(|()| s.clone()),
        _ => Err(IntentError::type_error(format!(
            "{}() requires a string key",
            function_name
        ))),
    }
}

fn parse_counter_amount(args: &[Value], index: usize, function_name: &str) -> Result<i64> {
    match &args[index] {
        Value::Int(i) => Ok(*i),
        _ => Err(IntentError::type_error(format!(
            "{}() requires an integer amount",
            function_name
        ))),
    }
}

// ============================================================================
// Module Export
// ============================================================================

/// Create the std/kv module
pub fn create_kv_module() -> HashMap<String, Value> {
    let mut module = HashMap::new();

    // @ntnt open
    // @module std/kv
    // @module_description Key-value store with SQLite and Redis/Valkey backends
    // @signature open(url: String, options?: Map) -> Result<KVStore, String>
    // Open a KV store connection. Reuse it or call close() when finished;
    // dropping the handle alone does not release the connection.
    //
    // For SQLite (bundled, zero-config), pass a file path or ":memory:".
    // For Redis/Valkey (production), pass a URL like "redis://host:6379".
    // redis:// and valkey:// connect in plaintext. rediss:// and valkeys://
    // connect over TLS: the server certificate must chain to the host CA store
    // (SSL_CERT_FILE / SSL_CERT_DIR select a private CA) and be valid for the
    // URL's host name. There is no unverified mode (#insecure is rejected) and
    // no plaintext fallback. Trust is read once per process.
    // By default Redis and Valkey include host trust, lookup, TCP, TLS and
    // setup in a 10-second budget. Additional ordinary plaintext addresses
    // get fresh budgets. TLS shares one budget and uses the first TCP peer.
    // Set connect_timeout_ms to share one budget across all addresses.
    // Timing out does not cancel a native hostname lookup already underway.
    // Use backoff on setup failures; native lookups share bounded capacity.
    // Set operation_timeout_ms to bound each command or whole pipeline
    // through the last reply, not a lock wait or multi-command workflow.
    // Set idle_timeout_ms to limit silence during a command or pipeline.
    // Redis bytes read or written restart only this limit. Time between
    // commands does not count. All settings apply again on reconnect.
    // A rejection or partial setup response involving AUTH, HELLO or SELECT
    // stops the attempt, even if another address is available.
    // The connection budget does not limit later commands or pipelines.
    // By default a stalled peer can still block ordinary callers.
    // On connection loss the client discards the socket without resending
    // the command. A later operation can reconnect on the same handle.
    // Check the outcome before retrying a write: it may have committed.
    // @param url Connection string: file path for SQLite, redis://, rediss://, valkey:// or valkeys:// URL for Redis/Valkey
    // @param options Optional Redis/Valkey map: connect_timeout_ms, idle_timeout_ms and/or operation_timeout_ms, integer milliseconds from 1 to 4294967295. Unknown keys are rejected.
    // @returns Ok with the store handle. Invalid options and connection failures raise errors.
    // @error TypeError ~ "Invalid timeout options" fix: "Use a map of positive integer milliseconds on Redis or Valkey"
    // @error RuntimeError ~ "Connection setup failed or timed out" fix: "Use try { unwrap(open(url, limits)) } to catch the failure"
    // @example open("redis://localhost", map { "operation_timeout_ms": 2000 }) ~ "Limit each exchange"
    // @example open("cache.db") ~ "Open SQLite KV store"
    // @example open(":memory:") ~ "Open in-memory SQLite KV store"
    // @example open("redis://localhost:6379") ~ "Open Redis connection"
    // @example open("valkey://localhost:6379/0") ~ "Open Valkey connection with database 0"
    // @example open("rediss://:secret@cache.example.com:6380/0") ~ "Open Redis over verified TLS"
    module.insert(
        "open".to_string(),
        Value::NativeFunction {
            name: "open".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: |args| {
                if !(1..=2).contains(&args.len()) {
                    return Err(IntentError::type_error(
                        "open() requires a URL and accepts an optional map".to_string(),
                    ));
                }

                let url = match &args[0] {
                    Value::String(s) => s,
                    _ => {
                        return Err(IntentError::type_error(
                            "open() requires a string argument".to_string(),
                        ))
                    }
                };

                Ok(Value::ok(open_public_kv(url, args.get(1))?))
            },
        },
    );

    // @ntnt close
    // @module std/kv
    // @signature close(kv: KVStore) -> Result<Bool, String>
    // Release an open store. Persistent data is not deleted.
    // All copies of the handle become invalid. Already acquired operations
    // may finish before the connection is released. No operation is retried.
    // @param kv The complete, unmodified handle from open().
    // @returns Ok(true) on removal, Ok(false) if already absent, Err for an invalid handle.
    // @error Err ~ "Invalid KV close handle" fix: "Pass the unmodified store returned by open()"
    // @see_also open, with_store
    // @example close(cache) ~ "Release a store"
    // @example close(cache) ~ "Returns Ok(false) when already closed"
    module.insert(
        "close".into(),
        Value::NativeFunction {
            name: "close".into(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| match args {
                [handle] => Ok(match close_public_kv(handle) {
                    Ok(removed) => Value::ok(Value::Bool(removed)),
                    Err(message) => Value::err(Value::String(message.into())),
                }),
                _ => Err(IntentError::type_error("close() requires one KV store")),
            },
        },
    );

    // @ntnt with_store
    // @module std/kv
    // @signature with_store(url: String, callback: Function, options?: Map) -> Any
    // Run a callback with a temporary store. Return its value or propagate its
    // error unchanged. The store closes when the call returns or unwinds;
    // escaped copies are then invalid. Do not return the handle for later use.
    // The same optional Redis/Valkey deadlines as open() apply to this store.
    // @param url A SQLite path, :memory:, or Redis/Valkey URL as for open().
    // @param callback Function accepting one KV store handle.
    // @param options Optional Redis/Valkey wait limits as for open().
    // @returns The callback result, without an extra Result wrapper.
    // @error RuntimeError ~ "Store open or callback failure" fix: "Check the store URL and the callback error; cleanup does not retry the call"
    // @error TypeError ~ "with_store() requires a callable second argument" fix: "Pass a function that accepts the store"
    // @see_also open, close
    // @example with_store(":memory:", fn(kv) { get_int(kv, "count", 0) }) ~ "Temporary store"
    // @example with_store("cache.db", fn(kv) { has(kv, "status") }) ~ "Scoped lookup"
    module.insert(
        "with_store".into(),
        Value::NativeFunction {
            name: "with_store".into(),
            arity: 2,
            max_arity: 3,
            requires: None,
            func: |_| {
                Err(IntentError::runtime_error(
                    "with_store() requires interpreter context",
                ))
            },
        },
    );

    // @ntnt get
    // @module std/kv
    // @signature get(kv: KVStore, key: String) -> Result<Option<Any>, String>
    // Get a value by key from the KV store.
    //
    // Returns None if the key doesn't exist or has expired.
    // Values are automatically deserialized to their original type.
    // @param kv The KV store handle from open()
    // @param key The key to retrieve
    // @returns Result containing Some(value) or None if not found
    // @example get(cache, "user:123") ~ "Get user by key"
    // @example get(cache, "session:abc") ~ "Get session data"
    module.insert(
        "get".to_string(),
        Value::NativeFunction {
            name: "get".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.len() != 2 {
                    return Err(IntentError::type_error(
                        "get() requires 2 arguments (kv, key)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "get() requires a string key".to_string(),
                        ))
                    }
                };

                let backend = get_backend_type(&args[0])?;
                let result = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.get(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.get(&key)?
                    }
                };

                let option_value = match result {
                    Some(v) => Value::some(v),
                    None => Value::none(),
                };

                Ok(Value::ok(option_value))
            },
        },
    );

    // @ntnt get_int
    // @module std/kv
    // @signature get_int(kv: KVStore, key: String, default?: Int) -> Int
    // Get a value by key and convert it to an integer.
    //
    // Returns the default (or 0) if the key is missing or the value cannot be parsed.
    // @param kv The KV store handle from open()
    // @param key The key to retrieve
    // @param default (optional) Integer to return on miss or parse failure
    // @returns The parsed integer or default
    // @example get_int(cache, "stats:success") => 0 ~ "Missing key returns 0"
    // @example get_int(cache, "stats:success", 42) => 42 ~ "Default on miss"
    // @example get_int(cache, "stats:success", 7) => 7 ~ "\"none\" returns default"
    module.insert(
        "get_int".to_string(),
        Value::NativeFunction {
            name: "get_int".to_string(),
            arity: 2, // Variable: 2 or 3 args
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.len() < 2 || args.len() > 3 {
                    return Err(IntentError::type_error(
                        "get_int() requires 2 or 3 arguments (kv, key, default?)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "get_int() requires a string key".to_string(),
                        ))
                    }
                };

                let default_value = if args.len() == 3 {
                    match &args[2] {
                        Value::Int(i) => *i,
                        _ => {
                            return Err(IntentError::type_error(
                                "get_int() default must be an int".to_string(),
                            ))
                        }
                    }
                } else {
                    0
                };

                let backend = get_backend_type(&args[0])?;
                let result = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.get(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.get(&key)?
                    }
                };

                let raw = match result {
                    Some(v) => v.to_string(),
                    None => return Ok(Value::Int(default_value)),
                };
                let raw_trimmed = raw.trim();
                if raw_trimmed.is_empty() || raw_trimmed == "none" {
                    return Ok(Value::Int(default_value));
                }

                match raw_trimmed.parse::<i64>() {
                    Ok(n) => Ok(Value::Int(n)),
                    Err(_) => Ok(Value::Int(default_value)),
                }
            },
        },
    );

    // @ntnt get_float
    // @module std/kv
    // @signature get_float(kv: KVStore, key: String, default?: Float) -> Float
    // Get a value by key and convert it to a float.
    //
    // Returns the default (or 0.0) if the key is missing or the value cannot be parsed.
    // @param kv The KV store handle from open()
    // @param key The key to retrieve
    // @param default (optional) Float to return on miss or parse failure
    // @returns The parsed float or default
    // @example get_float(cache, "stats:rate") => 0.0 ~ "Missing key returns 0.0"
    // @example get_float(cache, "stats:rate", 1.5) => 1.5 ~ "Default on miss"
    // @example get_float(cache, "stats:rate", 2.5) => 2.5 ~ "\"none\" returns default"
    module.insert(
        "get_float".to_string(),
        Value::NativeFunction {
            name: "get_float".to_string(),
            arity: 2, // Variable: 2 or 3 args
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.len() < 2 || args.len() > 3 {
                    return Err(IntentError::type_error(
                        "get_float() requires 2 or 3 arguments (kv, key, default?)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "get_float() requires a string key".to_string(),
                        ))
                    }
                };

                let default_value = if args.len() == 3 {
                    match &args[2] {
                        Value::Float(f) => *f,
                        Value::Int(i) => *i as f64,
                        _ => {
                            return Err(IntentError::type_error(
                                "get_float() default must be a float".to_string(),
                            ))
                        }
                    }
                } else {
                    0.0
                };

                let backend = get_backend_type(&args[0])?;
                let result = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.get(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.get(&key)?
                    }
                };

                let raw = match result {
                    Some(v) => v.to_string(),
                    None => return Ok(Value::Float(default_value)),
                };
                let raw_trimmed = raw.trim();
                if raw_trimmed.is_empty() || raw_trimmed == "none" {
                    return Ok(Value::Float(default_value));
                }

                match raw_trimmed.parse::<f64>() {
                    Ok(n) => Ok(Value::Float(n)),
                    Err(_) => Ok(Value::Float(default_value)),
                }
            },
        },
    );

    // @ntnt get_json
    // @module std/kv
    // @signature get_json(kv: KVStore, key: String, default?: Any) -> Any
    // Get a value by key and parse it as JSON.
    //
    // Returns the default (or None) if the key is missing or JSON parsing fails.
    // @param kv The KV store handle from open()
    // @param key The key to retrieve
    // @param default (optional) Value to return on miss or parse failure
    // @returns The parsed JSON value or default
    // @example get_json(cache, "cache:site", None) => None ~ "Missing key returns None"
    // @example get_json(cache, "cache:site", map {}) => map {} ~ "Default on parse failure"
    // @example get_json(cache, "cache:site", map {}) => map {} ~ "\"none\" returns default"
    module.insert(
        "get_json".to_string(),
        Value::NativeFunction {
            name: "get_json".to_string(),
            arity: 2, // Variable: 2 or 3 args
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.len() < 2 || args.len() > 3 {
                    return Err(IntentError::type_error(
                        "get_json() requires 2 or 3 arguments (kv, key, default?)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "get_json() requires a string key".to_string(),
                        ))
                    }
                };

                let default_value = if args.len() == 3 {
                    args[2].clone()
                } else {
                    Value::none()
                };

                let backend = get_backend_type(&args[0])?;
                let result = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.get(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.get(&key)?
                    }
                };

                let value = match result {
                    Some(v) => v,
                    None => return Ok(default_value),
                };

                match value {
                    Value::Map(_)
                    | Value::Array(_)
                    | Value::Int(_)
                    | Value::Float(_)
                    | Value::Bool(_) => Ok(value),
                    Value::String(raw) => {
                        let raw_trimmed = raw.trim();
                        if raw_trimmed.is_empty() || raw_trimmed == "none" {
                            return Ok(default_value);
                        }

                        match parse_json_text(raw_trimmed) {
                            Ok(value) => Ok(value),
                            Err(_) => Ok(default_value),
                        }
                    }
                    Value::Unit => Ok(default_value),
                    other => Ok(other),
                }
            },
        },
    );

    // @ntnt get_str
    // @module std/kv
    // @signature get_str(kv: KVStore, key: String, default?: String) -> String
    // Get a value by key and convert it to a string.
    //
    // Returns the default (or empty string) if the key is missing or the value is empty/"none" after trimming.
    // @param kv The KV store handle from open()
    // @param key The key to retrieve
    // @param default (optional) String to return on miss or empty value
    // @returns The string value or default
    // @example get_str(cache, "user:name") => "" ~ "Missing key returns empty string"
    // @example get_str(cache, "user:name", "guest") => "guest" ~ "Default on miss"
    // @example get_str(cache, "user:name", "guest") => "guest" ~ "\"none\" returns default"
    // @example get_str(cache, "user:name") => "alice" ~ "Whitespace is trimmed"
    module.insert(
        "get_str".to_string(),
        Value::NativeFunction {
            name: "get_str".to_string(),
            arity: 2, // Variable: 2 or 3 args
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.len() < 2 || args.len() > 3 {
                    return Err(IntentError::type_error(
                        "get_str() requires 2 or 3 arguments (kv, key, default?)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "get_str() requires a string key".to_string(),
                        ))
                    }
                };

                let default_value = if args.len() == 3 {
                    match &args[2] {
                        Value::String(s) => s.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "get_str() default must be a string".to_string(),
                            ))
                        }
                    }
                } else {
                    "".to_string()
                };

                let backend = get_backend_type(&args[0])?;
                let result = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.get(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.get(&key)?
                    }
                };

                let raw = match result {
                    Some(v) => v.to_string(),
                    None => return Ok(Value::String(default_value)),
                };
                let raw_trimmed = raw.trim();
                if raw_trimmed.is_empty() || raw_trimmed == "none" {
                    return Ok(Value::String(default_value));
                }

                Ok(Value::String(raw_trimmed.to_string()))
            },
        },
    );

    // @ntnt set
    // @module std/kv
    // @signature set(kv: KVStore, key: String, value: Any, opts?: Map) -> Result<Unit, String>
    // Set a key-value pair in the KV store.
    //
    // Values are automatically serialized. Maps and arrays are stored as JSON.
    // `Some(x)` and `Ok(x)` are stored as `x`. Setting a value to None deletes
    // the key. KV rejects `Err`, functions and opaque values such as TCP sockets.
    // Do not store handles: KV handles can be saved as maps. Maps and lists can
    // nest up to 127 levels on SQLite or 126 on Redis/Valkey. A deeper value
    // is refused without changing the key or its expiry.
    // @param kv The KV store handle from open()
    // @param key The key to set
    // @param value The value to store (string, int, float, bool, map, or array)
    // @param opts Optional map with "ttl" key for expiration in seconds
    // @returns Result indicating success or error
    // @example set(cache, "user:123", map { "name": "Alice" }) ~ "Set without TTL"
    // @example set(cache, "session:abc", token, map { "ttl": 3600 }) ~ "Set with 1 hour TTL"
    module.insert(
        "set".to_string(),
        Value::NativeFunction {
            name: "set".to_string(),
            arity: 3, // variadic: 3-4 args (kv, key, value, opts?)
            max_arity: 4,
            requires: None,
            func: |args| {
                if args.len() < 3 || args.len() > 4 {
                    return Err(IntentError::type_error(
                        "set() requires 3-4 arguments (kv, key, value, opts?)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "set() requires a string key".to_string(),
                        ))
                    }
                };
                check_key_name(&key)?;

                let value = &args[2];

                let ttl = if args.len() == 4 {
                    match &args[3] {
                        Value::Map(opts) => opts.get("ttl").and_then(|v| match v {
                            Value::Int(i) => Some(*i),
                            _ => None,
                        }),
                        _ => None,
                    }
                } else {
                    None
                };

                let backend = get_backend_type(&args[0])?;
                match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.set(&key, value, ttl)?;
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.set(&key, value, ttl)?;
                    }
                }

                Ok(Value::ok(Value::Unit))
            },
        },
    );

    // @ntnt set_nx
    // @module std/kv
    // @signature set_nx(handle: KVStore, key: String, value: Any, opts?: Map) -> Result<Bool, String>
    // Set a key only if it doesn't already exist (atomic NX operation).
    //
    // Returns Ok(true) if the key was set (it did not exist before), or Ok(false)
    // if the key already existed. For SQLite, expired keys are treated as non-existent.
    // For Redis, uses SET NX which is atomic. Values are stored as `set` stores
    // them, including the same nesting limits. None is refused because there
    // is nothing to store.
    // @param handle The KV store handle from open()
    // @param key The key to set
    // @param value The value to store
    // @param opts Optional map with "ttl" key (seconds until expiry)
    // @returns Ok(true) if set, Ok(false) if key existed
    // @see_also set, get, del
    // @example set_nx(kv, "lock:job:123", "worker-1") => Ok(true) ~ "Acquire lock"
    // @example set_nx(kv, "lock:job:123", "worker-2") => Ok(false) ~ "Lock already held"
    // @example set_nx(kv, "session:abc", data, map { "ttl": 3600 }) ~ "Set with TTL"
    module.insert(
        "set_nx".to_string(),
        Value::NativeFunction {
            name: "set_nx".to_string(),
            arity: 3,
            max_arity: 4,
            requires: None,
            func: |args| {
                if args.len() < 3 {
                    return Err(IntentError::type_error(
                        "set_nx() requires at least 3 arguments (handle, key, value)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "set_nx() key must be a string".to_string(),
                        ))
                    }
                };
                check_key_name(&key)?;

                let ttl = if args.len() >= 4 {
                    match &args[3] {
                        Value::Map(opts) => match opts.get("ttl") {
                            Some(Value::Int(n)) => Some(*n),
                            Some(_) => {
                                return Err(IntentError::type_error(
                                    "set_nx() ttl must be an integer".to_string(),
                                ))
                            }
                            None => None,
                        },
                        Value::Unit => None,
                        _ => {
                            return Err(IntentError::type_error(
                                "set_nx() opts must be a map".to_string(),
                            ))
                        }
                    }
                } else {
                    None
                };

                let was_set = kv_set_nx(&args[0], &key, &args[2], ttl)?;
                Ok(Value::ok(Value::Bool(was_set)))
            },
        },
    );

    // @ntnt del
    // @module std/kv
    // @signature del(kv: KVStore, key: String) -> Result<Bool, String>
    // Delete a key from the KV store.
    //
    // Returns true if the key existed and was deleted, false if it didn't exist.
    // @param kv The KV store handle from open()
    // @param key The key to delete
    // @returns Result containing true if deleted, false if not found
    // @example del(cache, "user:123") ~ "Delete a key"
    module.insert(
        "del".to_string(),
        Value::NativeFunction {
            name: "del".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.len() != 2 {
                    return Err(IntentError::type_error(
                        "del() requires 2 arguments (kv, key)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "del() requires a string key".to_string(),
                        ))
                    }
                };

                let backend = get_backend_type(&args[0])?;
                let deleted = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.del(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.del(&key)?
                    }
                };

                Ok(Value::ok(Value::Bool(deleted)))
            },
        },
    );

    // @ntnt has
    // @module std/kv
    // @signature has(kv: KVStore, key: String) -> Result<Bool, String>
    // Check if a key exists in the KV store.
    //
    // Returns false for expired keys.
    // @param kv The KV store handle from open()
    // @param key The key to check
    // @returns Result containing true if exists, false otherwise
    // @example has(cache, "user:123") ~ "Check if key exists"
    module.insert(
        "has".to_string(),
        Value::NativeFunction {
            name: "has".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.len() != 2 {
                    return Err(IntentError::type_error(
                        "has() requires 2 arguments (kv, key)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "has() requires a string key".to_string(),
                        ))
                    }
                };

                let backend = get_backend_type(&args[0])?;
                let exists = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.has(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.has(&key)?
                    }
                };

                Ok(Value::ok(Value::Bool(exists)))
            },
        },
    );

    // @ntnt list
    // @module std/kv
    // @signature list(kv: KVStore, prefix?: String) -> Result<Array<String>, String>
    // List keys in the KV store, optionally filtered by prefix.
    //
    // Without a prefix, returns all keys (use sparingly on large stores).
    // @param kv The KV store handle from open()
    // @param prefix Optional prefix to filter keys
    // @returns Result containing array of matching key names
    // @example list(cache, "user:") ~ "List all user keys"
    // @example list(cache, "session:") ~ "List all session keys"
    // @example list(cache) ~ "List all keys"
    module.insert(
        "list".to_string(),
        Value::NativeFunction {
            name: "list".to_string(),
            arity: 1, // variadic: 1-2 args (kv, prefix?)
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.is_empty() || args.len() > 2 {
                    return Err(IntentError::type_error(
                        "list() requires 1-2 arguments (kv, prefix?)".to_string(),
                    ));
                }

                let prefix = if args.len() == 2 {
                    match &args[1] {
                        Value::String(s) => Some(s.clone()),
                        Value::Unit => None,
                        _ => {
                            return Err(IntentError::type_error(
                                "list() prefix must be a string".to_string(),
                            ))
                        }
                    }
                } else {
                    None
                };

                let backend = get_backend_type(&args[0])?;
                let keys = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.list(prefix.as_deref())?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.list(prefix.as_deref())?
                    }
                };

                let key_values: Vec<Value> = keys.into_iter().map(Value::String).collect();

                Ok(Value::ok(Value::array(key_values)))
            },
        },
    );

    // @ntnt expire
    // @module std/kv
    // @signature expire(kv: KVStore, key: String, seconds: Int) -> Result<Bool, String>
    // Set a TTL (time-to-live) on an existing key.
    //
    // Returns true if the key exists and TTL was set, false if key doesn't exist.
    // @param kv The KV store handle from open()
    // @param key The key to set expiration on
    // @param seconds Number of seconds until expiration
    // @returns Result containing true if TTL was set, false if key not found
    // @example expire(cache, "user:123", 600) ~ "Expire in 10 minutes"
    module.insert(
        "expire".to_string(),
        Value::NativeFunction {
            name: "expire".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.len() != 3 {
                    return Err(IntentError::type_error(
                        "expire() requires 3 arguments (kv, key, seconds)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "expire() requires a string key".to_string(),
                        ))
                    }
                };

                let seconds = match &args[2] {
                    Value::Int(i) => *i,
                    _ => {
                        return Err(IntentError::type_error(
                            "expire() requires an integer for seconds".to_string(),
                        ))
                    }
                };

                let backend = get_backend_type(&args[0])?;
                let success = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.expire(&key, seconds)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.expire(&key, seconds)?
                    }
                };

                Ok(Value::ok(Value::Bool(success)))
            },
        },
    );

    // @ntnt ttl
    // @module std/kv
    // @signature ttl(kv: KVStore, key: String) -> Result<Option<Int>, String>
    // Get the remaining TTL (time-to-live) for a key in seconds.
    //
    // Returns None if the key doesn't exist or has no expiration set.
    // @param kv The KV store handle from open()
    // @param key The key to check TTL for
    // @returns Result containing Some(seconds) or None
    // @example ttl(cache, "session:abc") ~ "Get remaining TTL"
    module.insert(
        "ttl".to_string(),
        Value::NativeFunction {
            name: "ttl".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.len() != 2 {
                    return Err(IntentError::type_error(
                        "ttl() requires 2 arguments (kv, key)".to_string(),
                    ));
                }

                let key = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "ttl() requires a string key".to_string(),
                        ))
                    }
                };

                let backend = get_backend_type(&args[0])?;
                let remaining = match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.ttl(&key)?
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.ttl(&key)?
                    }
                };

                let option_value = match remaining {
                    Some(secs) => Value::some(Value::Int(secs)),
                    None => Value::none(),
                };

                Ok(Value::ok(option_value))
            },
        },
    );

    // @ntnt flush
    // @module std/kv
    // @signature flush(kv: KVStore) -> Result<Unit, String>
    // Delete all keys from the KV store.
    //
    // Use with caution - this removes all data. Useful for tests and resets.
    // @param kv The KV store handle from open()
    // @returns Result indicating success or error
    // @example flush(cache) ~ "Clear all cached data"
    module.insert(
        "flush".to_string(),
        Value::NativeFunction {
            name: "flush".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "flush() requires 1 argument (kv)".to_string(),
                    ));
                }

                let backend = get_backend_type(&args[0])?;
                match backend {
                    KVBackend::SQLite => {
                        let kv_arc = get_sqlite_kv(&args[0])?;
                        let kv = kv_arc.lock().map_err(|e| {
                            IntentError::runtime_error(format!("KV lock error: {}", e))
                        })?;
                        kv.flush()?;
                    }
                    KVBackend::Redis => {
                        let kv_arc = get_redis_kv(&args[0])?;
                        let mut kv = lock_public_redis(&kv_arc)?;
                        kv.flush()?;
                    }
                }

                Ok(Value::ok(Value::Unit))
            },
        },
    );

    // @ntnt incr
    // @module std/kv
    // @signature incr(kv: KVStore, key: String) -> Result<Int, String>
    // Atomically increment an integer value by 1.
    //
    // If the key doesn't exist, it is created with value = 1 (effectively starting from 0).
    // Preserves any existing TTL on the key — does not reset it.
    // Redis 6.0+ and Valkey preserve the exact expiry with SET KEEPTTL.
    // @param kv The KV store handle from open()
    // @param key The key to increment
    // @returns The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.
    // @error Err ~ "Non-integer counter or overflow" fix: "Use an Int, not numeric text, and keep the change and result in the signed 64-bit range"
    // @see_also decr, incr_by, decr_by, expire, set
    // @example incr(kv, "page_views") => Ok(1) ~ "Increment a counter from zero"
    module.insert(
        "incr".to_string(),
        Value::NativeFunction {
            name: "incr".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                let key = parse_counter_key(args, "incr")?;
                native_counter_delta(&args[0], &key, 1)
            },
        },
    );

    // @ntnt decr
    // @module std/kv
    // @signature decr(kv: KVStore, key: String) -> Result<Int, String>
    // Atomically decrement an integer value by 1.
    // @param kv The KV store handle from open()
    // @param key The key to decrement
    // @returns The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.
    // @error Err ~ "Non-integer counter or overflow" fix: "Use an Int, not numeric text, and keep the change and result in the signed 64-bit range"
    // @see_also incr, incr_by, decr_by
    // @example decr(kv, "stock") => Ok(-1) ~ "Decrement a missing counter from zero"
    module.insert(
        "decr".to_string(),
        Value::NativeFunction {
            name: "decr".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                let key = parse_counter_key(args, "decr")?;
                native_counter_delta(&args[0], &key, -1)
            },
        },
    );

    // @ntnt incr_by
    // @module std/kv
    // @signature incr_by(kv: KVStore, key: String, amount: Int) -> Result<Int, String>
    // Atomically increment an integer value by amount.
    // @param kv The KV store handle from open()
    // @param key The key to increment
    // @param amount Integer to add
    // @returns The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.
    // @error Err ~ "Non-integer counter or overflow" fix: "Use an Int, not numeric text, and keep the change and result in the signed 64-bit range"
    // @see_also incr, decr, decr_by
    // @example incr_by(kv, "score", 10) => Ok(10) ~ "Add 10 to a score counter"
    module.insert(
        "incr_by".to_string(),
        Value::NativeFunction {
            name: "incr_by".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| {
                let key = parse_counter_key(args, "incr_by")?;
                let amount = parse_counter_amount(args, 2, "incr_by")?;
                native_counter_delta(&args[0], &key, amount)
            },
        },
    );

    // @ntnt decr_by
    // @module std/kv
    // @signature decr_by(kv: KVStore, key: String, amount: Int) -> Result<Int, String>
    // Atomically decrement an integer value by amount.
    // @param kv The KV store handle from open()
    // @param key The key to decrement
    // @param amount Integer to subtract
    // @returns The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.
    // @error Err ~ "Non-integer counter or overflow" fix: "Use an Int, not numeric text, and keep the change and result in the signed 64-bit range"
    // @see_also incr, decr, incr_by
    // @example decr_by(kv, "stock", 3) => Ok(-3) ~ "Subtract 3 from a counter"
    module.insert(
        "decr_by".to_string(),
        Value::NativeFunction {
            name: "decr_by".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| {
                let key = parse_counter_key(args, "decr_by")?;
                let amount = parse_counter_amount(args, 2, "decr_by")?;
                let Some(delta) = amount.checked_neg() else {
                    return Ok(Value::err(Value::String(
                        "decr_by() amount is out of range".to_string(),
                    )));
                };
                native_counter_delta(&args[0], &key, delta)
            },
        },
    );

    module
}

// ============================================================================
// Public API for cross-module use (used by std/jobs)
// ============================================================================

pub(crate) fn open_scoped_kv(url: &str, options: Option<&Value>) -> Result<OwnedKvHandle> {
    Ok(OwnedKvHandle {
        handle: open_public_kv(url, options)?,
        owner: Owner::Scope,
    })
}

pub(super) fn timeout_ms(key: &str, value: &Value) -> Result<Duration> {
    let limit = match value {
        Value::Int(n) if (1..=i64::from(u32::MAX)).contains(n) => Duration::from_millis(*n as u64),
        _ => {
            return Err(IntentError::type_error(format!(
                "KV option '{key}' requires an integer from 1 to 4294967295 milliseconds"
            )))
        }
    };
    if std::time::Instant::now().checked_add(limit).is_none() {
        return Err(IntentError::type_error(format!(
            "KV option '{key}' exceeds the monotonic clock range"
        )));
    }
    Ok(limit)
}

fn public_timeouts(url: &str, options: Option<&Value>) -> Result<KvTimeouts> {
    let mut policy = KvTimeouts::default();
    let Some(options) = options else {
        return Ok(policy);
    };
    let Value::Map(options) = options else {
        return Err(IntentError::type_error("KV options must be a map"));
    };
    if !options.is_empty() && !crate::stdlib::redis_tls::is_redis_url(url) {
        return Err(IntentError::type_error(
            "KV timeout options require Redis or Valkey",
        ));
    }
    for (key, value) in options {
        let budget = match key.as_str() {
            "connect_timeout_ms" => &mut policy.connect,
            "operation_timeout_ms" => &mut policy.operation,
            "idle_timeout_ms" => &mut policy.idle,
            _ => {
                return Err(IntentError::type_error(format!(
                    "Unknown KV timeout option '{key}'"
                )))
            }
        };
        *budget = Some(timeout_ms(key, value)?);
    }
    Ok(policy)
}

fn open_public_kv(url: &str, options: Option<&Value>) -> Result<Value> {
    let policy = public_timeouts(url, options)?;
    open_store(
        url,
        Some(rand::random()),
        |_, url| RedisKV::with_timeouts(url, policy),
        SQLiteKV::new,
    )
}

// SQLite rejects mode=rw/rwc with SQLITE_OPEN_READ_ONLY. Narrow only that
// option; parsing the path as a URL could change a relative filename.
fn sqlite_reader_path(path: &str) -> String {
    let fragment = path.find('#').unwrap_or(path.len());
    let (uri, suffix) = path.split_at(fragment);
    let Some((file, query)) = uri.split_once('?').filter(|_| uri.starts_with("file:")) else {
        return path.to_owned();
    };
    let options = query
        .split('&')
        .map(|part| {
            if let Some((name, value)) = part.split_once('=') {
                if urlencoding::decode(name).is_ok_and(|s| s == "mode")
                    && urlencoding::decode(value).is_ok_and(|s| matches!(s.as_ref(), "rw" | "rwc"))
                {
                    return "mode=ro";
                }
            }
            part
        })
        .collect::<Vec<_>>()
        .join("&");
    format!("{file}?{options}{suffix}")
}

#[cfg(test)]
pub(crate) fn open_job_reader(url: &str) -> Result<OwnedKvHandle> {
    open_queue_reader(url, Default::default())
}

/// A cold inspection must not create an empty queue, install schema or
/// enlist SQLite in TTL maintenance. Drop the scoped reader after use.
pub(super) fn open_queue_reader(url: &str, timeouts: KvTimeouts) -> Result<OwnedKvHandle> {
    let handle = open_store(
        url,
        Some(rand::random()),
        |id, url| RedisKV::queue(id, url, timeouts, None),
        |url| {
            use rusqlite::OpenFlags;
            let path = url.strip_prefix("sqlite:").unwrap_or(url);
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI;
            let conn =
                Connection::open_with_flags(sqlite_reader_path(path), flags).map_err(|_| {
                    IntentError::runtime_error(
                        "Cannot open the existing SQLite job store for inspection",
                    )
                })?;
            Ok(SQLiteKV {
                conn,
                clock: ExpiryClock::default(),
            })
        },
    )?;
    Ok(OwnedKvHandle {
        handle,
        owner: Owner::Scope,
    })
}

fn close_public_kv(handle: &Value) -> std::result::Result<bool, &'static str> {
    const INVALID: &str = "Invalid KV close handle";
    let Value::Map(map) = handle else {
        return Err(INVALID);
    };
    let (Some(Value::Int(id)), Some(Value::String(token))) =
        (map.get("_kv_store_id"), map.get("_kv_close"))
    else {
        return Err(INVALID);
    };
    if *id <= 0 || token.len() != 32 {
        return Err(INVALID);
    }
    let key = u128::from_str_radix(token, 16).map_err(|_| INVALID)?;
    match get_backend_type(handle).map_err(|_| INVALID)? {
        KVBackend::SQLite => detach(&SQLITE_KV_REGISTRY, *id as u64, Some(key)),
        KVBackend::Redis => detach(&REDIS_KV_REGISTRY, *id as u64, Some(key)),
    }
}

/// Internal job handles use the `sqlite:` prefix and cannot be closed by app code.
pub fn open_kv(url: &str) -> Result<Value> {
    open_job_store(url, None)
}

/// Only the primary selection initializes a new namespace. Temporary worker
/// selections verify privately and must not install a format marker.
pub(crate) fn open_queue(url: &str, timeouts: KvTimeouts) -> Result<Value> {
    select_queue(url, timeouts, None)
}

#[cfg(test)]
pub(crate) fn open_scoped_job_store(url: &str) -> Result<OwnedKvHandle> {
    open_replay_queue(url, Default::default())
}

pub(super) fn open_replay_queue(url: &str, timeouts: KvTimeouts) -> Result<OwnedKvHandle> {
    Ok(OwnedKvHandle {
        handle: select_queue(url, timeouts, Some(rand::random()))?,
        owner: Owner::Scope,
    })
}

fn select_queue(url: &str, timeouts: KvTimeouts, close_key: Option<u128>) -> Result<Value> {
    let initialize = close_key.is_none();
    let handle = open_store(
        url,
        close_key,
        |id, url| RedisKV::queue(id, url, timeouts, None),
        |url| {
            let db = SQLiteKV::new(url.strip_prefix("sqlite:").unwrap_or(url))?;
            job_leases::format::sqlite(&db.conn, initialize)?;
            Ok(db)
        },
    )?;
    if get_backend_type(&handle)? == KVBackend::Redis {
        let checked = job_leases::require_supported_server(&handle)
            .and_then(|_| job_leases::format::redis(&handle, initialize));
        if let Err(error) = checked {
            if let Value::Map(fields) = &handle {
                if let Some(Value::Int(id)) = fields.get("_kv_store_id") {
                    let _ = detach(&REDIS_KV_REGISTRY, *id as u64, close_key);
                }
            }
            return Err(error);
        }
    }
    Ok(handle)
}

fn open_job_store(url: &str, close_key: Option<u128>) -> Result<Value> {
    open_store(url, close_key, RedisKV::job_store, |url| {
        SQLiteKV::new(url.strip_prefix("sqlite:").unwrap_or(url))
    })
}

fn open_store(
    url: &str,
    close_key: Option<u128>,
    redis: impl FnOnce(u64, &str) -> Result<RedisKV>,
    sqlite: impl FnOnce(&str) -> Result<SQLiteKV>,
) -> Result<Value> {
    let id = next_id()?;
    let backend = if crate::stdlib::redis_tls::is_redis_url(url) {
        register(&REDIS_KV_REGISTRY, id, url, redis(id, url)?, close_key);
        crate::stdlib::redis_tls::backend_name(url)
    } else {
        register(&SQLITE_KV_REGISTRY, id, url, sqlite(url)?, close_key);
        "sqlite"
    };
    let mut map = HashMap::from([
        ("_backend".to_string(), Value::String(backend.to_string())),
        ("_kv_store_id".to_string(), Value::Int(id as i64)),
    ]);
    if let Some(key) = close_key {
        map.insert("_kv_close".into(), Value::String(format!("{key:032x}")));
    }
    Ok(Value::Map(map))
}

#[cfg(test)]
pub(crate) fn open_owned_kv(url: &str, timeout: Duration) -> Result<OwnedKvHandle> {
    open_private_queue(url, timeout, Default::default())
}

/// The optional application budget cannot extend a private attempt while
/// the worker could instead fall back to its shared connection.
pub(super) fn open_private_queue(
    url: &str,
    ceiling: Duration,
    timeouts: KvTimeouts,
) -> Result<OwnedKvHandle> {
    if !crate::stdlib::redis_tls::is_redis_url(url) {
        return Err(IntentError::runtime_error(
            "Bounded owned connections require Redis or Valkey",
        ));
    }
    let id = next_id()?;
    let kv = RedisKV::queue(id, url, timeouts, Some(ceiling))?;
    register(&REDIS_KV_REGISTRY, id, url, kv, None);
    let backend_name = crate::stdlib::redis_tls::backend_name(url);
    let mut map = HashMap::new();
    map.insert(
        "_backend".to_string(),
        Value::String(backend_name.to_string()),
    );
    map.insert("_kv_store_id".to_string(), Value::Int(id as i64));
    Ok(OwnedKvHandle {
        handle: Value::Map(map),
        owner: Owner::Worker(id),
    })
}

/// Set a key-value pair in a KV store handle.
pub fn kv_set(handle: &Value, key: &str, value: &Value, ttl: Option<i64>) -> Result<()> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.set(key, value, ttl)?;
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.set(key, value, ttl)?;
        }
    }
    Ok(())
}

/// Get a value from a KV store handle. Returns Value::Unit if not found.
pub fn kv_get(handle: &Value, key: &str) -> Result<Value> {
    Ok(kv_get_optional(handle, key)?.unwrap_or(Value::Unit))
}

// Preserve a present but undecodable value (Some(Unit)) for strict readers.
pub(crate) fn kv_get_optional(handle: &Value, key: &str) -> Result<Option<Value>> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.get(key)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.get(key)
        }
    }
}

/// Delete a key from a KV store handle.
pub fn kv_del(handle: &Value, key: &str) -> Result<bool> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.del(key)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.del(key)
        }
    }
}

/// List keys by optional prefix from a KV store handle.
pub fn kv_list(handle: &Value, prefix: Option<&str>) -> Result<Vec<String>> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.list(prefix)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.list(prefix)
        }
    }
}

/// Claim the first key matching a prefix from a KV store handle.
/// Returns Some((key, value)) or None if no matching key exists.
/// The claimed key is deleted from the store.
///
/// `floor`: if provided, only claim keys where `key >= floor`. Used by band workers
/// to restrict claims to their priority range.
///
/// `ceiling`: if provided, only claim keys where `key <= ceiling`. Used by the
/// job worker to skip future-scheduled jobs without claiming and re-enqueuing.
///
/// Atomicity: SQLite uses `BEGIN IMMEDIATE` for full transaction safety.
/// Redis/Valkey uses an atomic Lua script via EVAL (KEYS+sort+GET+DEL in one operation).
pub fn kv_claim(
    handle: &Value,
    prefix: &str,
    floor: Option<&str>,
    ceiling: Option<&str>,
) -> Result<Option<(String, Value)>> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.claim(prefix, floor, ceiling)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.claim(prefix, floor, ceiling)
        }
    }
}

/// Atomically set a key only if it doesn't already exist.
///
/// Returns `Ok(true)` if the key was set, `Ok(false)` if the key already existed.
/// SQLite: `DELETE` expired + `INSERT OR IGNORE`. Redis: `SET NX [EX ttl]`.
pub fn kv_set_nx(handle: &Value, key: &str, value: &Value, ttl: Option<i64>) -> Result<bool> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.set_nx(key, value, ttl)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = lock_public_redis(&kv_arc)?;
            kv.set_nx(key, value, ttl)
        }
    }
}

/// Atomically increment an integer value. Creates key if missing; preserves existing TTL.
pub fn kv_incr(handle: &Value, key: &str, amount: i64) -> Result<i64> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.incr(key, amount)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.incr(key, amount)
        }
    }
}

/// Set a TTL on an existing key. Returns true if the key exists and TTL was set.
pub fn kv_expire(handle: &Value, key: &str, seconds: i64) -> Result<bool> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.expire(key, seconds)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.expire(key, seconds)
        }
    }
}

/// Read the remaining TTL (in seconds) for a key.
/// Returns `Ok(Some(seconds))` if a TTL is set, `Ok(None)` if the key has no expiry.
/// Also returns `Ok(None)` if the key does not exist (callers should check existence
/// separately with `kv_get` if the distinction matters).
/// Returns an error on backend failure.
pub fn kv_ttl(handle: &Value, key: &str) -> Result<Option<i64>> {
    let backend = get_backend_type(handle)?;
    match backend {
        KVBackend::SQLite => {
            let kv_arc = get_sqlite_kv(handle)?;
            let kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.ttl(key)
        }
        KVBackend::Redis => {
            let kv_arc = get_redis_kv(handle)?;
            let mut kv = kv_arc
                .lock()
                .map_err(|e| IntentError::runtime_error(format!("KV lock error: {}", e)))?;
            kv.ttl(key)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod redis_counters;

    fn get_fn(
        module: &HashMap<String, Value>,
        name: &str,
    ) -> fn(&[Value]) -> crate::error::Result<Value> {
        match module.get(name) {
            Some(Value::NativeFunction { func, .. }) => *func,
            _ => panic!("Function {} not found", name),
        }
    }

    fn unwrap_ok(value: Value) -> Value {
        match value {
            Value::EnumValue {
                variant, values, ..
            } if variant == "Ok" => values.into_iter().next().unwrap_or(Value::Unit),
            other => panic!("Expected Ok result, got {:?}", other),
        }
    }

    fn unwrap_err(value: Value) -> Value {
        match value {
            Value::EnumValue {
                variant, values, ..
            } if variant == "Err" => values.into_iter().next().unwrap_or(Value::Unit),
            other => panic!("Expected Err result, got {:?}", other),
        }
    }

    /// Run `open` on another thread and return its error; a missing deadline
    /// fails the test at the hang guard instead of hanging it.
    fn open_error(open: impl FnOnce() -> Result<()> + Send + 'static) -> String {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(match open() {
                Ok(()) => "opened a store on a stand-in that never answers".to_string(),
                Err(error) => error.to_string(),
            });
        });
        result
            .recv_timeout(crate::stdlib::redis_test_server::HANG_GUARD)
            .unwrap_or_else(|_| panic!("still connecting at the hang guard"))
    }

    #[test]
    fn open_gives_up_on_a_stalled_tls_handshake_at_the_default_deadline() {
        use crate::stdlib::redis_test_server::{self as stand_in, Event, Plan};
        let server = stand_in::start(vec![Plan::StallHandshake], None);
        let url = format!("rediss://127.0.0.1:{}/0", server.port);
        // The default is 10 seconds; the stand-in never answers, so 1 is hit too.
        let error = open_error(move || {
            crate::stdlib::redis_tls::with_default_connect_timeout(Duration::from_secs(1), || {
                open_kv(&url).map(|_| ())
            })
        });
        let event = server.next();
        assert!(
            matches!(event, Event::Stalled { first: 0x16, .. }),
            "{event:?}"
        );
        assert!(error.contains("Failed to connect to Redis"), "{error}");
        assert!(error.contains("timed out: no answer within 1s"), "{error}");
        let event = server.next();
        assert!(matches!(event, Event::ClosedByClient { .. }), "{event:?}");
    }

    #[test]
    fn owned_connections_bound_setup_by_the_callers_deadline() {
        use crate::stdlib::redis_test_server::{self as stand_in, Event, Plan};
        let server = stand_in::start(vec![Plan::StallSetup], None);
        let url = format!("redis://127.0.0.1:{}/0", server.port);
        let error =
            open_error(move || open_owned_kv(&url, Duration::from_millis(1500)).map(|_| ()));
        let event = server.next();
        assert!(
            matches!(event, Event::Stalled { first: b'*', .. }),
            "{event:?}"
        );
        assert!(
            error.contains("timed out: no answer within 1.5s"),
            "{error}"
        );
        let event = server.next();
        assert!(matches!(event, Event::ClosedByClient { .. }), "{event:?}");
    }

    #[test]
    fn test_sqlite_kv_ttl_cleanup_bounded_and_preserves_live_keys() {
        // An unregistered store makes batch boundaries deterministic.
        let kv = SQLiteKV::new(":memory:").unwrap();
        for i in 0..SQLITE_TTL_BATCH_SIZE + 3 {
            kv.set(&format!("expired:{i}"), &Value::Int(1), Some(-1))
                .unwrap();
        }
        kv.set("future", &Value::Int(2), Some(3600)).unwrap();
        kv.set("permanent", &Value::Int(3), None).unwrap();
        kv.set("renewed", &Value::Int(4), Some(-1)).unwrap();
        kv.set("renewed", &Value::Int(5), Some(3600)).unwrap();
        let now = now_unix();
        // Include a row expiring exactly at the sweep cutoff.
        kv.conn
            .execute(
                "UPDATE _kv SET expires_at = ? WHERE key = 'expired:0'",
                [now],
            )
            .unwrap();
        let count = || {
            kv.conn
                .query_row("SELECT COUNT(*) FROM _kv", [], |row| row.get::<_, i64>(0))
                .map(|n| usize::try_from(n).unwrap())
                .unwrap()
        };
        assert_eq!(count(), SQLITE_TTL_BATCH_SIZE + 6);
        assert_eq!(kv.delete_expired(now).unwrap(), SQLITE_TTL_BATCH_SIZE);
        assert_eq!(count(), 6);
        assert_eq!(kv.delete_expired(now).unwrap(), 3);
        assert_eq!(count(), 3);
        assert_eq!(kv.delete_expired(now).unwrap(), 0);
        for (key, expected) in [("future", 2), ("permanent", 3), ("renewed", 5)] {
            assert!(matches!(kv.get(key).unwrap(), Some(Value::Int(n)) if n == expected));
        }
    }

    tokio::task_local! {
        static DELETE_TIMEOUT: std::cell::Cell<Option<i64>>;
    }

    fn busy_timeout(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap()
    }

    // The setting SQLite applies if the DELETE finds the database locked: no
    // wait at all, or its busy handler. Sampled just before the DELETE runs.
    pub(super) fn observe_delete(conn: &Connection) {
        let _ = DELETE_TIMEOUT.try_with(|sample| sample.set(Some(busy_timeout(conn))));
    }

    /// One cleanup pass, with the busy timeout it ran the DELETE under.
    fn cleanup_at_delete(kv: &SQLiteKV, now: i64) -> (rusqlite::Result<usize>, Option<i64>) {
        DELETE_TIMEOUT.sync_scope(std::cell::Cell::new(None), || {
            let result = kv.delete_expired(now);
            (result, DELETE_TIMEOUT.with(|sample| sample.get()))
        })
    }

    #[test]
    fn test_sqlite_kv_ttl_cleanup_skips_database_lock_and_restores_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("locked.db");
        let mut kv = SQLiteKV::new(path.to_str().unwrap()).unwrap();
        // Writes and cleanup share one fixed clock, so expiry is not a race
        // with the wall clock.
        const NOW: i64 = 1_000;
        kv.clock.fixed = Some(NOW);
        kv.set("expired", &Value::Int(1), Some(-1)).unwrap();
        kv.set("live", &Value::Int(2), Some(3600)).unwrap();
        // A distinctive caller setting that cleanup must restore. A correct
        // cleanup never waits for it.
        let prior = 1_987;
        kv.conn.pragma_update(None, "busy_timeout", prior).unwrap();
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

        // Under the writer lock the DELETE runs with no busy handler, so it
        // fails with SQLITE_BUSY instead of waiting, and the caller's setting
        // comes back afterwards.
        let (result, at_delete) = cleanup_at_delete(&kv, NOW);
        assert_eq!(
            at_delete,
            Some(0),
            "busy timeout when the DELETE met the lock"
        );
        assert_eq!(
            result.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert_eq!(busy_timeout(&kv.conn), prior);

        blocker.execute_batch("ROLLBACK").unwrap();
        let (result, at_delete) = cleanup_at_delete(&kv, NOW);
        assert_eq!(at_delete, Some(0));
        assert_eq!(result.unwrap(), 1);
        assert_eq!(busy_timeout(&kv.conn), prior);
        // An independent connection sees the expired row gone and the live one kept.
        let keys = blocker
            .prepare("SELECT key FROM _kv ORDER BY key")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(keys, ["live"]);
    }

    #[test]
    fn test_sqlite_kv_ttl_cleanup_while_idle() {
        // A busy store must not prevent idle cleanup of other registered stores.
        let busy_handle = open_kv(":memory:").unwrap();
        let busy_store = get_sqlite_kv(&busy_handle).unwrap();
        let _busy_guard = busy_store.lock().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("idle.db");
        let handle = open_kv(path.to_str().unwrap()).unwrap();
        kv_set(&handle, "expired", &Value::Int(1), Some(1)).unwrap();
        kv_set(&handle, "persistent", &Value::Int(2), None).unwrap();
        let observer = Connection::open(&path).unwrap();
        let count = || {
            observer
                .query_row("SELECT COUNT(*) FROM _kv", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(count(), 2, "fixture must contain physical rows");

        // No KV calls after setup: only an independent SQL reader observes cleanup.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        while count() == 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(
            count(),
            1,
            "idle maintenance must physically delete expired rows"
        );
        assert_eq!(
            observer
                .query_row("SELECT key FROM _kv", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "persistent"
        );
    }

    #[test]
    fn scoped_store_releases_on_unwind() {
        let scoped = open_scoped_kv(":memory:", None).unwrap();
        let escaped = scoped.value().clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _store = scoped;
            panic!("callback unwound");
        }));
        assert!(result.is_err());
        assert!(get_sqlite_kv(&escaped).is_err());
        assert_eq!(close_public_kv(&escaped), Ok(false));
    }

    #[test]
    fn redis_close_drains_the_acquired_connection_without_replaying_a_write() {
        use crate::stdlib::redis_test_server::{self, Event, Plan};
        let server = redis_test_server::start(vec![Plan::Serve, Plan::Serve], None);
        let url = format!("valkey://127.0.0.1:{}/0", server.port);
        let store = open_public_kv(&url, None).unwrap();
        let old = get_redis_kv(&store).unwrap();
        assert_eq!(close_public_kv(&store), Ok(true));
        let replacement = open_public_kv(&url, None).unwrap();
        assert_eq!(close_public_kv(&store), Ok(false));
        assert!(kv_get(&store, "stale").is_err());
        // A call already holding the connection can finish even after replacement.
        let _: () = old.lock().unwrap().conn.set("key", "only once").unwrap();
        drop(old);
        let Event::Served {
            connection: 0,
            commands,
        } = server.next()
        else {
            panic!("old connection not closed")
        };
        assert_eq!(commands.iter().filter(|cmd| *cmd == "SET").count(), 1);
        kv_get(&replacement, "probe").unwrap();
        assert_eq!(close_public_kv(&replacement), Ok(true));
        let Event::Served {
            connection: 1,
            commands,
        } = server.next()
        else {
            panic!("replacement not closed")
        };
        assert!(!commands.iter().any(|cmd| cmd == "SET"));
    }

    #[test]
    fn kv_options_reject_unsupported_or_unrepresentable_values_before_setup() {
        let module = create_kv_module();
        let open = get_fn(&module, "open");
        for (name, value) in [
            ("connect_timeout_ms", Value::Int(0)),
            ("connect_timeout_ms", Value::Float(1.5)),
            ("connect_timeout_ms", Value::Int(i64::MAX)),
            ("idle_timeout_ms", Value::Int(0)),
            ("idle_timeout_ms", Value::Int(i64::from(u32::MAX) + 1)),
            ("idle_timeout_ms", Value::Float(0.5)),
            ("operation_timeout_ms", Value::Int(-1)),
            ("operation_timeout_ms", Value::Int(i64::from(u32::MAX) + 1)),
            (
                "operation_timeout_ms",
                Value::String("omitted-value".into()),
            ),
            ("operation_timeout", Value::Int(30)),
        ] {
            let options = Value::Map(HashMap::from([(name.into(), value)]));
            let err = open(&[Value::String("redis://".into()), options])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(name) && !err.contains("omitted-value"),
                "{err}"
            );
        }
    }

    #[test]
    fn public_close_detaches_only_its_store_and_allows_in_flight_work() {
        let module = create_kv_module();
        let open = get_fn(&module, "open");
        let close = get_fn(&module, "close");
        let handle = unwrap_ok(open(&[Value::String(":memory:".into())]).unwrap());
        let alias = handle.clone();
        let acquired = get_sqlite_kv(&alias).unwrap();
        let guard = acquired.lock().unwrap();
        let other = unwrap_ok(open(&[Value::String(":memory:".into())]).unwrap());
        let Value::Map(mut forged) = handle.clone() else {
            unreachable!()
        };
        let Value::Map(ref fields) = other else {
            unreachable!()
        };
        forged.insert("_kv_store_id".into(), fields["_kv_store_id"].clone());
        unwrap_err(close(&[Value::Map(forged)]).unwrap());
        assert!(get_sqlite_kv(&other).is_ok());
        // Hold the actual operation lock across close: it can only take the registry lock.
        assert!(matches!(
            unwrap_ok(close(&[handle]).unwrap()),
            Value::Bool(true)
        ));
        guard.set("done", &Value::Int(1), None).unwrap();
        assert!(matches!(guard.get("done").unwrap(), Some(Value::Int(1))));
        assert!(matches!(
            unwrap_ok(close(std::slice::from_ref(&alias)).unwrap()),
            Value::Bool(false)
        ));
        let failure = kv_get(&alias, "done").unwrap_err().to_string();
        assert!(failure.contains("Invalid or closed KV store"), "{failure}");
        assert!(matches!(
            unwrap_ok(close(&[other]).unwrap()),
            Value::Bool(true)
        ));
    }

    #[test]
    fn test_sqlite_kv_basic_operations() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Test set and get
        kv.set("key1", &Value::String("value1".to_string()), None)
            .unwrap();
        let result = kv.get("key1").unwrap();
        assert!(matches!(result, Some(Value::String(s)) if s == "value1"));

        // Test missing key
        let result = kv.get("nonexistent").unwrap();
        assert!(result.is_none());

        // Test has
        assert!(kv.has("key1").unwrap());
        assert!(!kv.has("nonexistent").unwrap());

        // Test del
        assert!(kv.del("key1").unwrap());
        assert!(!kv.del("key1").unwrap()); // Already deleted
        assert!(!kv.has("key1").unwrap());
    }

    #[test]
    fn test_sqlite_kv_types() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Test int
        kv.set("int_key", &Value::Int(42), None).unwrap();
        let result = kv.get("int_key").unwrap();
        assert!(matches!(result, Some(Value::Int(42))));

        // Test float
        kv.set("float_key", &Value::Float(12.34), None).unwrap();
        let result = kv.get("float_key").unwrap();
        assert!(matches!(result, Some(Value::Float(f)) if (f - 12.34).abs() < 0.001));

        // Test bool
        kv.set("bool_key", &Value::Bool(true), None).unwrap();
        let result = kv.get("bool_key").unwrap();
        assert!(matches!(result, Some(Value::Bool(true))));

        // Test map
        let mut map = HashMap::new();
        map.insert("name".to_string(), Value::String("Alice".to_string()));
        map.insert("age".to_string(), Value::Int(30));
        kv.set("map_key", &Value::Map(map), None).unwrap();
        let result = kv.get("map_key").unwrap();
        assert!(matches!(result, Some(Value::Map(_))));
    }

    #[test]
    fn test_sqlite_kv_ttl() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Set with TTL
        kv.set("ttl_key", &Value::String("expires".to_string()), Some(3600))
            .unwrap();

        // Check TTL
        let ttl = kv.ttl("ttl_key").unwrap();
        assert!(matches!(ttl, Some(t) if t > 3500 && t <= 3600));

        // Set expire on existing key
        kv.set("no_ttl", &Value::String("value".to_string()), None)
            .unwrap();
        assert!(kv.expire("no_ttl", 600).unwrap());
        let ttl = kv.ttl("no_ttl").unwrap();
        assert!(matches!(ttl, Some(t) if t > 500 && t <= 600));
    }

    #[test]
    fn sqlite_key_decode_failure_does_not_shorten_the_list() {
        let kv = SQLiteKV::new(":memory:").unwrap();
        kv.conn.execute("INSERT INTO _kv(key,value) VALUES ('jobs:data:ok','x'), ('jobs:data:' || CAST(x'ffffffffffffffffff' AS TEXT), 'x')", []).unwrap();
        assert!(kv.list(Some("jobs:data:")).is_err());
        assert!(kv.list(None).is_err());
    }

    #[test]
    fn a_prefix_is_text_and_not_a_pattern() {
        let dir = tempfile::tempdir().unwrap();
        let kv = SQLiteKV::new(dir.path().join("p.db").to_str().unwrap()).unwrap();
        let names = [
            "%", "___", "bob", "alice", "Alice", "john_doe", "johnxdoe", "é",
        ];
        for name in names {
            kv.set(&format!("note:{name}:1"), &Value::Int(1), None)
                .unwrap();
        }
        for name in names {
            let prefix = format!("note:{name}:");
            assert_eq!(kv.list(Some(&prefix)).unwrap(), [format!("{prefix}1")]);
        }
        assert_eq!(kv.list(Some("note:")).unwrap().len(), names.len());
        assert_eq!(kv.list(Some("")).unwrap().len(), names.len());
        let (key, _) = kv.claim("note:%:", None, None).unwrap().unwrap();
        assert_eq!(key, "note:%:1");
        assert!(kv.claim("note:%:", None, None).unwrap().is_none());
        assert_eq!(escape_pattern(r"a*b?[c]\"), r"a\*b\?\[c\]\\");
    }

    #[test]
    fn text_that_looks_like_an_envelope_stays_text() {
        for text in [
            r#"{"__ntnt_t":"map","v":{"role":"admin"}}"#,
            r#"{"__ntnt_t":"string","v":"x"}"#,
            r#"{"__ntnt_t":"int","v":1}"#,
            "plain",
            "{}",
        ] {
            let stored = serialize_value_envelope("KV", &Value::String(text.to_string())).unwrap();
            match decode_envelope(&stored) {
                Some(Value::String(back)) => assert_eq!(back, text),
                Some(other) => panic!("{other:?}"),
                None => assert_eq!(stored, text),
            }
        }
        // Ordinary text is still stored as it is, for older versions to read.
        assert_eq!(
            serialize_value_envelope("KV", &Value::String("plain".into())).unwrap(),
            "plain"
        );
    }

    #[test]
    fn redis_text_from_before_float_roundtripping_stays_text() {
        // 0.6.12 rejected these numbers as out of range and stored the
        // strings verbatim. Read those bytes, not a new writer's output.
        for raw in [
            r#"{"__ntnt_t":"float","v":1.7976931348623158e308}"#,
            r#"{"__ntnt_t":"map","v":{"n":[-1.7976931348623158e308]}}"#,
            r#"{"__ntnt_t":"int","v":1.7976931348623158e308,"v":3}"#,
        ] {
            assert!(matches!(deserialize_value_envelope(raw, None), Value::String(s) if s == raw));
        }
        // A real maximum Float written by NTNT is still a number.
        let raw = serialize_value_envelope("KV", &Value::Float(f64::MAX)).unwrap();
        assert!(matches!(decode_envelope(&raw), Some(Value::Float(n)) if n == f64::MAX));
        assert!(matches!(
            decode_envelope(r#"{"v":7,"__ntnt_t":"int"}"#),
            Some(Value::Int(7))
        ));
    }

    #[test]
    fn redis_text_is_escaped_even_when_only_the_old_reader_accepts_the_number() {
        let raw = r#"{"__ntnt_t":"float","v":1.79769313486231581e308}"#;
        let stored = serialize_value_envelope("KV", &Value::String(raw.into())).unwrap();
        assert_eq!(
            stored,
            serde_json::json!({"__ntnt_t":"string", "v":raw}).to_string()
        );
        assert!(matches!(decode_envelope(&stored), Some(Value::String(s)) if s == raw));
    }

    #[test]
    fn redis_lua_counter_notation_is_not_returned_as_text() {
        for (raw, expected) in [
            (r#"{"v":1e+14,"__ntnt_t":"int"}"#, 100_000_000_000_000),
            (r#"{"__ntnt_t":"int","v":-1.2e+14}"#, -120_000_000_000_000),
        ] {
            assert!(
                matches!(decode_envelope(raw), Some(Value::Int(n)) if n == expected),
                "{raw}"
            );
        }
    }

    #[test]
    fn an_app_cannot_write_the_type_of_another_key() {
        for key in ["alice:__type", ":__type"] {
            assert!(check_key_name(key).is_err());
        }
        check_key_name("alice:type").unwrap();
    }

    #[test]
    fn test_sqlite_kv_list() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Set some keys
        kv.set("user:1", &Value::String("alice".to_string()), None)
            .unwrap();
        kv.set("user:2", &Value::String("bob".to_string()), None)
            .unwrap();
        kv.set("session:abc", &Value::String("token".to_string()), None)
            .unwrap();

        // List with prefix
        let users = kv.list(Some("user:")).unwrap();
        assert_eq!(users.len(), 2);
        assert!(users.contains(&"user:1".to_string()));
        assert!(users.contains(&"user:2".to_string()));

        // List all
        let all = kv.list(None).unwrap();
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn test_sqlite_kv_flush() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        kv.set("key1", &Value::String("value1".to_string()), None)
            .unwrap();
        kv.set("key2", &Value::String("value2".to_string()), None)
            .unwrap();

        kv.flush().unwrap();

        assert!(!kv.has("key1").unwrap());
        assert!(!kv.has("key2").unwrap());
        assert_eq!(kv.list(None).unwrap().len(), 0);
    }

    #[test]
    fn test_kv_get_int_float_json_str_helpers() {
        let module = create_kv_module();
        let open = get_fn(&module, "open");
        let set = get_fn(&module, "set");
        let get_int = get_fn(&module, "get_int");
        let get_float = get_fn(&module, "get_float");
        let get_json = get_fn(&module, "get_json");
        let get_str = get_fn(&module, "get_str");

        let kv = unwrap_ok(open(&[Value::String(":memory:".to_string())]).unwrap());

        // Seed values
        set(&[
            kv.clone(),
            Value::String("int_key".to_string()),
            Value::Int(42),
        ])
        .unwrap();
        set(&[
            kv.clone(),
            Value::String("float_key".to_string()),
            Value::String("12.34".to_string()),
        ])
        .unwrap();
        set(&[
            kv.clone(),
            Value::String("json_key".to_string()),
            Value::String(r#"{"a": 1}"#.to_string()),
        ])
        .unwrap();
        set(&[
            kv.clone(),
            Value::String("str_key".to_string()),
            Value::String("hello".to_string()),
        ])
        .unwrap();
        set(&[
            kv.clone(),
            Value::String("bad_int".to_string()),
            Value::String("nope".to_string()),
        ])
        .unwrap();
        set(&[
            kv.clone(),
            Value::String("empty_str".to_string()),
            Value::String("".to_string()),
        ])
        .unwrap();
        set(&[
            kv.clone(),
            Value::String("none_str".to_string()),
            Value::String("none".to_string()),
        ])
        .unwrap();

        let result = get_int(&[kv.clone(), Value::String("int_key".to_string())]).unwrap();
        assert!(matches!(result, Value::Int(42)));

        let result = get_int(&[
            kv.clone(),
            Value::String("bad_int".to_string()),
            Value::Int(7),
        ])
        .unwrap();
        assert!(matches!(result, Value::Int(7)));

        let result = get_int(&[kv.clone(), Value::String("missing".to_string())]).unwrap();
        assert!(matches!(result, Value::Int(0)));

        let result = get_float(&[kv.clone(), Value::String("float_key".to_string())]).unwrap();
        assert!(matches!(result, Value::Float(f) if (f - 12.34).abs() < 0.0001));

        let result = get_float(&[
            kv.clone(),
            Value::String("missing_float".to_string()),
            Value::Float(1.5),
        ])
        .unwrap();
        assert!(matches!(result, Value::Float(f) if (f - 1.5).abs() < 0.0001));

        let result = get_json(&[kv.clone(), Value::String("json_key".to_string())]).unwrap();
        match result {
            Value::Map(m) => match m.get("a") {
                Some(Value::Int(1)) => {}
                other => panic!("Expected a=1, got {:?}", other),
            },
            other => panic!("Expected Map, got {:?}", other),
        }

        let result = get_json(&[kv.clone(), Value::String("missing_json".to_string())]).unwrap();
        assert!(matches!(result, Value::EnumValue { variant, .. } if variant == "None"));

        let result = get_str(&[kv.clone(), Value::String("str_key".to_string())]).unwrap();
        assert!(matches!(result, Value::String(s) if s == "hello"));

        let result = get_str(&[
            kv.clone(),
            Value::String("empty_str".to_string()),
            Value::String("fallback".to_string()),
        ])
        .unwrap();
        assert!(matches!(result, Value::String(s) if s == "fallback"));

        let result = get_str(&[
            kv.clone(),
            Value::String("none_str".to_string()),
            Value::String("fallback".to_string()),
        ])
        .unwrap();
        assert!(matches!(result, Value::String(s) if s == "fallback"));
    }

    // Note: Redis tests require a running Redis server
    // They can be run manually with: cargo test --features redis-tests
    #[cfg(feature = "redis-tests")]
    mod redis_tests {
        use super::*;

        #[test]
        fn test_redis_kv_basic_operations() {
            let mut kv = RedisKV::new("redis://localhost:6379").unwrap();
            kv.flush().unwrap(); // Start clean

            // Test set and get
            kv.set("test:key1", &Value::String("value1".to_string()), None)
                .unwrap();
            let result = kv.get("test:key1").unwrap();
            assert!(matches!(result, Some(Value::String(s)) if s == "value1"));

            // Test missing key
            let result = kv.get("test:nonexistent").unwrap();
            assert!(result.is_none());

            // Cleanup
            kv.del("test:key1").unwrap();
        }
    }

    #[test]
    fn test_sqlite_claim_no_ceiling() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Seed 3 keys with lexicographic ordering
        kv.set("prefix:aaa", &Value::String("first".to_string()), None)
            .unwrap();
        kv.set("prefix:bbb", &Value::String("second".to_string()), None)
            .unwrap();
        kv.set("prefix:ccc", &Value::String("third".to_string()), None)
            .unwrap();

        // Claim without ceiling — should get lexicographically first
        let result = kv.claim("prefix:", None, None).unwrap();
        assert!(result.is_some());
        let (key, val) = result.unwrap();
        assert_eq!(key, "prefix:aaa");
        assert!(matches!(val, Value::String(s) if s == "first"));

        // Key should be deleted — second claim gets next key
        let result = kv.claim("prefix:", None, None).unwrap();
        assert!(result.is_some());
        let (key, _) = result.unwrap();
        assert_eq!(key, "prefix:bbb");

        // Third claim
        let result = kv.claim("prefix:", None, None).unwrap();
        assert!(result.is_some());
        let (key, _) = result.unwrap();
        assert_eq!(key, "prefix:ccc");

        // Empty — nothing left
        let result = kv.claim("prefix:", None, None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_sqlite_claim_with_ceiling() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Simulate job pending keys with timestamps:
        // "now" jobs and "future" jobs
        kv.set(
            "jobs:pending:00000000000000001000:id-1",
            &Value::String("id-1".to_string()),
            None,
        )
        .unwrap();
        kv.set(
            "jobs:pending:00000000000000002000:id-2",
            &Value::String("id-2".to_string()),
            None,
        )
        .unwrap();
        kv.set(
            "jobs:pending:00000000000000009000:id-future",
            &Value::String("id-future".to_string()),
            None,
        )
        .unwrap();

        // Ceiling at timestamp 3000 — should only claim jobs at or before 3000
        let ceiling = "jobs:pending:00000000000000003000:~";
        let result = kv.claim("jobs:pending:", None, Some(ceiling)).unwrap();
        assert!(result.is_some());
        let (key, _) = result.unwrap();
        assert!(key.contains("id-1"));

        // Second claim — id-2 is still before ceiling
        let result = kv.claim("jobs:pending:", None, Some(ceiling)).unwrap();
        assert!(result.is_some());
        let (key, _) = result.unwrap();
        assert!(key.contains("id-2"));

        // Third claim — id-future is AFTER ceiling, should not be claimed
        let result = kv.claim("jobs:pending:", None, Some(ceiling)).unwrap();
        assert!(result.is_none());

        // Verify future job is still in the store
        let keys = kv.list(Some("jobs:pending:")).unwrap();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].contains("id-future"));
    }

    #[test]
    fn test_sqlite_claim_ceiling_empty_store() {
        let kv = SQLiteKV::new(":memory:").unwrap();
        let result = kv
            .claim("jobs:pending:", None, Some("jobs:pending:99999:~"))
            .unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_sqlite_kv_incr_basic() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Increment non-existent key (starts from 0)
        let result = kv.incr("counter", 1).unwrap();
        assert_eq!(result, 1);

        // Increment existing key
        let result = kv.incr("counter", 1).unwrap();
        assert_eq!(result, 2);

        // Increment by larger amount
        let result = kv.incr("counter", 10).unwrap();
        assert_eq!(result, 12);

        // Negative amount (decrement)
        let result = kv.incr("counter", -5).unwrap();
        assert_eq!(result, 7);
    }

    #[test]
    fn test_sqlite_kv_incr_from_set() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Int stored via set() should be incrementable
        kv.set("int_key", &Value::Int(10), None).unwrap();
        let result = kv.incr("int_key", 5).unwrap();
        assert_eq!(result, 15);
    }

    #[test]
    fn test_sqlite_kv_incr_non_integer_error() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Non-integer value must return Err
        kv.set("string_key", &Value::String("hello".to_string()), None)
            .unwrap();
        let result = kv.incr("string_key", 1);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("integer"));
    }

    #[test]
    fn test_sqlite_kv_incr_preserves_ttl() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Store an int with TTL
        kv.set("ttl_counter", &Value::Int(0), Some(3600)).unwrap();
        let before_ttl = kv.ttl("ttl_counter").unwrap();
        assert!(matches!(before_ttl, Some(t) if t > 3500 && t <= 3600));

        // Increment — TTL should be preserved
        kv.incr("ttl_counter", 1).unwrap();
        let after_ttl = kv.ttl("ttl_counter").unwrap();
        assert!(matches!(after_ttl, Some(t) if t > 3500 && t <= 3600));
    }

    #[test]
    fn test_sqlite_kv_incr_non_existent_no_ttl() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Increment from scratch — no TTL set
        kv.incr("fresh", 5).unwrap();
        let ttl = kv.ttl("fresh").unwrap();
        assert!(ttl.is_none(), "newly created key should have no TTL");
    }

    #[test]
    fn test_sqlite_kv_incr_expired_key() {
        let kv = SQLiteKV::new(":memory:").unwrap();

        // Set a key with a very short TTL, then manually expire it
        kv.set("expiring", &Value::Int(100), Some(1)).unwrap();

        // Manually set expires_at to the past to simulate expiry
        kv.conn
            .execute("UPDATE _kv SET expires_at = 1 WHERE key = 'expiring'", [])
            .unwrap();

        // incr should treat the expired key as non-existent and start from amount
        let result = kv.incr("expiring", 5).unwrap();
        assert_eq!(result, 5, "expired key should be treated as missing");

        // Subsequent incr should work normally
        let result2 = kv.incr("expiring", 3).unwrap();
        assert_eq!(result2, 8);
    }

    #[test]
    fn test_kv_module_counter_helpers() {
        let module = create_kv_module();
        let open = get_fn(&module, "open");
        let incr = get_fn(&module, "incr");
        let decr = get_fn(&module, "decr");
        let incr_by = get_fn(&module, "incr_by");
        let decr_by = get_fn(&module, "decr_by");
        let expire = get_fn(&module, "expire");

        let kv = unwrap_ok(open(&[Value::String(":memory:".to_string())]).unwrap());

        // incr/decr default to +/-1
        let r = incr(&[kv.clone(), Value::String("c".to_string())]).unwrap();
        assert!(matches!(unwrap_ok(r), Value::Int(1)));

        let r = incr(&[kv.clone(), Value::String("c".to_string())]).unwrap();
        assert!(matches!(unwrap_ok(r), Value::Int(2)));

        let r = decr(&[kv.clone(), Value::String("c".to_string())]).unwrap();
        assert!(matches!(unwrap_ok(r), Value::Int(1)));

        // Explicit by helpers handle larger deltas.
        let r = incr_by(&[kv.clone(), Value::String("c".to_string()), Value::Int(10)]).unwrap();
        assert!(matches!(unwrap_ok(r), Value::Int(11)));

        let r = decr_by(&[kv.clone(), Value::String("c".to_string()), Value::Int(4)]).unwrap();
        assert!(matches!(unwrap_ok(r), Value::Int(7)));

        // expire on the key, then incr again should preserve TTL
        expire(&[kv.clone(), Value::String("c".to_string()), Value::Int(3600)]).unwrap();
        incr(&[kv.clone(), Value::String("c".to_string())]).unwrap();
        // TTL is still set (not None)
        let ttl_fn = get_fn(&module, "ttl");
        let ttl_result = ttl_fn(&[kv.clone(), Value::String("c".to_string())]).unwrap();
        let ttl_inner = unwrap_ok(ttl_result);
        // Should be Some(t) — not None
        assert!(
            matches!(&ttl_inner, Value::EnumValue { variant, .. } if variant == "Some"),
            "TTL should be preserved after incr: {:?}",
            ttl_inner
        );
    }

    #[test]
    fn test_kv_module_counter_helpers_recoverable_domain_errors() {
        let module = create_kv_module();
        let open = get_fn(&module, "open");
        let set = get_fn(&module, "set");
        let incr = get_fn(&module, "incr");
        let decr_by = get_fn(&module, "decr_by");

        let kv = unwrap_ok(open(&[Value::String(":memory:".to_string())]).unwrap());

        set(&[
            kv.clone(),
            Value::String("not_counter".to_string()),
            Value::String("hello".to_string()),
        ])
        .unwrap();

        let r = incr(&[kv.clone(), Value::String("not_counter".to_string())]).unwrap();
        assert!(
            matches!(unwrap_err(r), Value::String(message) if message.contains("integer")),
            "non-integer counter values should be recoverable Err(String)"
        );

        let r = decr_by(&[
            kv.clone(),
            Value::String("counter".to_string()),
            Value::Int(i64::MIN),
        ])
        .unwrap();
        assert!(
            matches!(unwrap_err(r), Value::String(message) if message.contains("out of range")),
            "i64::MIN decr_by should not panic or wrap"
        );
    }

    fn nested_lists(depth: usize) -> Value {
        (0..depth).fold(Value::Int(7), |value, _| Value::array(vec![value]))
    }

    #[test]
    fn sqlite_rejects_unreadable_writes_without_changing_the_key() {
        let mut store = SQLiteKV::new(":memory:").unwrap();
        store.clock.fixed = Some(100);
        let limit = nested_lists(127);
        store
            .set("saved", &Value::some(limit.clone()), Some(60))
            .unwrap();
        let too_deep = Value::Map(HashMap::from([("more".into(), limit)]));
        let replace = store.set("saved", &too_deep, None);
        let insert = store.set_nx("new", &too_deep, None);
        let saved = store.get("saved").unwrap().unwrap();
        assert_eq!(value_to_json(&saved), value_to_json(&nested_lists(127)));
        assert_eq!(store.ttl("saved").unwrap(), Some(60));
        assert!(store.get("new").unwrap().is_none());

        // A rejected set_nx must not even run the expired-row cleanup.
        store.set("expired", &Value::Int(42), Some(-1)).unwrap();
        let expired_row = || -> (String, String, i64) {
            store
                .conn
                .query_row(
                    "SELECT value, type, expires_at FROM _kv WHERE key = 'expired'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };
        let before = expired_row();
        let expired = store.set_nx("expired", &too_deep, None);
        assert_eq!(expired_row(), before);
        for error in [
            replace.unwrap_err(),
            insert.unwrap_err(),
            expired.unwrap_err(),
        ] {
            assert!(error.to_string().contains("nesting"), "{error}");
        }
    }

    #[test]
    fn redis_rejects_unreadable_writes_before_sending_a_command() {
        use crate::stdlib::redis_test_server::{self, Event, Plan};
        let server = redis_test_server::start(vec![Plan::Serve], None);
        let mut store = RedisKV::with_timeouts(
            &format!("redis://127.0.0.1:{}/0", server.port),
            KvTimeouts {
                operation: Some(redis_test_server::HANG_GUARD),
                ..Default::default()
            },
        )
        .unwrap();
        // Redis wraps the value in one more JSON object than SQLite.
        let limit = Value::ok(nested_lists(126));
        let raw = serialize_value_envelope("KV", &limit).unwrap();
        assert_eq!(
            value_to_json(&decode_envelope(&raw).unwrap()),
            value_to_json(&nested_lists(126))
        );
        assert!(store.set_nx("fits", &limit, None).unwrap());
        let too_deep = Value::array(vec![limit]);
        let replace = store.set("saved", &too_deep, None);
        let insert = store.set_nx("new", &too_deep, None);
        drop(store);
        let Event::Served { commands, .. } = server.next() else {
            panic!("expected the Redis connection to close")
        };
        assert_eq!(
            commands
                .iter()
                .filter(|cmd| matches!(cmd.as_str(), "SET" | "DEL"))
                .collect::<Vec<_>>(),
            ["SET"],
            "{commands:?}"
        );
        for error in [replace.unwrap_err(), insert.unwrap_err()] {
            assert!(error.to_string().contains("nesting"), "{error}");
        }
    }

    #[test]
    fn redis_rejects_a_none_with_payload_before_sending_a_write() {
        use crate::stdlib::redis_test_server::{self, Event, Plan};
        let server = redis_test_server::start(vec![Plan::Serve], None);
        let mut store = RedisKV::new(&format!("redis://127.0.0.1:{}/0", server.port)).unwrap();
        let other_none = Value::EnumValue {
            enum_name: "Option".into(),
            variant: "None".into(),
            values: vec![Value::Int(4)],
        };
        let result = store.set("k", &other_none, None);
        drop(store);
        let Event::Served { commands, .. } = server.next() else {
            panic!("expected the Redis connection to close")
        };
        assert!(
            !commands.iter().any(|c| matches!(c.as_str(), "DEL" | "SET")),
            "{commands:?}"
        );
        assert!(result.is_err());
    }

    #[test]
    fn both_stores_write_what_some_and_ok_hold() {
        let map = Value::Map(HashMap::from([("n".to_string(), Value::ok(Value::Int(1)))]));
        for (value, sqlite, redis) in [
            (
                Value::some(Value::Int(5)),
                ("5", "int"),
                r#"{"__ntnt_t":"int","v":5}"#,
            ),
            (Value::ok(Value::String("x".into())), ("x", "string"), "x"),
            (
                map,
                (r#"{"n":1}"#, "map"),
                r#"{"__ntnt_t":"map","v":{"n":1}}"#,
            ),
        ] {
            let (raw, kind) = serialize_value("KV", &value).unwrap();
            assert_eq!((raw.as_str(), kind.as_str()), sqlite);
            assert_eq!(serialize_value_envelope("KV", &value).unwrap(), redis);
        }
        for value in [Value::err(Value::Int(1)), Value::none(), Value::Unit] {
            assert!(serialize_value("KV", &value).is_err());
            assert!(serialize_value_envelope("KV", &value).is_err());
        }
    }

    #[test]
    fn secret_values_cannot_be_serialized_for_kv_storage() {
        let secret = Value::Secret(
            crate::interpreter::SecretValue::new("KV_SECRET", "kv-secret-canary")
                .expect("valid secret"),
        );
        let nested = Value::Map(HashMap::from([("secret".to_string(), secret)]));

        let direct_error =
            serialize_value("KV", &nested).expect_err("KV must reject nested secrets");
        assert!(!direct_error.to_string().contains("kv-secret-canary"));
        let envelope_error = serialize_value_envelope("KV", &nested)
            .expect_err("Redis envelope must reject secrets");
        assert!(!envelope_error.to_string().contains("kv-secret-canary"));

        let defensive_json = value_to_json_public(&nested).to_string();
        assert!(defensive_json.contains(crate::secret::REDACTED_SECRET));
        assert!(!defensive_json.contains("kv-secret-canary"));
    }
}
