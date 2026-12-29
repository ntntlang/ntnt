//! std/db/postgres module - PostgreSQL database driver
//!
//! Provides connection pooling, queries, and transactions for PostgreSQL.
//! Uses deadpool-postgres for async connection pooling with a dedicated Tokio runtime.
//!
//! ```intent
//! import { connect, query, execute, transaction } from "std/db/postgres"
//!
//! let db = connect("postgres://user:pass@localhost/mydb")
//! let users = query(db, "SELECT * FROM users WHERE active = $1", [true])
//! ```

use crate::error::IntentError;
use crate::interpreter::Value;
use crate::stdlib::plain_data::{held, is_nothing, query_params};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use deadpool_postgres::{ClientWrapper, Runtime};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;

pub(crate) mod blocking;
mod connect;
mod params;
mod pool_registry;
use connect::{Client, Pool};
use params::CannotSend;
pub(crate) mod runtime_tls;
use pool_registry::{PoolRegistry, SharedPool};

type Result<T> = std::result::Result<T, IntentError>;

/// Dedicated Tokio runtime for all database operations.
/// The interpreter thread is not inside a Tokio runtime, so we need our own.
static DB_RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> = std::sync::LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("Failed to create DB runtime")
});

/// Run a database call to its end. The worker is only waiting meanwhile.
fn wait_for_db<F: std::future::Future>(call: F) -> F::Output {
    let _waiting = crate::stdlib::worker_pool::Waiting::start();
    DB_RUNTIME.block_on(call)
}

/// Shared pool registry — maps hashed connection strings to deadpool-postgres pools.
///
/// `connect(url)` is intentionally the fast path: repeated calls with the same
/// URL reuse the same verified pool instead of creating a fresh pool per call.
/// The raw URL may contain credentials, so it is used only to configure the pool
/// and is never copied into the public handle or kept as the registry key.
// Read once on the first connect, including an invalid setting: no environment
// mutation can silently change admission policy after the registry is in use.
static SHARED_POOL_REGISTRY: std::sync::LazyLock<std::result::Result<PoolRegistry, &'static str>> =
    std::sync::LazyLock::new(|| {
        pool_registry::configured_capacity(std::env::var("NTNT_POSTGRES_MAX_SHARED_POOLS"))
            .map(PoolRegistry::new)
    });

/// Transaction registry — maps connection handle IDs to dedicated client objects.
/// Transactions must pin to a single connection, so we check out a client
/// at BEGIN and hold it until COMMIT/ROLLBACK.
static TXN_REGISTRY: std::sync::LazyLock<Mutex<HashMap<u64, Arc<TransactionEntry>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

struct TransactionEntry {
    // Drop the checked-out client before releasing the registry-level lease.
    client: tokio::sync::Mutex<TransactionClient>,
    _pool: Arc<SharedPool>,
}

impl TransactionEntry {
    /// `client` must have run BEGIN.
    fn new(client: Client, pool: Arc<SharedPool>) -> Self {
        Self {
            client: tokio::sync::Mutex::new(TransactionClient {
                client: Some(client),
                ended: false,
            }),
            _pool: pool,
        }
    }

    /// The connection, for work inside the transaction. It may have ended while
    /// this waited, and SQL sent now would commit by itself.
    async fn lock_open(&self) -> Result<tokio::sync::MutexGuard<'_, TransactionClient>> {
        let client = self.client.lock().await;
        if client.ended {
            return Err(IntentError::runtime_error(
                "The transaction has already ended".to_string(),
            ));
        }
        Ok(client)
    }

    /// Take the transaction off its handle. False if the handle no longer has
    /// it: by now it may have a newer one.
    fn detach(self: &Arc<Self>, conn_id: u64) -> bool {
        let Ok(mut registry) = TXN_REGISTRY.lock() else {
            return false;
        };
        let current = registry
            .get(&conn_id)
            .is_some_and(|entry| Arc::ptr_eq(entry, self));
        if current {
            registry.remove(&conn_id);
        }
        current
    }

    /// Roll back a transaction already taken off its handle.
    fn roll_back(&self) {
        // If a task on another thread is mid-query, don't wait for it: whoever
        // drops the entry last closes the connection, which rolls back too.
        let Ok(mut client) = self.client.try_lock() else {
            return;
        };
        if !client.ended {
            let _ = wait_for_db(async {
                tokio::time::timeout(ROLLBACK_LIMIT, client.end("ROLLBACK")).await
            });
        }
    }
}

impl std::ops::Deref for TransactionEntry {
    type Target = tokio::sync::Mutex<TransactionClient>;
    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

/// How long cleanup waits for a ROLLBACK before it closes the connection instead.
const ROLLBACK_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The connection a transaction runs on. It goes back to the shared pool only
/// after the transaction has ended: the pool resets nothing, so its next user
/// would otherwise continue inside this transaction.
struct TransactionClient {
    /// Always present until drop.
    client: Option<Client>,
    ended: bool,
}

impl TransactionClient {
    /// Run COMMIT or ROLLBACK.
    async fn end(&mut self, sql: &str) -> std::result::Result<(), tokio_postgres::Error> {
        let result = self.execute(sql, &[]).await.map(|_| ());
        self.ended = match &result {
            Ok(()) => true,
            // The server refused the commit, for example over a deferred
            // constraint, and rolled back. Any other error proves nothing.
            Err(error) => sql == "COMMIT" && error.as_db_error().is_some(),
        };
        result
    }
}

impl std::ops::Deref for TransactionClient {
    type Target = Client;
    fn deref(&self) -> &Client {
        self.client.as_ref().expect("transaction client")
    }
}

impl Drop for TransactionClient {
    fn drop(&mut self) {
        if let Some(client) = self.client.take().filter(|_| !self.ended) {
            // Detached from the pool, the connection closes and the server
            // rolls back.
            drop(Client::take(client));
        }
    }
}

/// A transaction as the request, task or job that opened it sees it.
struct OpenedTransaction {
    conn_id: u64,
    entry: std::sync::Weak<TransactionEntry>,
}

impl crate::stdlib::unit_of_work::OpenTransaction for OpenedTransaction {
    fn is_open(&self) -> bool {
        self.entry.strong_count() > 0
    }

    fn roll_back(&self) -> bool {
        let Some(entry) = self.entry.upgrade() else {
            return false;
        };
        let open = entry.detach(self.conn_id);
        if open {
            entry.roll_back();
        }
        open
    }
}

static CONNECTION_ID_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone)]
struct HandleEntry {
    pool: Arc<SharedPool>,
    token: String,
}

/// Active logical PostgreSQL handles keyed by opaque connection ID. close(handle)
/// removes the handle entry, so request-path connect/query/close does not leave
/// behind a permanent closed-id tombstone.
static HANDLE_REGISTRY: std::sync::LazyLock<Mutex<HashMap<u64, HandleEntry>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Enum to hold different SQL parameter types
/// This allows us to properly serialize each type to PostgreSQL
#[derive(Debug)]
enum SqlParam {
    Int(i64),
    Float(f64),
    String(String),
    Bool(bool),
    Null,
    List(Vec<SqlParam>),
}

/// Only this safe, input-free diagnostic is exposed through driver error chains.
#[derive(Debug)]
struct TemporalCoercionError(&'static str);

impl std::fmt::Display for TemporalCoercionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cannot coerce string to {}", self.0)
    }
}

impl std::error::Error for TemporalCoercionError {}

/// PostgreSQL cannot represent leap seconds. Drop sub-microsecond digits before
/// the driver computes the signed duration from 2000-01-01, so pre-epoch values
/// truncate their fraction consistently instead of rounding toward the epoch.
fn temporal_microseconds<T: chrono::Timelike>(value: T) -> Option<T> {
    let nanos = value.nanosecond();
    if nanos >= 1_000_000_000 {
        return None;
    }
    value.with_nanosecond(nanos / 1_000 * 1_000)
}

impl ToSql for SqlParam {
    fn to_sql(
        &self,
        ty: &tokio_postgres::types::Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> std::result::Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        use tokio_postgres::types::{Kind, Type};
        if let Kind::Domain(base) = ty.kind() {
            return self.to_sql(base, out);
        }
        match self {
            SqlParam::Int(v) => params::send_int(*v, ty, out),
            SqlParam::Float(v) => params::send_float(*v, ty, out),
            // Auto-coerce strings to target column type (#32)
            SqlParam::String(v) => match *ty {
                Type::INT2 => {
                    let parsed: i16 = v
                        .parse()
                        .map_err(|_| format!("Cannot coerce string \"{}\" to SMALLINT", v))?;
                    parsed.to_sql(ty, out)
                }
                Type::INT4 => {
                    let parsed: i32 = v
                        .parse()
                        .map_err(|_| format!("Cannot coerce string \"{}\" to INTEGER", v))?;
                    parsed.to_sql(ty, out)
                }
                Type::INT8 => {
                    let parsed: i64 = v
                        .parse()
                        .map_err(|_| format!("Cannot coerce string \"{}\" to BIGINT", v))?;
                    parsed.to_sql(ty, out)
                }
                Type::FLOAT4 | Type::FLOAT8 => params::send_float_text(v, ty, out),
                Type::NUMERIC => params::send_numeric_text(v, ty, out),
                Type::BOOL => {
                    let parsed = match v.to_lowercase().as_str() {
                        "true" | "t" | "1" | "yes" => true,
                        "false" | "f" | "0" | "no" => false,
                        _ => {
                            return Err(format!("Cannot coerce string \"{}\" to BOOLEAN", v).into())
                        }
                    };
                    parsed.to_sql(ty, out)
                }
                Type::JSONB | Type::JSON => {
                    let type_name = if *ty == Type::JSONB { "JSONB" } else { "JSON" };
                    let json_val: serde_json::Value = serde_json::from_str(v)
                        .map_err(|e| format!("Cannot coerce string to {}: {}", type_name, e))?;
                    json_val.to_sql(ty, out)
                }
                Type::UUID => {
                    let uuid_val: uuid::Uuid = v
                        .parse()
                        .map_err(|e| format!("Cannot coerce string \"{}\" to UUID: {}", v, e))?;
                    uuid_val.to_sql(ty, out)
                }
                Type::DATE => {
                    let parsed = NaiveDate::parse_from_str(v, "%Y-%m-%d")
                        .map_err(|_| TemporalCoercionError("DATE; expected YYYY-MM-DD"))?;
                    parsed.to_sql(ty, out)
                }
                Type::TIME => {
                    let parsed = NaiveTime::parse_from_str(v, "%H:%M:%S%.f")
                        .ok()
                        .and_then(temporal_microseconds)
                        .ok_or(TemporalCoercionError(
                            "TIME; expected HH:MM:SS[.fraction] without a timezone or leap second",
                        ))?;
                    parsed.to_sql(ty, out)
                }
                Type::TIMESTAMP => {
                    let parsed = NaiveDateTime::parse_from_str(v, "%Y-%m-%dT%H:%M:%S%.f")
                        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S%.f"))
                        .ok()
                        .and_then(temporal_microseconds)
                        .ok_or(TemporalCoercionError("TIMESTAMP; expected YYYY-MM-DD[T or space]HH:MM:SS[.fraction] without a timezone or leap second"))?;
                    parsed.to_sql(ty, out)
                }
                Type::TIMESTAMPTZ => {
                    let parsed = DateTime::parse_from_rfc3339(v)
                        .ok()
                        .and_then(temporal_microseconds)
                        .ok_or(TemporalCoercionError("TIMESTAMPTZ; expected RFC 3339 with Z or a numeric offset, without a leap second"))?;
                    parsed.to_sql(ty, out)
                }
                _ => v.to_sql(ty, out),
            },
            SqlParam::Bool(v) => params::send_bool(*v, ty, out),
            SqlParam::Null => Ok(tokio_postgres::types::IsNull::Yes),
            SqlParam::List(items) => match ty.kind() {
                Kind::Array(_) => items.to_sql(ty, out),
                _ => Err(params::cannot_send("a list", ty)),
            },
        }
    }

    fn accepts(_ty: &tokio_postgres::types::Type) -> bool {
        // Accept all types — we handle coercion in to_sql
        true
    }

    tokio_postgres::types::to_sql_checked!();
}

/// Convert an Intent Value to a SQL parameter
fn value_to_sql_param(value: &Value) -> Result<SqlParam> {
    if value.contains_secret() {
        return Err(IntentError::type_error(
            "PostgreSQL parameters cannot contain Secret values".to_string(),
        ));
    }

    let value = held(value)
        .map_err(|_| IntentError::type_error("A PostgreSQL parameter can't be an Err"))?;
    Ok(match value {
        Value::Int(i) => SqlParam::Int(*i),
        Value::Float(f) => SqlParam::Float(*f),
        Value::String(s) => SqlParam::String(s.clone()),
        Value::Bool(b) => SqlParam::Bool(*b),
        nothing if is_nothing(nothing) => SqlParam::Null,
        Value::Array(items) => SqlParam::List(
            items
                .iter()
                .map(value_to_sql_param)
                .collect::<Result<_>>()?,
        ),
        _ => SqlParam::String(format!("{}", value)), // Fallback to string representation
    })
}

/// Convert a tokio-postgres row to an Intent Map
fn row_to_value(row: &tokio_postgres::Row) -> Value {
    let mut map = HashMap::new();

    for (idx, column) in row.columns().iter().enumerate() {
        let name = column.name().to_string();
        let value = postgres_value_to_intent(row, idx, column.type_());
        map.insert(name, value);
    }

    Value::Map(map)
}

/// Construct an Option::None value (represents SQL NULL)
fn sql_none() -> Value {
    Value::none()
}

/// Convert a PostgreSQL value to an Intent Value based on type
fn postgres_value_to_intent(
    row: &tokio_postgres::Row,
    idx: usize,
    pg_type: &tokio_postgres::types::Type,
) -> Value {
    use tokio_postgres::types::Type;

    match *pg_type {
        // Boolean
        Type::BOOL => match row.try_get::<_, Option<bool>>(idx) {
            Ok(Some(v)) => Value::Bool(v),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Integers
        Type::INT2 => match row.try_get::<_, Option<i16>>(idx) {
            Ok(Some(v)) => Value::Int(v as i64),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },
        Type::INT4 => match row.try_get::<_, Option<i32>>(idx) {
            Ok(Some(v)) => Value::Int(v as i64),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },
        Type::INT8 => match row.try_get::<_, Option<i64>>(idx) {
            Ok(Some(v)) => Value::Int(v),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Floats
        Type::FLOAT4 => match row.try_get::<_, Option<f32>>(idx) {
            Ok(Some(v)) => Value::Float(v as f64),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },
        Type::FLOAT8 => match row.try_get::<_, Option<f64>>(idx) {
            Ok(Some(v)) => Value::Float(v),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        Type::NUMERIC => match row.try_get::<_, Option<params::Numeric>>(idx) {
            Ok(Some(v)) => v.into_value(),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Strings
        Type::VARCHAR | Type::TEXT | Type::BPCHAR | Type::NAME => {
            match row.try_get::<_, Option<String>>(idx) {
                Ok(Some(v)) => Value::String(v),
                Ok(None) => sql_none(),
                Err(_) => Value::Unit,
            }
        }

        // JSON/JSONB
        Type::JSON | Type::JSONB => match row.try_get::<_, Option<serde_json::Value>>(idx) {
            Ok(Some(v)) => json_to_intent_value(&v),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Date
        Type::DATE => match row.try_get::<_, Option<NaiveDate>>(idx) {
            Ok(Some(v)) => Value::String(v.format("%Y-%m-%d").to_string()),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Time
        Type::TIME => match row.try_get::<_, Option<NaiveTime>>(idx) {
            Ok(Some(v)) => Value::String(v.format("%H:%M:%S").to_string()),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Timestamp without timezone
        Type::TIMESTAMP => match row.try_get::<_, Option<NaiveDateTime>>(idx) {
            Ok(Some(v)) => Value::String(v.format("%Y-%m-%dT%H:%M:%S").to_string()),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Timestamp with timezone
        Type::TIMESTAMPTZ => match row.try_get::<_, Option<DateTime<Utc>>>(idx) {
            Ok(Some(v)) => Value::String(v.to_rfc3339()),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // UUID
        Type::UUID => match row.try_get::<_, Option<uuid::Uuid>>(idx) {
            Ok(Some(v)) => Value::String(v.to_string()),
            Ok(None) => sql_none(),
            Err(_) => Value::Unit,
        },

        // Lists. An item can be NULL without losing the others.
        Type::INT2_ARRAY => list(row, idx, |n: i16| Value::Int(n.into())),
        Type::INT4_ARRAY => list(row, idx, |n: i32| Value::Int(n.into())),
        Type::INT8_ARRAY => list(row, idx, Value::Int),
        Type::TEXT_ARRAY | Type::VARCHAR_ARRAY => list(row, idx, Value::String),
        Type::FLOAT4_ARRAY => list(row, idx, |n: f32| Value::Float(n.into())),
        Type::FLOAT8_ARRAY => list(row, idx, Value::Float),
        Type::NUMERIC_ARRAY => list(row, idx, params::Numeric::into_value),
        Type::UUID_ARRAY => list(row, idx, |id: uuid::Uuid| Value::String(id.to_string())),
        Type::BOOL_ARRAY => list(row, idx, Value::Bool),

        // Fallback for unknown types
        _ => {
            // Try common types in order of likelihood
            if let Ok(Some(v)) = row.try_get::<_, Option<String>>(idx) {
                return Value::String(v);
            }
            if let Ok(Some(v)) = row.try_get::<_, Option<i64>>(idx) {
                return Value::Int(v);
            }
            if let Ok(Some(v)) = row.try_get::<_, Option<f64>>(idx) {
                return Value::Float(v);
            }
            if let Ok(Some(v)) = row.try_get::<_, Option<bool>>(idx) {
                return Value::Bool(v);
            }
            Value::Unit
        }
    }
}

fn list<'a, T: tokio_postgres::types::FromSql<'a>>(
    row: &'a tokio_postgres::Row,
    idx: usize,
    item: impl Fn(T) -> Value,
) -> Value {
    match row.try_get::<_, Option<Vec<Option<T>>>>(idx) {
        Ok(Some(items)) => Value::array(
            items
                .into_iter()
                .map(|n| n.map_or_else(sql_none, &item))
                .collect(),
        ),
        Ok(None) => sql_none(),
        Err(_) => Value::Unit,
    }
}

/// Convert serde_json::Value to Intent Value (for JSONB support)
fn json_to_intent_value(json: &serde_json::Value) -> Value {
    crate::stdlib::json::json_to_intent_value(json)
}

fn hash_pool_key(pool_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(pool_key.as_bytes());
    hex::encode(hasher.finalize())
}

fn password_hash(password: Option<&[u8]>) -> Option<String> {
    password.map(|password| {
        let mut hasher = Sha256::new();
        hasher.update(password);
        hex::encode(hasher.finalize())
    })
}

fn normalized_connection_key(connection_string: &str) -> String {
    let Ok(cfg) = connection_string.parse::<tokio_postgres::Config>() else {
        return connection_string.to_string();
    };

    let hosts: Vec<String> = if cfg.get_hosts().is_empty() {
        vec!["<default>".to_string()]
    } else {
        cfg.get_hosts()
            .iter()
            .map(|host| format!("{:?}", host))
            .collect()
    };

    let mut ports = cfg.get_ports().to_vec();
    if ports.is_empty() {
        ports.push(5432);
    }
    if ports.len() == 1 && hosts.len() > 1 {
        ports = vec![ports[0]; hosts.len()];
    }

    format!(
        "v1|hosts={hosts:?}|hostaddrs={:?}|ports={ports:?}|user={:?}|password_sha256={:?}|dbname={:?}|options={:?}|application_name={:?}|ssl_mode={:?}|ssl_negotiation={:?}|connect_timeout={:?}|tcp_user_timeout={:?}|target_session_attrs={:?}|channel_binding={:?}|load_balance_hosts={:?}",
        cfg.get_hostaddrs(),
        cfg.get_user(),
        password_hash(cfg.get_password()),
        cfg.get_dbname(),
        cfg.get_options(),
        cfg.get_application_name(),
        cfg.get_ssl_mode(),
        cfg.get_ssl_negotiation(),
        cfg.get_connect_timeout(),
        cfg.get_tcp_user_timeout(),
        cfg.get_target_session_attrs(),
        cfg.get_channel_binding(),
        cfg.get_load_balance_hosts(),
    )
}

/// Registry key: the normalized driver target plus the effective TLS policy, so
/// the same server reached with a different sslmode or trust gets its own pool.
fn pool_key(target: &runtime_tls::Target) -> String {
    hash_pool_key(&format!(
        "{}|tls={}",
        normalized_connection_key(target.rest()),
        target.policy()
    ))
}

fn sanitize_connection_error(error: &str, connection_string: &str) -> String {
    if error.contains("password") || error.contains("authentication") {
        "Connection failed: authentication error (details hidden for security)".to_string()
    } else {
        let sanitized = error.replace(connection_string, "<connection_string>");
        format!("Connection failed: {}", sanitized)
    }
}

/// A verified pool for `connection_string`, outside the shared registry.
#[cfg(test)]
fn create_verified_pool(connection_string: &str) -> std::result::Result<Pool, String> {
    let target = runtime_tls::resolve(connection_string)
        .map_err(|e| sanitize_connection_error(&e, connection_string))?;
    create_verified_pool_for(&target, connection_string)
}

fn create_verified_pool_for(
    target: &runtime_tls::Target,
    connection_string: &str,
) -> std::result::Result<Pool, String> {
    // deadpool's own defaults (user from $USER, a required dbname, local Unix
    // sockets or 127.0.0.1 without a host or address) apply to the TLS-stripped
    // string; an address-only target is named by its address; and the mode is
    // always explicit, since without the stripped sslmode tokio-postgres would
    // use `prefer`, which silently falls back to plaintext.
    let pg_config = target
        .pool_config()
        .map_err(|e| sanitize_connection_error(&e, connection_string))?;
    let tls = wait_for_db(target.connector(runtime_tls::handshake_timeout(&pg_config)))
        .map_err(|e| sanitize_connection_error(&e, connection_string))?;
    let pool =
        build_pool(pg_config, tls).map_err(|e| sanitize_connection_error(&e, connection_string))?;

    // Verify newly-created pools before caching them. Later connect(url) calls
    // reuse the verified pool directly; deadpool's recycling handles stale clients.
    wait_for_db(async {
        match pool.get().await {
            Ok(_client) => Ok(()),
            Err(deadpool::managed::PoolError::Backend(e)) => Err(e),
            Err(e) => Err(e.to_string()),
        }
    })
    .map_err(|e| sanitize_connection_error(&e, connection_string))?;

    Ok(pool)
}

fn build_pool(
    pg_config: tokio_postgres::Config,
    tls: Option<crate::migrations::postgres_tls::MakeRustls>,
) -> std::result::Result<Pool, String> {
    let manager = connect::Manager::new(pg_config, tls)?;
    // Pool size: configurable via NTNT_DB_POOL_SIZE env var, default 5.
    // All workers share one pool per connection string.
    let pool_max_size: usize = std::env::var("NTNT_DB_POOL_SIZE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    Pool::builder(manager)
        .config(deadpool_postgres::PoolConfig {
            max_size: pool_max_size,
            ..Default::default()
        })
        .runtime(Runtime::Tokio1)
        .build()
        .map_err(|e| e.to_string())
}

fn register_pool_handle(pool: Arc<SharedPool>) -> Result<Value> {
    let id = CONNECTION_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let token = uuid::Uuid::new_v4().to_string();

    let mut registry = HANDLE_REGISTRY.lock().map_err(|_| {
        IntentError::runtime_error("Failed to lock Postgres handle registry".to_string())
    })?;
    registry.insert(
        id,
        HandleEntry {
            pool,
            token: token.clone(),
        },
    );

    // Return a connection handle as a map. The handle deliberately exposes only
    // an opaque ID and nonce, not the connection string or shared-pool key.
    let mut handle = HashMap::new();
    handle.insert("_pg_connection_id".to_string(), Value::Int(id as i64));
    handle.insert("_pg_handle_token".to_string(), Value::String(token));
    handle.insert("connected".to_string(), Value::Bool(true));

    Ok(Value::ok(Value::Map(handle)))
}

/// Connect to a PostgreSQL database — returns a handle backed by a shared pool.
fn pg_connect(connection_string: &str) -> Result<Value> {
    let registry = match &*SHARED_POOL_REGISTRY {
        Ok(registry) => registry,
        Err(error) => return Ok(Value::err(Value::String((*error).into()))),
    };
    let target = match runtime_tls::resolve(connection_string) {
        Ok(target) => target,
        Err(error) => {
            return Ok(Value::err(Value::String(sanitize_connection_error(
                &error,
                connection_string,
            ))))
        }
    };
    // Another worker may be opening the same pool.
    let _waiting = crate::stdlib::worker_pool::Waiting::start();
    let pool = match registry.get_or_create(pool_key(&target), || {
        create_verified_pool_for(&target, connection_string)
    }) {
        Ok(pool) => pool,
        Err(error) => return Ok(Value::err(Value::String(error))),
    };
    register_pool_handle(pool)
}

/// Get a pool from the connection handle
fn get_pool(conn: &Value) -> Result<Arc<SharedPool>> {
    match conn {
        Value::Map(map) => {
            let conn_id = match map.get("_pg_connection_id") {
                Some(Value::Int(id)) => *id as u64,
                _ => {
                    return Err(IntentError::type_error(
                        "Expected a database connection handle".to_string(),
                    ))
                }
            };
            let token = match map.get("_pg_handle_token") {
                Some(Value::String(token)) => token,
                _ => {
                    return Err(IntentError::type_error(
                        "Expected a database connection handle".to_string(),
                    ))
                }
            };

            let registry = HANDLE_REGISTRY.lock().map_err(|_| {
                IntentError::runtime_error("Failed to lock Postgres handle registry".to_string())
            })?;
            let entry = registry.get(&conn_id).ok_or_else(|| {
                IntentError::runtime_error("Invalid or closed database connection".to_string())
            })?;
            if entry.token != *token {
                return Err(IntentError::runtime_error(
                    "Invalid or closed database connection".to_string(),
                ));
            }

            Ok(entry.pool.clone())
        }
        _ => Err(IntentError::type_error(
            "Expected a database connection handle".to_string(),
        )),
    }
}

/// Get and validate the connection ID from a connection handle.
///
/// Handles are map values in ntnt, so every operation that can affect handle
/// state must verify the per-handle token before using the ID.
fn get_connection_id(conn: &Value) -> Result<u64> {
    match conn {
        Value::Map(map) => {
            let id = match map.get("_pg_connection_id") {
                Some(Value::Int(id)) => *id as u64,
                _ => {
                    return Err(IntentError::type_error(
                        "Expected a database connection handle".to_string(),
                    ));
                }
            };

            let token = match map.get("_pg_handle_token") {
                Some(Value::String(token)) => token,
                _ => {
                    return Err(IntentError::runtime_error(
                        "Invalid or closed database connection".to_string(),
                    ));
                }
            };

            let handles = HANDLE_REGISTRY.lock().map_err(|_| {
                IntentError::runtime_error("Failed to lock Postgres handle registry".to_string())
            })?;

            match handles.get(&id) {
                Some(entry) if entry.token == *token => Ok(id),
                _ => Err(IntentError::runtime_error(
                    "Invalid or closed database connection".to_string(),
                )),
            }
        }
        _ => Err(IntentError::type_error(
            "Expected a database connection handle".to_string(),
        )),
    }
}

/// Check if the connection handle has an active transaction
fn has_active_txn(conn: &Value) -> bool {
    if let Ok(id) = get_connection_id(conn) {
        if let Ok(registry) = TXN_REGISTRY.lock() {
            return registry.contains_key(&id);
        }
    }
    false
}

/// Format a tokio-postgres error with full detail from the database (#33)
fn format_pg_error(prefix: &str, e: &tokio_postgres::Error) -> String {
    // The driver Display omits the bind encoder's cause. Expose only our typed,
    // input-free diagnostics, not arbitrary sources or parameter values.
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        if let Some(error) = cause.downcast_ref::<TemporalCoercionError>() {
            return format!("{}: {}: {}", prefix, e, error);
        }
        if let Some(error) = cause.downcast_ref::<CannotSend>() {
            return format!("{}: {}: {}", prefix, e, error);
        }
        source = cause.source();
    }

    if let Some(db_err) = e.as_db_error() {
        let mut msg = format!("{}: {}", prefix, db_err.message());
        if let Some(detail) = db_err.detail() {
            msg.push_str(&format!(" DETAIL: {}", detail));
        }
        if let Some(hint) = db_err.hint() {
            msg.push_str(&format!(" HINT: {}", hint));
        }
        if let Some(column) = db_err.column() {
            msg.push_str(&format!(" COLUMN: {}", column));
        }
        if let Some(constraint) = db_err.constraint() {
            msg.push_str(&format!(" CONSTRAINT: {}", constraint));
        }
        if let Some(table) = db_err.table() {
            msg.push_str(&format!(" TABLE: {}", table));
        }
        msg
    } else {
        format!("{}: {}", prefix, e)
    }
}

fn is_cached_plan_stale_error(e: &tokio_postgres::Error) -> bool {
    e.as_db_error().is_some_and(|db_err| {
        db_err.code() == &SqlState::FEATURE_NOT_SUPPORTED
            && db_err
                .message()
                .contains("cached plan must not change result type")
    })
}

async fn pg_query_direct(
    client: &ClientWrapper,
    sql: &str,
    param_refs: &[&(dyn ToSql + Sync)],
) -> Result<Value> {
    match client.query(sql, param_refs).await {
        Ok(rows) => {
            let result: Vec<Value> = rows.iter().map(row_to_value).collect();
            Ok(Value::ok(Value::array(result)))
        }
        Err(e) => Ok(Value::err(Value::String(format_pg_error(
            "Query failed",
            &e,
        )))),
    }
}

async fn pg_query_cached(
    client: &ClientWrapper,
    sql: &str,
    param_refs: &[&(dyn ToSql + Sync)],
) -> Result<Value> {
    let stmt = match client.prepare_cached(sql).await {
        Ok(stmt) => stmt,
        Err(e) => {
            return Ok(Value::err(Value::String(format_pg_error(
                "Query failed",
                &e,
            ))));
        }
    };
    match client.query(&stmt, param_refs).await {
        Ok(rows) => {
            let result: Vec<Value> = rows.iter().map(row_to_value).collect();
            Ok(Value::ok(Value::array(result)))
        }
        Err(e) if is_cached_plan_stale_error(&e) => {
            client.statement_cache.remove(sql, &[]);
            pg_query_direct(client, sql, param_refs).await
        }
        Err(e) => Ok(Value::err(Value::String(format_pg_error(
            "Query failed",
            &e,
        )))),
    }
}

async fn pg_query_one_direct(
    client: &ClientWrapper,
    sql: &str,
    param_refs: &[&(dyn ToSql + Sync)],
) -> Result<Value> {
    match client.query_opt(sql, param_refs).await {
        Ok(Some(row)) => Ok(Value::ok(Value::some(row_to_value(&row)))),
        Ok(None) => Ok(Value::ok(sql_none())),
        Err(e) => Ok(Value::err(Value::String(format_pg_error(
            "Query failed",
            &e,
        )))),
    }
}

async fn pg_query_one_cached(
    client: &ClientWrapper,
    sql: &str,
    param_refs: &[&(dyn ToSql + Sync)],
) -> Result<Value> {
    let stmt = match client.prepare_cached(sql).await {
        Ok(stmt) => stmt,
        Err(e) => {
            return Ok(Value::err(Value::String(format_pg_error(
                "Query failed",
                &e,
            ))));
        }
    };
    match client.query_opt(&stmt, param_refs).await {
        Ok(Some(row)) => Ok(Value::ok(Value::some(row_to_value(&row)))),
        Ok(None) => Ok(Value::ok(sql_none())),
        Err(e) if is_cached_plan_stale_error(&e) => {
            client.statement_cache.remove(sql, &[]);
            pg_query_one_direct(client, sql, param_refs).await
        }
        Err(e) => Ok(Value::err(Value::String(format_pg_error(
            "Query failed",
            &e,
        )))),
    }
}

async fn pg_execute_direct(
    client: &ClientWrapper,
    sql: &str,
    param_refs: &[&(dyn ToSql + Sync)],
) -> Result<Value> {
    match client.execute(sql, param_refs).await {
        Ok(count) => Ok(Value::ok(Value::Int(count as i64))),
        Err(e) => Ok(Value::err(Value::String(format_pg_error(
            "Execute failed",
            &e,
        )))),
    }
}

async fn pg_execute_cached(
    client: &ClientWrapper,
    sql: &str,
    param_refs: &[&(dyn ToSql + Sync)],
) -> Result<Value> {
    let stmt = match client.prepare_cached(sql).await {
        Ok(stmt) => stmt,
        Err(e) => {
            return Ok(Value::err(Value::String(format_pg_error(
                "Execute failed",
                &e,
            ))));
        }
    };
    match client.execute(&stmt, param_refs).await {
        Ok(count) => Ok(Value::ok(Value::Int(count as i64))),
        Err(e) if is_cached_plan_stale_error(&e) => {
            client.statement_cache.remove(sql, &[]);
            pg_execute_direct(client, sql, param_refs).await
        }
        Err(e) => Ok(Value::err(Value::String(format_pg_error(
            "Execute failed",
            &e,
        )))),
    }
}

/// Execute a query using either the transaction client or a fresh pool connection
fn pg_query<'a>(
    conn: &Value,
    sql: &str,
    params: impl IntoIterator<Item = &'a Value>,
) -> Result<Value> {
    let params = match query_params(params) {
        Ok(params) => params,
        Err(problem) => return Ok(Value::err(Value::String(problem))),
    };
    let sql_params: Vec<SqlParam> = params
        .into_iter()
        .map(value_to_sql_param)
        .collect::<Result<_>>()?;
    let param_refs: Vec<&(dyn ToSql + Sync)> = sql_params
        .iter()
        .map(|p| p as &(dyn ToSql + Sync))
        .collect();

    let conn_id = get_connection_id(conn)?;

    // Check if there's an active transaction for this connection
    let has_txn = {
        if let Ok(registry) = TXN_REGISTRY.lock() {
            registry.contains_key(&conn_id)
        } else {
            false
        }
    };

    if has_txn {
        // Use the transaction's dedicated connection
        wait_for_db(async {
            let txn_client = {
                let registry = TXN_REGISTRY.lock().map_err(|e| {
                    IntentError::runtime_error(format!("Failed to lock txn registry: {}", e))
                })?;
                registry.get(&conn_id).cloned().ok_or_else(|| {
                    IntentError::runtime_error("Transaction connection lost".to_string())
                })
            }?;

            let client = txn_client.lock_open().await?;
            // Do not use cached statements inside an explicit transaction: if a
            // stale plan fails, Postgres aborts the transaction before retry is
            // possible. Direct query preserves the pre-cache transaction path.
            pg_query_direct(&client, sql, &param_refs).await
        })
    } else {
        // Use a fresh connection from the pool
        let pool = get_pool(conn)?;
        wait_for_db(async {
            let client = pool.get().await.map_err(|e| {
                IntentError::runtime_error(format!("Failed to get connection from pool: {}", e))
            })?;

            pg_query_cached(&client, sql, &param_refs).await
        })
    }
}

/// Execute a query and return a single row (or null)
fn pg_query_one<'a>(
    conn: &Value,
    sql: &str,
    params: impl IntoIterator<Item = &'a Value>,
) -> Result<Value> {
    let params = match query_params(params) {
        Ok(params) => params,
        Err(problem) => return Ok(Value::err(Value::String(problem))),
    };
    let sql_params: Vec<SqlParam> = params
        .into_iter()
        .map(value_to_sql_param)
        .collect::<Result<_>>()?;
    let param_refs: Vec<&(dyn ToSql + Sync)> = sql_params
        .iter()
        .map(|p| p as &(dyn ToSql + Sync))
        .collect();

    let conn_id = get_connection_id(conn)?;

    let has_txn = {
        if let Ok(registry) = TXN_REGISTRY.lock() {
            registry.contains_key(&conn_id)
        } else {
            false
        }
    };

    if has_txn {
        wait_for_db(async {
            let txn_client = {
                let registry = TXN_REGISTRY.lock().map_err(|e| {
                    IntentError::runtime_error(format!("Failed to lock txn registry: {}", e))
                })?;
                registry.get(&conn_id).cloned().ok_or_else(|| {
                    IntentError::runtime_error("Transaction connection lost".to_string())
                })
            }?;

            let client = txn_client.lock_open().await?;
            pg_query_one_direct(&client, sql, &param_refs).await
        })
    } else {
        let pool = get_pool(conn)?;
        wait_for_db(async {
            let client = pool.get().await.map_err(|e| {
                IntentError::runtime_error(format!("Failed to get connection from pool: {}", e))
            })?;

            pg_query_one_cached(&client, sql, &param_refs).await
        })
    }
}

/// Execute a statement (INSERT/UPDATE/DELETE) and return affected row count
fn pg_execute<'a>(
    conn: &Value,
    sql: &str,
    params: impl IntoIterator<Item = &'a Value>,
) -> Result<Value> {
    let params = match query_params(params) {
        Ok(params) => params,
        Err(problem) => return Ok(Value::err(Value::String(problem))),
    };
    let sql_params: Vec<SqlParam> = params
        .into_iter()
        .map(value_to_sql_param)
        .collect::<Result<_>>()?;
    let param_refs: Vec<&(dyn ToSql + Sync)> = sql_params
        .iter()
        .map(|p| p as &(dyn ToSql + Sync))
        .collect();

    let conn_id = get_connection_id(conn)?;

    let has_txn = {
        if let Ok(registry) = TXN_REGISTRY.lock() {
            registry.contains_key(&conn_id)
        } else {
            false
        }
    };

    if has_txn {
        wait_for_db(async {
            let txn_client = {
                let registry = TXN_REGISTRY.lock().map_err(|e| {
                    IntentError::runtime_error(format!("Failed to lock txn registry: {}", e))
                })?;
                registry.get(&conn_id).cloned().ok_or_else(|| {
                    IntentError::runtime_error("Transaction connection lost".to_string())
                })
            }?;

            let client = txn_client.lock_open().await?;
            pg_execute_direct(&client, sql, &param_refs).await
        })
    } else {
        let pool = get_pool(conn)?;
        wait_for_db(async {
            let client = pool.get().await.map_err(|e| {
                IntentError::runtime_error(format!("Failed to get connection from pool: {}", e))
            })?;

            pg_execute_cached(&client, sql, &param_refs).await
        })
    }
}

/// Close a database connection handle.
///
/// This invalidates the logical handle and rolls back its open transaction.
/// The shared pool remains available for warm reuse, but becomes eligible for
/// LRU eviction once no handle, operation or transaction snapshot retains it.
fn pg_close(conn: &Value) -> Result<Value> {
    match conn {
        Value::Map(map) => {
            let (Some(Value::Int(id)), Some(Value::String(token))) =
                (map.get("_pg_connection_id"), map.get("_pg_handle_token"))
            else {
                return Ok(Value::Bool(false));
            };
            let id = *id as u64;
            let removed = {
                // All nested access uses HANDLE -> TXN, also used by BEGIN's
                // final publication. Neither clients nor leases drop in locks.
                let mut handles = HANDLE_REGISTRY.lock().map_err(|_| {
                    IntentError::runtime_error("Failed to lock Postgres handle registry")
                })?;
                if handles.get(&id).is_none_or(|entry| entry.token != *token) {
                    return Ok(Value::Bool(false));
                }
                let mut transactions = TXN_REGISTRY.lock().map_err(|_| {
                    IntentError::runtime_error("Failed to lock Postgres transaction registry")
                })?;
                (handles.remove(&id), transactions.remove(&id))
            };
            // In-flight snapshots retain their lease.
            if let (_, Some(transaction)) = &removed {
                transaction.roll_back();
            }
            drop(removed);
            Ok(Value::Bool(true))
        }
        _ => Err(IntentError::type_error(
            "Expected a database connection handle".to_string(),
        )),
    }
}

/// Begin a transaction — checks out a dedicated connection from the pool
fn pg_begin(conn: &Value) -> Result<Value> {
    let pool = get_pool(conn)?;
    let conn_id = get_connection_id(conn)?;

    // Check if there's already an active transaction
    if has_active_txn(conn) {
        return Ok(Value::err(Value::String(
            "BEGIN failed: a transaction is already active on this connection".to_string(),
        )));
    }

    wait_for_db(async {
        match pool.get().await {
            Ok(client) => {
                // Issue BEGIN on this dedicated connection
                match client.execute("BEGIN", &[]).await {
                    Ok(_) => {
                        // Store the dedicated client in the transaction registry
                        let txn_client = Arc::new(TransactionEntry::new(client, pool.clone()));
                        let publication = (|| -> std::result::Result<(), &'static str> {
                            let handles = HANDLE_REGISTRY
                                .lock()
                                .map_err(|_| "BEGIN failed: could not lock handle registry")?;
                            let Value::Map(map) = conn else {
                                return Err("BEGIN failed: invalid or closed database connection");
                            };
                            let Some(Value::String(token)) = map.get("_pg_handle_token") else {
                                return Err("BEGIN failed: invalid or closed database connection");
                            };
                            if handles
                                .get(&conn_id)
                                .is_none_or(|entry| entry.token != *token)
                            {
                                return Err("BEGIN failed: invalid or closed database connection");
                            }
                            let mut registry = TXN_REGISTRY
                                .lock()
                                .map_err(|_| "BEGIN failed: could not lock transaction registry")?;
                            if registry.contains_key(&conn_id) {
                                return Err("BEGIN failed: a transaction is already active on this connection");
                            }
                            registry.insert(conn_id, txn_client.clone());
                            Ok(())
                        })();
                        if let Err(error) = publication {
                            // BEGIN already reached the server. A close or
                            // competing BEGIN won admission: rollback outside
                            // global locks before allowing pooled reuse.
                            let _ = txn_client.lock().await.end("ROLLBACK").await;
                            return Ok(Value::err(Value::String(error.into())));
                        }
                        crate::stdlib::unit_of_work::opened(Box::new(OpenedTransaction {
                            conn_id,
                            entry: Arc::downgrade(&txn_client),
                        }));
                        // Return the same connection handle
                        Ok(Value::ok(conn.clone()))
                    }
                    Err(e) => Ok(Value::err(Value::String(format!("BEGIN failed: {}", e)))),
                }
            }
            Err(e) => Ok(Value::err(Value::String(format!(
                "BEGIN failed: could not get connection from pool: {}",
                e
            )))),
        }
    })
}

/// Commit a transaction
fn pg_commit(conn: &Value) -> Result<Value> {
    let conn_id = get_connection_id(conn)?;

    wait_for_db(async {
        let txn_client = {
            let registry = TXN_REGISTRY.lock().map_err(|e| {
                IntentError::runtime_error(format!("Failed to lock txn registry: {}", e))
            })?;
            registry.get(&conn_id).cloned().ok_or_else(|| {
                IntentError::runtime_error("No active transaction to commit".to_string())
            })
        }?;

        let mut client = txn_client.lock_open().await?;
        let result = match client.end("COMMIT").await {
            Ok(_) => Ok(Value::ok(Value::Bool(true))),
            Err(e) => Ok(Value::err(Value::String(format!("COMMIT failed: {}", e)))),
        };

        // Remove the transaction client regardless of outcome
        drop(client);
        txn_client.detach(conn_id);

        result
    })
}

/// Rollback a transaction
fn pg_rollback(conn: &Value) -> Result<Value> {
    let conn_id = get_connection_id(conn)?;

    wait_for_db(async {
        let txn_client = {
            let registry = TXN_REGISTRY.lock().map_err(|e| {
                IntentError::runtime_error(format!("Failed to lock txn registry: {}", e))
            })?;
            registry.get(&conn_id).cloned().ok_or_else(|| {
                IntentError::runtime_error("No active transaction to rollback".to_string())
            })
        }?;

        let mut client = txn_client.lock_open().await?;
        let result = match client.end("ROLLBACK").await {
            Ok(_) => Ok(Value::ok(Value::Bool(true))),
            Err(e) => Ok(Value::err(Value::String(format!("ROLLBACK failed: {}", e)))),
        };

        // Remove the transaction client regardless of outcome
        drop(client);
        txn_client.detach(conn_id);

        result
    })
}

/// Initialize the std/db/postgres module
pub fn init() -> HashMap<String, Value> {
    let mut module = HashMap::new();

    // @ntnt connect
    // @module std/db/postgres
    // @module_description PostgreSQL database operations
    // @signature connect(connection_string: String) -> Result<Connection, String>
    // Open or reuse a shared connection pool to a PostgreSQL database.
    //
    // Establishes a URL-keyed shared connection pool using the provided
    // connection string and returns an opaque connection handle that can be
    // passed to query, execute, and transaction functions. Repeated connect()
    // calls with the same connection string reuse the verified shared pool, so
    // request-path connect() calls use the fast path instead of creating a new
    // pool each time. close(handle) invalidates the logical handle and rolls
    // back its open transaction. Unused shared pools stay
    // cached until LRU eviction is needed to admit a different connection key.
    // Each process permits at most 32 shared pools, including pending creations.
    // NTNT_POSTGRES_MAX_SHARED_POOLS overrides this with a positive integer and
    // is read once at first connect; zero is invalid, not an unlimited mode.
    // Invalid configuration or a full registry with no unused pool returns Err.
    // Same-key concurrent connects share one verification. Active handles,
    // in-flight operations and transaction snapshots prevent pool eviction.
    // Pool size defaults to 5 connections per pool (configurable via NTNT_DB_POOL_SIZE
    // env var). All workers share the pool, so total connections =
    // connection strings × pool size.
    //
    // TLS follows sslmode: verify-full checks the certificate chain and host
    // name (host CA store, or sslrootcert=/absolute/ca.pem), verify-ca the chain
    // only (sslrootcert required), require encrypts without verifying the
    // server, disable is plaintext. prefer and allow are rejected because they
    // can fall back to plaintext. Without sslmode, a connection is plaintext
    // only when every host is local (127.0.0.1, ::1, localhost, a Unix socket,
    // or a single-label name such as a Docker service "db"); otherwise it uses
    // verify-full. sslrootcert without sslmode means verify-full, local hosts
    // included. TLS never falls back to plaintext, and the pool identity
    // includes the TLS policy.
    // Trust is read when a pool is created; restart after changing it. With
    // hostaddr and no host, the address is the TLS identity: verify-full then
    // needs a certificate for that IP address.
    // Each new physical connection gets connect_timeout (10 seconds by default)
    // per address for socket setup, TLS negotiation, startup and session checks.
    // Host lookup counts against the first address. A stalled attempt is closed;
    // later addresses and hosts get fresh budgets. This does not limit waiting
    // for a free pool slot or running a query.
    // @param connection_string A PostgreSQL connection URI (e.g. "postgres://user:pass@localhost/mydb")
    // @returns Result::Ok containing a Connection map handle, or Result::Err with a description
    // @see_also close, query, execute, begin
    // @since v0.2.0
    // @tags #database
    // @example connect("postgres://user:pass@localhost/mydb") => Result::Ok(Connection) ~ "Open a database connection"
    // @example connect("postgres://app:secret@db.example.com/app?sslmode=verify-full&sslrootcert=/etc/ssl/db-ca.pem") => Result::Ok(Connection) ~ "Verified TLS with a private CA"
    // @gotcha Without sslmode, a host name with a dot (db.example.com) gets verify-full against the host CA store; add sslmode=disable only for a trusted private network
    // @error TypeError ~ "connect() requires a connection string" fix: "Pass a String connection URI as the argument"
    module.insert(
        "connect".to_string(),
        Value::NativeFunction {
            name: "connect".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| match &args[0] {
                Value::String(conn_str) => pg_connect(conn_str),
                _ => Err(IntentError::type_error(
                    "connect() requires a connection string".to_string(),
                )),
            },
        },
    );

    // @ntnt query
    // @module std/db/postgres
    // @signature query(conn: Connection, sql: String, params: Array | Unit) -> Result<Array<Map>, String>
    // Execute a SQL query and return all matching rows.
    //
    // Runs a parameterized SELECT (or any row-returning statement) against the
    // database. Parameters use PostgreSQL $1, $2, ... placeholders. Each
    // returned row is a Map whose keys are column names. Pass an empty array
    // or Unit when no parameters are needed.
    // Strings bind directly to DATE (YYYY-MM-DD), TIME (HH:MM:SS[.fraction]),
    // TIMESTAMP (date + T/space + time, no timezone), and TIMESTAMPTZ (RFC 3339
    // with Z or a numeric offset). Fractions truncate to microseconds. Invalid
    // temporal strings, including leap seconds, return Err without echoing input.
    // Numbers and Bools are sent as the type the query asks for, and Some(x) and
    // Ok(x) as x. A value that doesn't fit, or an Err, returns Err.
    // @param conn A Connection handle obtained from connect()
    // @param sql The SQL query string with optional $N parameter placeholders
    // @param params An Array of bind parameter values, or Unit for no parameters
    // @returns Result::Ok containing an Array of row Maps, or Result::Err with a description
    // @see_also query_one, execute, connect
    // @since v0.2.0
    // @tags #database
    // @example query(db, "SELECT * FROM users WHERE active = $1", [true]) => Result::Ok([...]) ~ "Query with parameters"
    // @gotcha SQL NULL column values are returned as None, not Unit
    // @error TypeError ~ "query() requires (connection, sql_string, params_array)" fix: "Provide (Connection, String, Array) arguments"
    module.insert(
        "query".to_string(),
        Value::NativeFunction {
            name: "query".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| match (&args[0], &args[1], &args[2]) {
                (conn, Value::String(sql), Value::Array(params)) => pg_query(conn, sql, params),
                (conn, Value::String(sql), Value::Unit) => pg_query(conn, sql, &[]),
                _ => Err(IntentError::type_error(
                    "query() requires (connection, sql_string, params_array)".to_string(),
                )),
            },
        },
    );

    // @ntnt query_one
    // @module std/db/postgres
    // @signature query_one(conn: Connection, sql: String, params: Array | Unit) -> Result<Map | None, String>
    // Execute a SQL query and return at most one row.
    //
    // Behaves like query() but uses PostgreSQL's query_opt internally to
    // return either a single row Map or None when no row matches.
    // Ideal for lookups by primary key or unique column.
    // Uses the same temporal String parameter coercion as query().
    // @param conn A Connection handle obtained from connect()
    // @param sql The SQL query string with optional $N parameter placeholders
    // @param params An Array of bind parameter values, or Unit for no parameters
    // @returns Result::Ok containing a row Map or None if no match, or Result::Err with a description
    // @see_also query, execute, connect
    // @since v0.2.0
    // @tags #database
    // @example query_one(db, "SELECT * FROM users WHERE id = $1", [1]) => Result::Ok({...}) ~ "Fetch one row by ID"
    // @example query_one(db, "SELECT * FROM users WHERE id = $1", [999]) => Result::Ok(None) ~ "No matching row"
    // @gotcha SQL NULL column values are returned as None, not Unit
    // @gotcha After `otherwise`, the value is a Map (row found) or None (no match). Use `is_none(user)` or `user == None` to check for no match — both work.
    // @error TypeError ~ "query_one() requires (connection, sql_string, params_array)" fix: "Provide (Connection, String, Array) arguments"
    module.insert(
        "query_one".to_string(),
        Value::NativeFunction {
            name: "query_one".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| match (&args[0], &args[1], &args[2]) {
                (conn, Value::String(sql), Value::Array(params)) => pg_query_one(conn, sql, params),
                (conn, Value::String(sql), Value::Unit) => pg_query_one(conn, sql, &[]),
                _ => Err(IntentError::type_error(
                    "query_one() requires (connection, sql_string, params_array)".to_string(),
                )),
            },
        },
    );

    // @ntnt execute
    // @module std/db/postgres
    // @signature execute(conn: Connection, sql: String, params: Array | Unit) -> Result<Int, String>
    // Execute a SQL statement and return the number of affected rows.
    //
    // Use this for INSERT, UPDATE, DELETE, and other statements that do not
    // return row data. Parameters use $1, $2, ... placeholders. The Ok
    // variant contains an Int representing the count of rows affected.
    // Uses the same temporal String parameter coercion as query().
    // @param conn A Connection handle obtained from connect()
    // @param sql The SQL statement string with optional $N parameter placeholders
    // @param params An Array of bind parameter values, or Unit for no parameters
    // @returns Result::Ok containing the Int count of affected rows, or Result::Err with a description
    // @see_also query, query_one, connect, begin
    // @since v0.2.0
    // @tags #database
    // @example execute(db, "INSERT INTO users (name) VALUES ($1)", ["Alice"]) => Result::Ok(1) ~ "Insert one row"
    // @error TypeError ~ "execute() requires (connection, sql_string, params_array)" fix: "Provide (Connection, String, Array) arguments"
    module.insert(
        "execute".to_string(),
        Value::NativeFunction {
            name: "execute".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| match (&args[0], &args[1], &args[2]) {
                (conn, Value::String(sql), Value::Array(params)) => pg_execute(conn, sql, params),
                (conn, Value::String(sql), Value::Unit) => pg_execute(conn, sql, &[]),
                _ => Err(IntentError::type_error(
                    "execute() requires (connection, sql_string, params_array)".to_string(),
                )),
            },
        },
    );

    // @ntnt close
    // @module std/db/postgres
    // @signature close(conn: Connection) -> Bool
    // Close a PostgreSQL database connection handle.
    //
    // Invalidates this logical handle and rolls back its open transaction.
    // The shared pool stays cached for reuse,
    // but is eligible for LRU eviction when no handle or in-flight operation or
    // transaction snapshot retains it. Returns true if the handle was accepted
    // for close, false otherwise.
    // @param conn A Connection handle obtained from connect()
    // @returns true if the connection was successfully closed, false if it was not found
    // @see_also connect
    // @since v0.2.0
    // @tags #database
    // @example close(db) => true ~ "Close an open connection"
    // @error TypeError ~ "Expected a database connection handle" fix: "Pass a Connection handle returned by connect()"
    module.insert(
        "close".to_string(),
        Value::NativeFunction {
            name: "close".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| pg_close(&args[0]),
        },
    );

    // @ntnt begin
    // @module std/db/postgres
    // @signature begin(conn: Connection) -> Result<Connection, String>
    // Begin a database transaction.
    //
    // Checks out a dedicated connection from the pool and issues a SQL BEGIN
    // statement. On success the same connection handle is returned inside
    // Result::Ok -- subsequent query() and execute() calls on that handle
    // operate within the transaction until commit() or rollback() is called.
    // If a request, task, job or WebSocket callback opens a transaction and ends
    // without finishing it, it is rolled back.
    // @param conn A Connection handle obtained from connect()
    // @returns Result::Ok containing the Connection handle (now in a transaction), or Result::Err with a description
    // @see_also commit, rollback, execute, query
    // @since v0.2.0
    // @tags #database
    // @example begin(db) => Result::Ok(Connection) ~ "Start a transaction"
    // @error RuntimeError ~ "Failed to lock connection: ..." fix: "Ensure the connection is not being used concurrently"
    module.insert(
        "begin".to_string(),
        Value::NativeFunction {
            name: "begin".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| pg_begin(&args[0]),
        },
    );

    // @ntnt commit
    // @module std/db/postgres
    // @signature commit(conn: Connection) -> Result<Bool, String>
    // Commit the current transaction.
    //
    // Issues a SQL COMMIT on the dedicated transaction connection, making all
    // changes since the last begin() permanent. Returns true on success.
    // The dedicated connection is returned to the pool after commit.
    // @param conn A Connection handle with an active transaction from begin()
    // @returns true on success, or Result::Err with a description on failure
    // @see_also begin, rollback
    // @since v0.2.0
    // @tags #database
    // @example commit(db) => true ~ "Commit an active transaction"
    // @error RuntimeError ~ "COMMIT failed: ..." fix: "Ensure a transaction was started with begin() before committing"
    module.insert(
        "commit".to_string(),
        Value::NativeFunction {
            name: "commit".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| pg_commit(&args[0]),
        },
    );

    // @ntnt rollback
    // @module std/db/postgres
    // @signature rollback(conn: Connection) -> Result<Bool, String>
    // Roll back the current transaction.
    //
    // Issues a SQL ROLLBACK on the dedicated transaction connection, discarding
    // all changes made since the last begin(). Returns true on success. The
    // dedicated connection is returned to the pool after rollback.
    // @param conn A Connection handle with an active transaction from begin()
    // @returns true on success, or Result::Err with a description on failure
    // @see_also begin, commit
    // @since v0.2.0
    // @tags #database
    // @example rollback(db) => true ~ "Roll back an active transaction"
    // @error RuntimeError ~ "ROLLBACK failed: ..." fix: "Ensure a transaction was started with begin() before rolling back"
    module.insert(
        "rollback".to_string(),
        Value::NativeFunction {
            name: "rollback".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| pg_rollback(&args[0]),
        },
    );

    module
}

#[cfg(test)]
mod temporal_tests;

#[cfg(test)]
mod tests {
    use super::connect::unopened_pool;
    use super::*;

    #[test]
    fn test_module_init() {
        let module = init();
        assert!(module.contains_key("connect"));
        assert!(module.contains_key("query"));
        assert!(module.contains_key("query_one"));
        assert!(module.contains_key("execute"));
        assert!(module.contains_key("close"));
        assert!(module.contains_key("begin"));
        assert!(module.contains_key("commit"));
        assert!(module.contains_key("rollback"));
    }

    fn key_for(connection_string: &str) -> String {
        pool_key(&runtime_tls::resolve(connection_string).unwrap())
    }

    #[test]
    fn pool_key_includes_the_effective_tls_policy() {
        let host = "host=db.example.com user=app dbname=app";
        // Absent sslmode on a remote host is verify-full against the host store.
        assert_eq!(
            key_for(host),
            key_for(&format!("{host} sslmode=verify-full"))
        );
        assert_ne!(key_for(host), key_for(&format!("{host} sslmode=require")));
        assert_ne!(key_for(host), key_for(&format!("{host} sslmode=disable")));
        assert_ne!(
            key_for(&format!("{host} sslmode=verify-full")),
            key_for(&format!(
                "{host} sslmode=verify-full sslrootcert={}",
                ca_path("a.pem")
            ))
        );
        assert_ne!(
            key_for(&format!("{host} sslrootcert={}", ca_path("a.pem"))),
            key_for(&format!("{host} sslrootcert={}", ca_path("b.pem")))
        );
        // Absent sslmode on a local host is plaintext, the same as disable.
        let local = "host=localhost user=app dbname=app";
        assert_eq!(key_for(local), key_for(&format!("{local} sslmode=disable")));
        assert_ne!(key_for(local), key_for(&format!("{local} sslmode=require")));
    }

    /// An absolute CA path on this platform, as a connection string holds it.
    fn ca_path(name: &str) -> String {
        if cfg!(windows) {
            format!("C:/ntnt/{name}")
        } else {
            format!("/etc/ntnt/{name}")
        }
    }

    #[test]
    fn test_postgres_pool_key_normalizes_default_port_and_query_order() {
        let a = "postgres://user:pass@localhost/db?sslmode=disable&application_name=ntnt";
        let b = "postgres://user:pass@localhost:5432/db?application_name=ntnt&sslmode=disable";

        assert_eq!(key_for(a), key_for(b));
    }

    #[test]
    fn test_postgres_pool_key_separates_different_passwords() {
        let a = "postgres://user:first@localhost/db";
        let b = "postgres://user:second@localhost/db";

        assert_ne!(key_for(a), key_for(b));
    }

    #[test]
    fn close_during_inflight_operation_keeps_shared_pool_leased() {
        let registry = pool_registry::PoolRegistry::new(1);
        let pool = registry
            .get_or_create(hash_pool_key("inflight"), unopened_pool)
            .unwrap();
        let handle = register_pool_handle(pool.clone()).unwrap();
        let Value::EnumValue { values, .. } = handle else {
            panic!("expected handle result")
        };
        let conn = &values[0];
        drop(pool);
        let inflight = get_pool(conn).unwrap();
        assert!(matches!(pg_close(conn), Ok(Value::Bool(true))));
        let other =
            registry.get_or_create(hash_pool_key("other"), || panic!("busy pool was evicted"));
        assert!(other.is_err());
        assert!(!inflight.is_closed());
        drop(inflight);
        assert!(registry
            .get_or_create(hash_pool_key("other"), || Err(
                "factory ran after release".into()
            ))
            .unwrap_err()
            .contains("factory ran"));
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn transaction_snapshot_keeps_pool_leased_after_handle_close() {
        let url = std::env::var("NTNT_POSTGRES_TEST_URL").expect("test database URL required");
        let registry = PoolRegistry::new(1);
        let pool = registry
            .get_or_create(hash_pool_key("transaction-lease"), || {
                create_verified_pool(&url)
            })
            .unwrap();
        let handle = register_pool_handle(pool.clone()).unwrap();
        let Value::EnumValue { values, .. } = handle else {
            panic!("expected handle result")
        };
        let conn = &values[0];
        drop(pool);
        let begun = pg_begin(conn).unwrap();
        assert!(matches!(begun, Value::EnumValue { ref variant, .. } if variant == "Ok"));
        let id = get_connection_id(conn).unwrap();
        let snapshot = TXN_REGISTRY.lock().unwrap().get(&id).unwrap().clone();
        assert!(matches!(pg_close(conn), Ok(Value::Bool(true))));
        let admission = registry.get_or_create(hash_pool_key("other"), || {
            Err("factory must not run while transaction snapshot lives".into())
        });
        assert!(DB_RUNTIME.block_on(snapshot.lock()).ended);
        drop(snapshot);
        assert!(
            admission
                .unwrap_err()
                .contains("NTNT_POSTGRES_MAX_SHARED_POOLS"),
            "transaction snapshots must own the pool lease"
        );
        assert!(registry
            .get_or_create(hash_pool_key("other"), || Err(
                "factory ran after release".into()
            ))
            .unwrap_err()
            .contains("factory ran"));
    }

    /// Run `work` on another thread until it waits for the transaction's client.
    fn while_client_is_held<T: Send + 'static>(
        entry: &Arc<TransactionEntry>,
        conn: &Value,
        work: impl FnOnce(&Value) -> T + Send + 'static,
    ) -> std::thread::JoinHandle<T> {
        let Value::Map(map) = conn else {
            panic!("expected handle")
        };
        let (Value::Int(id), Value::String(token)) =
            (&map["_pg_connection_id"], &map["_pg_handle_token"])
        else {
            panic!("expected handle")
        };
        let (id, token) = (*id, token.clone());
        let holders = Arc::strong_count(entry);
        let worker = std::thread::spawn(move || {
            work(&Value::Map(HashMap::from([
                ("_pg_connection_id".into(), Value::Int(id)),
                ("_pg_handle_token".into(), Value::String(token)),
            ])))
        });
        // The worker has looked the transaction up once it holds it as well.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while Arc::strong_count(entry) == holders {
            assert!(std::time::Instant::now() < deadline, "worker never started");
            std::thread::yield_now();
        }
        worker
    }

    fn pooled_handle(size: usize) -> Value {
        let url = std::env::var("NTNT_POSTGRES_TEST_URL").expect("test database URL required");
        let pool = Arc::new(SharedPool(create_verified_pool(&url).unwrap()));
        pool.resize(size);
        let Value::EnumValue { mut values, .. } = register_pool_handle(pool).unwrap() else {
            panic!("expected handle result")
        };
        values.remove(0)
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn each_column_type_gets_the_value_that_was_sent() {
        let conn = pooled_handle(1);
        let ask = |sql: &str, value: Value| {
            let answer = pg_query_one(&conn, sql, &[value]).unwrap().to_string();
            answer.replace("{ v: ", "").replace(" }", "")
        };
        for (value, written) in [
            (Value::Int(5), "5"),
            (Value::Float(5.0), "5"),
            (Value::some(Value::Int(5)), "5"),
            (Value::ok(Value::String("5".into())), "5"),
        ] {
            for ty in [
                "smallint",
                "integer",
                "bigint",
                "real",
                "double precision",
                "numeric",
                "text",
                "varchar(9)",
                "jsonb",
            ] {
                let got = ask(&format!("SELECT ($1::{ty})::text AS v"), value.clone());
                assert_eq!(got, written, "{value} as {ty}");
            }
        }
        for (ty, value, written) in [
            ("double precision", Value::Int(5_000_000_000), "5000000000"),
            ("numeric", Value::Float(2.5), "2.5"),
            ("text", Value::Bool(true), "true"),
            ("integer", Value::none(), "none"),
        ] {
            let got = ask(&format!("SELECT ($1::{ty})::text AS v"), value);
            assert_eq!(got, written, "{ty}");
        }
        for (ty, value, reason) in [
            (
                "bigint",
                Value::Float(2.5),
                "a Float that isn't a whole number can't be sent as INT8",
            ),
            (
                "timestamp",
                Value::Int(5_000_000_000),
                "an Int can't be sent as TIMESTAMP",
            ),
            ("integer", Value::Bool(true), "a Bool can't be sent as INT4"),
            (
                "integer",
                Value::err(Value::String("down".into())),
                "Parameter 1 is an Err (down)",
            ),
        ] {
            let got = ask(&format!("SELECT $1::{ty} AS v"), value);
            assert!(got.contains(reason), "{ty}: {got}");
        }
        pg_close(&conn).unwrap();
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn a_numeric_of_any_size_comes_back() {
        let conn = pooled_handle(1);
        for (sql, expected) in [
            ("1e32::numeric", vec![1e32]),
            ("-1234567.891::numeric", vec![-1234567.891]),
            (
                "ARRAY[1, 1e32, 1e100, 1e-50, 0]::numeric[]",
                vec![1.0, 1e32, 1e100, 1e-50, 0.0],
            ),
        ] {
            let row = pg_query_one(&conn, &format!("SELECT {sql} AS v"), &[]).unwrap();
            let Ok(Value::Map(row)) = held(&row) else {
                panic!("{sql}: {row}")
            };
            let items = match &row["v"] {
                Value::Array(items) => items.dense_values().unwrap().to_vec(),
                one => vec![one.clone()],
            };
            assert_eq!(items.len(), expected.len(), "{sql}");
            for (item, expected) in items.iter().zip(expected) {
                assert!(
                    matches!(item, Value::Float(n) if *n == expected),
                    "{sql}: {item}"
                );
            }
        }
        pg_close(&conn).unwrap();
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn a_null_in_a_list_comes_back_as_none_beside_the_others() {
        let conn = pooled_handle(1);
        let items = |a: Value, b: Value| Value::array(vec![Value::some(a), Value::none(), b]);
        let (one, two) = (Value::Int(1), Value::Int(2));
        let text = |s: &str| Value::String(s.into());
        for (ty, sent, back) in [
            ("smallint", items(one.clone(), two.clone()), "[1, none, 2]"),
            ("integer", items(one.clone(), two.clone()), "[1, none, 2]"),
            ("bigint", items(one, two), "[1, none, 2]"),
            ("text", items(text("a"), text("b")), "[a, none, b]"),
            ("varchar", items(text("a"), text("b")), "[a, none, b]"),
            (
                "double precision",
                items(Value::Float(1.5), Value::Int(2)),
                "[1.5, none, 2]",
            ),
            (
                "real",
                items(Value::Float(1.5), Value::Int(2)),
                "[1.5, none, 2]",
            ),
            (
                "numeric",
                items(Value::Float(1.5), Value::Int(2)),
                "[1.5, none, 2]",
            ),
            (
                "boolean",
                items(Value::Bool(true), Value::Bool(false)),
                "[true, none, false]",
            ),
        ] {
            let sql = format!("SELECT $1::{ty}[] AS v");
            let row = pg_query_one(&conn, &sql, &[sent]).unwrap();
            assert_eq!(row.to_string(), format!("{{ v: {back} }}"), "{ty}");
        }
        pg_close(&conn).unwrap();
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn a_column_with_a_domain_takes_what_its_base_type_takes() {
        let conn = pooled_handle(1);
        pg_begin(&conn).unwrap();
        for sql in [
            "CREATE DOMAIN ntnt_test_count AS bigint CHECK (VALUE > 0)",
            "CREATE TABLE ntnt_test_counts (n ntnt_test_count)",
        ] {
            pg_execute(&conn, sql, std::iter::empty::<&Value>()).unwrap();
        }
        for value in [Value::Int(5), Value::some(Value::Int(6))] {
            let sent = pg_execute(&conn, "INSERT INTO ntnt_test_counts VALUES ($1)", &[value]);
            assert_eq!(sent.unwrap().to_string(), "1");
        }
        let sql = "SELECT sum(n)::text AS v FROM ntnt_test_counts WHERE n > $1";
        let total = pg_query_one(&conn, sql, &[Value::Int(1)]).unwrap();
        assert_eq!(total.to_string(), "{ v: 11 }");
        pg_rollback(&conn).unwrap();
        pg_close(&conn).unwrap();
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn int_lists_come_back_as_they_were_sent() {
        let conn = pooled_handle(1);
        let big = i64::from(i32::MAX) + 1;
        let select = |column: &str, items: Vec<Value>| {
            let sql = format!("SELECT $1::{column}[] AS xs");
            pg_query_one(&conn, &sql, &[Value::array(items)]).unwrap()
        };
        for (column, numbers) in [
            ("smallint", [1, 300]),
            ("integer", [1, -70_000]),
            ("bigint", [1, big]),
        ] {
            let row = select(column, numbers.map(Value::Int).to_vec()).to_string();
            let expected = format!("[{}, {}]", numbers[0], numbers[1]);
            assert!(row.contains(&expected), "{column}: {row}");
        }
        for (column, items) in [
            ("smallint", vec![Value::Int(40_000)]),
            ("integer", vec![Value::Int(big)]),
            ("integer", vec![Value::Int(1), Value::Float(2.5)]),
        ] {
            let refused = select(column, items);
            assert!(
                matches!(&refused, Value::EnumValue { variant, .. } if variant == "Err"),
                "{column}: {refused}"
            );
        }
        pg_close(&conn).unwrap();
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn a_waiting_query_does_not_run_after_its_transaction_ends() {
        let conn = pooled_handle(1);
        let id = get_connection_id(&conn).unwrap();
        pg_begin(&conn).unwrap();
        let entry = TXN_REGISTRY.lock().unwrap().get(&id).unwrap().clone();
        let statements: [fn(&Value) -> Result<Value>; 3] = [
            |conn| pg_execute(conn, "SELECT 1", std::iter::empty::<&Value>()),
            |conn| pg_query(conn, "SELECT 1", std::iter::empty::<&Value>()),
            |conn| pg_query_one(conn, "SELECT 1", std::iter::empty::<&Value>()),
        ];
        for run in statements {
            let mut client = DB_RUNTIME.block_on(entry.lock());
            let waiting = while_client_is_held(&entry, &conn, move |conn| {
                run(conn).map(|_| ()).map_err(|e| e.to_string())
            });
            client.ended = true;
            drop(client);
            let error = waiting.join().unwrap().unwrap_err();
            assert!(error.contains("already ended"), "{error}");
            DB_RUNTIME.block_on(entry.lock()).ended = false;
        }
        pg_close(&conn).unwrap();
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn a_slow_commit_leaves_a_newer_transaction_alone() {
        use crate::stdlib::unit_of_work::OpenTransaction as _;
        let conn = pooled_handle(2);
        let id = get_connection_id(&conn).unwrap();
        pg_begin(&conn).unwrap();
        let first = TXN_REGISTRY.lock().unwrap().get(&id).unwrap().clone();
        let client = DB_RUNTIME.block_on(first.lock());
        let commit = while_client_is_held(&first, &conn, |conn| pg_commit(conn).is_ok());
        // The work that opened it ends while a task is committing it.
        let opened = OpenedTransaction {
            conn_id: id,
            entry: Arc::downgrade(&first),
        };
        assert!(opened.roll_back());
        pg_begin(&conn).unwrap();
        let second = TXN_REGISTRY.lock().unwrap().get(&id).unwrap().clone();
        assert!(!Arc::ptr_eq(&first, &second));
        drop(client);
        assert!(commit.join().unwrap());
        assert!(
            has_active_txn(&conn),
            "the commit removed a newer transaction"
        );
        assert!(!opened.roll_back());
        assert!(
            has_active_txn(&conn),
            "stale cleanup removed a newer transaction"
        );
        pg_close(&conn).unwrap();
    }

    /// Without a finished COMMIT or ROLLBACK, the connection must not be pooled.
    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn unfinished_transaction_connection_never_returns_to_the_pool() {
        let url = std::env::var("NTNT_POSTGRES_TEST_URL").expect("test database URL required");
        let pool = Arc::new(SharedPool(create_verified_pool(&url).unwrap()));
        pool.resize(1);
        let handle = register_pool_handle(pool.clone()).unwrap();
        let Value::EnumValue { values, .. } = handle else {
            panic!("expected handle result")
        };
        let conn = &values[0];
        let backend = || {
            DB_RUNTIME.block_on(async {
                let client = pool.get().await.unwrap();
                client
                    .query_one("SELECT pg_backend_pid()", &[])
                    .await
                    .unwrap()
                    .get::<_, i32>(0)
            })
        };
        let first = backend();
        pg_begin(conn).unwrap();
        pg_commit(conn).unwrap();
        assert_eq!(backend(), first, "a finished transaction keeps it");

        pg_begin(conn).unwrap();
        let id = get_connection_id(conn).unwrap();
        let in_use = TXN_REGISTRY.lock().unwrap().get(&id).unwrap().clone();
        let query = DB_RUNTIME.block_on(in_use.lock());
        // Close finds the connection busy, so it can't send ROLLBACK.
        assert!(matches!(pg_close(conn), Ok(Value::Bool(true))));
        assert!(!query.ended);
        drop(query);
        drop(in_use);
        assert_ne!(backend(), first);
    }

    #[test]
    #[ignore = "requires NTNT_POSTGRES_TEST_URL"]
    fn begin_cannot_publish_after_close_while_checkout_waits() {
        let url = std::env::var("NTNT_POSTGRES_TEST_URL").expect("test database URL required");
        let pool = Arc::new(SharedPool(create_verified_pool(&url).unwrap()));
        pool.resize(1);
        let blocker = DB_RUNTIME.block_on(pool.get()).unwrap();
        let handle = register_pool_handle(pool.clone()).unwrap();
        let Value::EnumValue { values, .. } = handle else {
            panic!("expected handle result")
        };
        let conn = values[0].clone();
        let id = get_connection_id(&conn).unwrap();
        let token = HANDLE_REGISTRY
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .token
            .clone();
        let worker = std::thread::spawn(move || {
            let worker_conn = Value::Map(HashMap::from([
                ("_pg_connection_id".into(), Value::Int(id as i64)),
                ("_pg_handle_token".into(), Value::String(token)),
            ]));
            matches!(pg_begin(&worker_conn), Ok(Value::EnumValue { ref variant, .. }) if variant == "Err")
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while pool.status().waiting == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "BEGIN did not reach pool checkout"
            );
            std::thread::yield_now();
        }
        assert!(matches!(pg_close(&conn), Ok(Value::Bool(true))));
        drop(blocker);
        let rejected = worker.join().unwrap();
        let leaked = TXN_REGISTRY.lock().unwrap().remove(&id);
        if let Some(entry) = &leaked {
            DB_RUNTIME.block_on(async {
                entry.lock().await.batch_execute("ROLLBACK").await.unwrap();
            });
        }
        assert!(
            leaked.is_none(),
            "closed handle must not receive a late BEGIN publication"
        );
        assert!(rejected, "late BEGIN must return a recoverable error");
        // The rejected BEGIN must be rolled back before the client is recycled.
        let client = DB_RUNTIME.block_on(pool.get()).unwrap();
        let first_txid = DB_RUNTIME
            .block_on(client.query_one("SELECT txid_current()", &[]))
            .unwrap()
            .get::<_, i64>(0);
        let second_txid = DB_RUNTIME
            .block_on(client.query_one("SELECT txid_current()", &[]))
            .unwrap()
            .get::<_, i64>(0);
        assert_ne!(
            first_txid, second_txid,
            "rejected BEGIN returned a client still in a transaction"
        );
    }

    #[test]
    fn test_close_rejects_unregistered_handle() {
        let id = CONNECTION_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut handle = HashMap::new();
        handle.insert("_pg_connection_id".to_string(), Value::Int(id as i64));
        handle.insert(
            "_pg_handle_token".to_string(),
            Value::String("test-token".to_string()),
        );
        let conn = Value::Map(handle);

        assert!(matches!(pg_close(&conn), Ok(Value::Bool(false))));
        let err = get_pool(&conn).expect_err("unregistered handle should not resolve a pool");
        assert!(err
            .to_string()
            .contains("Invalid or closed database connection"));
    }

    #[test]
    fn test_close_requires_matching_handle_token() {
        let pool = unopened_pool().unwrap();

        let id = CONNECTION_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        HANDLE_REGISTRY.lock().unwrap().insert(
            id,
            HandleEntry {
                pool: Arc::new(SharedPool(pool)),
                token: "real-token".to_string(),
            },
        );

        let mut forged = HashMap::new();
        forged.insert("_pg_connection_id".to_string(), Value::Int(id as i64));
        forged.insert(
            "_pg_handle_token".to_string(),
            Value::String("wrong-token".to_string()),
        );
        assert!(matches!(
            pg_close(&Value::Map(forged)),
            Ok(Value::Bool(false))
        ));
        assert!(HANDLE_REGISTRY.lock().unwrap().contains_key(&id));

        let mut valid = HashMap::new();
        valid.insert("_pg_connection_id".to_string(), Value::Int(id as i64));
        valid.insert(
            "_pg_handle_token".to_string(),
            Value::String("real-token".to_string()),
        );
        assert!(matches!(
            pg_close(&Value::Map(valid)),
            Ok(Value::Bool(true))
        ));
        assert!(!HANDLE_REGISTRY.lock().unwrap().contains_key(&id));
    }

    #[test]
    fn test_json_to_intent_value() {
        let json = serde_json::json!({
            "name": "test",
            "count": 42,
            "active": true,
            "tags": ["a", "b"]
        });

        let value = json_to_intent_value(&json);
        match value {
            Value::Map(map) => {
                match map.get("name") {
                    Some(Value::String(s)) => assert_eq!(s, "test"),
                    _ => panic!("Expected name to be String"),
                }
                match map.get("count") {
                    Some(Value::Int(i)) => assert_eq!(*i, 42),
                    _ => panic!("Expected count to be Int"),
                }
                match map.get("active") {
                    Some(Value::Bool(b)) => assert!(*b),
                    _ => panic!("Expected active to be Bool"),
                }
                match map.get("tags") {
                    Some(Value::Array(arr)) => assert_eq!(arr.len(), 2),
                    _ => panic!("Expected tags to be Array"),
                }
            }
            _ => panic!("Expected Map"),
        }
    }

    #[test]
    fn int_lists_keep_every_number() {
        use tokio_postgres::types::{FromSql, Type};
        let encode = |items: Vec<Value>, ty: &Type| {
            let param = value_to_sql_param(&Value::array(items)).map_err(|e| e.to_string())?;
            let mut out = tokio_postgres::types::private::BytesMut::new();
            param.to_sql(ty, &mut out).map_err(|e| e.to_string())?;
            Ok::<_, String>(out)
        };
        let big = i64::from(i32::MAX) + 1;
        let out = encode(vec![Value::Int(1), Value::Int(big)], &Type::INT8_ARRAY).unwrap();
        assert_eq!(
            Vec::<i64>::from_sql(&Type::INT8_ARRAY, &out).unwrap(),
            [1, big]
        );
        let out = encode(vec![Value::Int(1), Value::Int(-7)], &Type::INT4_ARRAY).unwrap();
        assert_eq!(
            Vec::<i32>::from_sql(&Type::INT4_ARRAY, &out).unwrap(),
            [1, -7]
        );
        let out = encode(vec![Value::Int(300)], &Type::INT2_ARRAY).unwrap();
        assert_eq!(
            Vec::<i16>::from_sql(&Type::INT2_ARRAY, &out).unwrap(),
            [300]
        );
        for (items, ty, error) in [
            (
                vec![Value::Int(big)],
                Type::INT4_ARRAY,
                "an Int this large can't be sent as INT4",
            ),
            (
                vec![Value::Int(40000)],
                Type::INT2_ARRAY,
                "an Int this large can't be sent as INT2",
            ),
            (
                vec![Value::Int(1), Value::Float(2.5)],
                Type::INT4_ARRAY,
                "a Float that isn't a whole number can't be sent as INT4",
            ),
        ] {
            let got = encode(items, &ty).unwrap_err();
            assert!(got.contains(error), "{got}");
        }
    }

    #[test]
    fn test_value_to_sql_param() {
        // Test integer conversion
        let param = value_to_sql_param(&Value::Int(42)).expect("integer parameter");
        match param {
            SqlParam::Int(v) => assert_eq!(v, 42),
            _ => panic!("Expected Int"),
        }

        // Test boolean conversion
        let param = value_to_sql_param(&Value::Bool(true)).expect("boolean parameter");
        match param {
            SqlParam::Bool(v) => assert!(v),
            _ => panic!("Expected Bool"),
        }

        // Test string conversion
        let param =
            value_to_sql_param(&Value::String("test".to_string())).expect("string parameter");
        match param {
            SqlParam::String(v) => assert_eq!(v, "test"),
            _ => panic!("Expected String"),
        }
    }

    #[test]
    fn secret_values_are_rejected_from_postgres_parameters() {
        let canary = "postgres-secret-canary";
        let value = Value::array(vec![Value::Secret(
            crate::interpreter::SecretValue::new("POSTGRES_SECRET", canary).expect("valid secret"),
        )]);

        let error = value_to_sql_param(&value).expect_err("PostgreSQL must reject secrets");
        assert!(!error.to_string().contains(canary));
    }

    #[test]
    fn test_pg_query_cached_recovers_from_stale_result_plan() {
        let Some(url) = std::env::var("NTNT_POSTGRES_TEST_URL")
            .ok()
            .or_else(|| std::env::var("NTNT_AUTH_TEST_POSTGRES_URL").ok())
        else {
            eprintln!(
                "[postgres-test] skipping stale prepared-statement cache test — set NTNT_POSTGRES_TEST_URL"
            );
            return;
        };

        DB_RUNTIME.block_on(async {
            let target = runtime_tls::resolve(&url).unwrap();
            let config = target.pool_config().unwrap();
            let tls = target.connector(runtime_tls::handshake_timeout(&config)).await.unwrap();
            let pool = build_pool(config, tls).unwrap();
            pool.resize(1);
            let client = pool.get().await.expect("test Postgres should connect");
            let sql = "SELECT value FROM ntnt_cached_plan_shape";

            client
                .batch_execute(
                    "DROP TABLE IF EXISTS ntnt_cached_plan_shape;\n                     CREATE TEMP TABLE ntnt_cached_plan_shape (value integer);\n                     INSERT INTO ntnt_cached_plan_shape VALUES (1);",
                )
                .await
                .expect("should create integer temp table");
            let first = pg_query_cached(&client, sql, &[]).await.unwrap();
            assert_result_ok_array_len(&first, 1);

            client
                .batch_execute(
                    "DROP TABLE ntnt_cached_plan_shape;\n                     CREATE TEMP TABLE ntnt_cached_plan_shape (value text);\n                     INSERT INTO ntnt_cached_plan_shape VALUES ('changed');",
                )
                .await
                .expect("should recreate temp table with changed result type");

            let stale_stmt = client
                .prepare_cached(sql)
                .await
                .expect("changed-shape query should remain in the statement cache");
            let stale_result = client.query(&stale_stmt, &[]).await;
            match stale_result {
                Err(error) => assert!(
                    is_cached_plan_stale_error(&error),
                    "expected cached-plan stale error, got {error}"
                ),
                Ok(_) => panic!("expected cached prepared statement to be stale after result type change"),
            }

            let second = pg_query_cached(&client, sql, &[]).await.unwrap();
            assert_result_ok_array_len(&second, 1);
        });
    }

    fn assert_result_ok_array_len(value: &Value, expected_len: usize) {
        match value {
            Value::EnumValue {
                enum_name,
                variant,
                values,
            } if enum_name == "Result" && variant == "Ok" => match values.as_slice() {
                [Value::Array(rows)] => assert_eq!(rows.len(), expected_len),
                other => panic!("expected Result::Ok(Array), got {other:?}"),
            },
            other => panic!("expected Result::Ok, got {other:?}"),
        }
    }
}
