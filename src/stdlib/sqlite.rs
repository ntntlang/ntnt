//! std/db/sqlite module - SQLite database driver
//!
//! Provides connection management, queries, and transactions for SQLite.
//! SQLite is bundled — no external dependencies needed.
//!
//! ```intent
//! import { connect, query, execute, close } from "std/db/sqlite"
//!
//! let db = connect("app.db")        // File-based database
//! let db = connect(":memory:")      // In-memory database
//! execute(db, "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)", [])
//! execute(db, "INSERT INTO users (name) VALUES (?)", ["Alice"])
//! let rows = query(db, "SELECT * FROM users", [])
//! close(db)
//! ```

use crate::error::IntentError;
use crate::interpreter::Value;
use crate::stdlib::plain_data::query_params;
use crate::stdlib::unit_of_work;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

type Result<T> = std::result::Result<T, IntentError>;

/// Thread-safe connection registry (same pattern as postgres.rs)
static CONNECTION_REGISTRY: std::sync::LazyLock<Mutex<HashMap<u64, SharedConnection>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static CONNECTION_ID_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

type SharedConnection = Arc<Mutex<TrackedConnection>>;

/// A connection and the transaction open on it, if any. SQL such as
/// `execute(db, "BEGIN")` opens one as well as `begin()`, so this follows the
/// connection's own state.
struct TrackedConnection {
    connection: Connection,
    transaction: Option<Arc<()>>,
}

impl TrackedConnection {
    fn share(connection: Connection) -> SharedConnection {
        Arc::new(Mutex::new(Self {
            connection,
            transaction: None,
        }))
    }
}

impl std::ops::Deref for TrackedConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.connection
    }
}

/// Exclusive use of a connection. Notes on release whether a transaction was
/// opened or ended meanwhile.
struct LockedConnection<'a> {
    guard: MutexGuard<'a, TrackedConnection>,
    shared: &'a SharedConnection,
}

fn lock(shared: &SharedConnection) -> Result<LockedConnection<'_>> {
    let guard = shared
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Failed to lock connection: {}", e)))?;
    Ok(LockedConnection { guard, shared })
}

impl std::ops::Deref for LockedConnection<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.guard.connection
    }
}

impl Drop for LockedConnection<'_> {
    fn drop(&mut self) {
        if self.guard.is_autocommit() {
            self.guard.transaction = None;
        } else if self.guard.transaction.is_none() {
            let transaction = Arc::new(());
            unit_of_work::opened(Box::new(OpenedTransaction {
                connection: Arc::downgrade(self.shared),
                transaction: Arc::downgrade(&transaction),
            }));
            self.guard.transaction = Some(transaction);
        }
    }
}

/// A transaction as the request, task or job that opened it sees it.
struct OpenedTransaction {
    connection: Weak<Mutex<TrackedConnection>>,
    transaction: Weak<()>,
}

impl unit_of_work::OpenTransaction for OpenedTransaction {
    fn is_open(&self) -> bool {
        self.transaction.strong_count() > 0
    }

    fn roll_back(&self) -> bool {
        // Don't wait for whoever uses the connection now if ours has ended.
        if !self.is_open() {
            return false;
        }
        let Some(connection) = self.connection.upgrade() else {
            return false;
        };
        let Ok(connection) = lock(&connection) else {
            return false;
        };
        // Checked under the lock: a later transaction is not ours.
        self.is_open() && connection.execute_batch("ROLLBACK").is_ok()
    }
}

/// Convert an Intent Value to a rusqlite Value
fn value_to_sqlite(value: &Value) -> Result<rusqlite::types::Value> {
    if value.contains_secret() {
        return Err(IntentError::type_error(
            "SQLite parameters cannot contain Secret values".to_string(),
        ));
    }

    Ok(match value {
        Value::Int(i) => rusqlite::types::Value::Integer(*i),
        Value::Float(f) => rusqlite::types::Value::Real(*f),
        Value::String(s) => rusqlite::types::Value::Text(s.clone()),
        Value::Bool(b) => rusqlite::types::Value::Integer(if *b { 1 } else { 0 }),
        Value::Unit => rusqlite::types::Value::Null,
        Value::EnumValue {
            enum_name, variant, ..
        } if enum_name == "Option" && variant == "None" => rusqlite::types::Value::Null,
        _ => rusqlite::types::Value::Text(format!("{}", value)),
    })
}

/// Convert a SQLite ValueRef to an Intent Value
fn sqlite_to_value(val: ValueRef) -> Value {
    match val {
        ValueRef::Null => Value::none(),
        ValueRef::Integer(i) => Value::Int(i),
        ValueRef::Real(f) => Value::Float(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).to_string()),
        ValueRef::Blob(b) => Value::byte_array(b.to_vec()),
    }
}

/// Connect to a SQLite database
#[cfg(test)]
fn sqlite_connect(path: &str) -> Result<Value> {
    sqlite_connect_with_options(path, None)
}

fn sqlite_connect_with_options(path: &str, options: Option<&Value>) -> Result<Value> {
    let timeout_ms = match options {
        None => None,
        Some(Value::Map(map)) => {
            if map.keys().any(|key| key != "busy_timeout_ms") {
                return Ok(Value::err(Value::String(
                    "connect() options supports only busy_timeout_ms".to_string(),
                )));
            }
            match map.get("busy_timeout_ms") {
                None => None,
                Some(Value::Int(ms)) if (0..=i32::MAX as i64).contains(ms) => Some(*ms as u64),
                _ => {
                    return Ok(Value::err(Value::String(
                        "connect() busy_timeout_ms must be an Int in 0..=2147483647".to_string(),
                    )))
                }
            }
        }
        _ => {
            return Ok(Value::err(Value::String(
                "connect() options must be a map with optional busy_timeout_ms".to_string(),
            )))
        }
    };

    let result = if path == ":memory:" {
        Connection::open_in_memory()
    } else {
        Connection::open(path)
    };

    match result {
        Ok(conn) => {
            // Validate the i32 millisecond bound before rusqlite (which panics on overflow).
            // Apply explicit options before any setup that may contend for a database lock.
            if let Some(ms) = timeout_ms {
                if conn
                    .busy_timeout(std::time::Duration::from_millis(ms))
                    .is_err()
                {
                    return Ok(Value::err(Value::String(
                        "connect() failed to apply busy_timeout_ms; connection was not registered"
                            .to_string(),
                    )));
                }
            }
            // Preserve legacy best-effort setup for omitted options. With an
            // explicit timeout, report lock/setup failures instead of publishing
            // a handle whose setup was interrupted by that requested budget.
            for (sql, error) in [
                ("PRAGMA journal_mode=WAL;", "connect() WAL setup failed; release conflicting locks or retry with a suitable busy_timeout_ms"),
                ("PRAGMA foreign_keys=ON;", "connect() foreign-key setup failed; connection was not registered"),
            ] {
                if conn.execute_batch(sql).is_err() && timeout_ms.is_some() {
                    return Ok(Value::err(Value::String(error.to_string())));
                }
            }

            let id = CONNECTION_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let wrapped = TrackedConnection::share(conn);

            if let Ok(mut registry) = CONNECTION_REGISTRY.lock() {
                registry.insert(id, wrapped);
            }

            let mut handle = HashMap::new();
            handle.insert("_sqlite_connection_id".to_string(), Value::Int(id as i64));
            handle.insert("connected".to_string(), Value::Bool(true));

            Ok(Value::ok(Value::Map(handle)))
        }
        Err(e) => Ok(Value::err(Value::String(format!(
            "Connection failed: {}",
            e
        )))),
    }
}

/// Get a connection from the registry by handle
fn get_connection(conn: &Value) -> Result<SharedConnection> {
    match conn {
        Value::Map(map) => {
            if let Some(Value::Int(id)) = map.get("_sqlite_connection_id") {
                if let Ok(registry) = CONNECTION_REGISTRY.lock() {
                    if let Some(client) = registry.get(&(*id as u64)) {
                        return Ok(Arc::clone(client));
                    }
                }
                Err(IntentError::runtime_error(
                    "Invalid or closed SQLite connection".to_string(),
                ))
            } else {
                Err(IntentError::type_error(
                    "Expected a SQLite connection handle".to_string(),
                ))
            }
        }
        _ => Err(IntentError::type_error(
            "Expected a SQLite connection handle".to_string(),
        )),
    }
}

/// Execute a SELECT query and return all rows
fn sqlite_query<'a>(
    conn: &Value,
    sql: &str,
    params: impl IntoIterator<Item = &'a Value>,
) -> Result<Value> {
    let conn_arc = get_connection(conn)?;
    let conn_guard = lock(&conn_arc)?;

    let params = match query_params(params) {
        Ok(params) => params,
        Err(problem) => return Ok(Value::err(Value::String(problem))),
    };
    let sqlite_params: Vec<rusqlite::types::Value> = params
        .into_iter()
        .map(value_to_sqlite)
        .collect::<Result<_>>()?;

    let mut stmt = conn_guard
        .prepare(sql)
        .map_err(|e| IntentError::runtime_error(format!("Query preparation failed: {}", e)))?;

    let column_count = stmt.column_count();
    let column_names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();

    let rows_result = stmt.query_map(rusqlite::params_from_iter(sqlite_params.iter()), |row| {
        let mut map = HashMap::new();
        for (idx, name) in column_names.iter().enumerate().take(column_count) {
            let value = sqlite_to_value(row.get_ref(idx)?);
            map.insert(name.clone(), value);
        }
        Ok(Value::Map(map))
    });

    match rows_result {
        Ok(rows) => {
            let mut result = Vec::new();
            for row in rows {
                match row {
                    Ok(v) => result.push(v),
                    Err(e) => return Ok(Value::err(Value::String(format!("Row error: {}", e)))),
                }
            }
            Ok(Value::ok(Value::array(result)))
        }
        Err(e) => Ok(Value::err(Value::String(format!("Query failed: {}", e)))),
    }
}

/// Execute a SELECT query and return a single row (or Unit if no match)
fn sqlite_query_one<'a>(
    conn: &Value,
    sql: &str,
    params: impl IntoIterator<Item = &'a Value>,
) -> Result<Value> {
    let conn_arc = get_connection(conn)?;
    let conn_guard = lock(&conn_arc)?;

    let params = match query_params(params) {
        Ok(params) => params,
        Err(problem) => return Ok(Value::err(Value::String(problem))),
    };
    let sqlite_params: Vec<rusqlite::types::Value> = params
        .into_iter()
        .map(value_to_sqlite)
        .collect::<Result<_>>()?;

    let mut stmt = conn_guard
        .prepare(sql)
        .map_err(|e| IntentError::runtime_error(format!("Query preparation failed: {}", e)))?;

    let column_count = stmt.column_count();
    let column_names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();

    match stmt.query_row(rusqlite::params_from_iter(sqlite_params.iter()), |row| {
        let mut map = HashMap::new();
        for (idx, name) in column_names.iter().enumerate().take(column_count) {
            let value = sqlite_to_value(row.get_ref(idx)?);
            map.insert(name.clone(), value);
        }
        Ok(Value::Map(map))
    }) {
        Ok(row) => Ok(Value::ok(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Value::ok(Value::none())),
        Err(e) => Ok(Value::err(Value::String(format!("Query failed: {}", e)))),
    }
}

/// Execute a statement (INSERT/UPDATE/DELETE) and return affected row count
fn sqlite_execute<'a>(
    conn: &Value,
    sql: &str,
    params: impl IntoIterator<Item = &'a Value>,
) -> Result<Value> {
    let conn_arc = get_connection(conn)?;
    let conn_guard = lock(&conn_arc)?;

    let params = match query_params(params) {
        Ok(params) => params,
        Err(problem) => return Ok(Value::err(Value::String(problem))),
    };
    let sqlite_params: Vec<rusqlite::types::Value> = params
        .into_iter()
        .map(value_to_sqlite)
        .collect::<Result<_>>()?;

    match conn_guard.execute(sql, rusqlite::params_from_iter(sqlite_params.iter())) {
        Ok(count) => Ok(Value::ok(Value::Int(count as i64))),
        Err(e) => Ok(Value::err(Value::String(format!("Execute failed: {}", e)))),
    }
}

/// Close a database connection
fn sqlite_close(conn: &Value) -> Result<Value> {
    match conn {
        Value::Map(map) => {
            if let Some(Value::Int(id)) = map.get("_sqlite_connection_id") {
                if let Ok(mut registry) = CONNECTION_REGISTRY.lock() {
                    registry.remove(&(*id as u64));
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
        _ => Err(IntentError::type_error(
            "Expected a SQLite connection handle".to_string(),
        )),
    }
}

/// Begin a transaction
#[cfg(test)]
fn sqlite_begin(conn: &Value) -> Result<Value> {
    sqlite_begin_with_options(conn, None)
}

fn sqlite_begin_with_options(conn: &Value, options: Option<&Value>) -> Result<Value> {
    let begin_sql = match options {
        None => "BEGIN DEFERRED",
        Some(Value::Map(map)) => {
            if map.keys().any(|key| key != "mode") {
                return Ok(Value::err(Value::String(
                    "begin() options supports only mode".to_string(),
                )));
            }
            match map.get("mode") {
                None => "BEGIN DEFERRED",
                Some(Value::String(mode)) if mode == "deferred" => "BEGIN DEFERRED",
                Some(Value::String(mode)) if mode == "immediate" => "BEGIN IMMEDIATE",
                Some(Value::String(mode)) if mode == "exclusive" => "BEGIN EXCLUSIVE",
                _ => {
                    return Ok(Value::err(Value::String(
                        "begin() mode must be a String: deferred, immediate, or exclusive"
                            .to_string(),
                    )))
                }
            }
        }
        _ => {
            return Ok(Value::err(Value::String(
                "begin() options must be a map with optional mode".to_string(),
            )))
        }
    };

    let conn_arc = get_connection(conn)?;
    let conn_guard = lock(&conn_arc)?;

    match conn_guard.execute_batch(begin_sql) {
        Ok(_) => Ok(Value::ok(conn.clone())),
        Err(e) => Ok(Value::err(Value::String(format!("BEGIN failed: {}", e)))),
    }
}

/// Commit a transaction
fn sqlite_commit(conn: &Value) -> Result<Value> {
    let conn_arc = get_connection(conn)?;
    let conn_guard = lock(&conn_arc)?;

    match conn_guard.execute_batch("COMMIT") {
        Ok(_) => Ok(Value::Bool(true)),
        Err(e) => Ok(Value::err(Value::String(format!("COMMIT failed: {}", e)))),
    }
}

/// Rollback a transaction
fn sqlite_rollback(conn: &Value) -> Result<Value> {
    let conn_arc = get_connection(conn)?;
    let conn_guard = lock(&conn_arc)?;

    match conn_guard.execute_batch("ROLLBACK") {
        Ok(_) => Ok(Value::Bool(true)),
        Err(e) => Ok(Value::err(Value::String(format!("ROLLBACK failed: {}", e)))),
    }
}

/// Initialize the std/db/sqlite module
pub fn init() -> HashMap<String, Value> {
    let mut module = HashMap::new();

    // @ntnt connect
    // @module std/db/sqlite
    // @module_description SQLite database operations
    // @signature connect(path: String, options?: Map) -> Result<Connection, String>
    // Open a connection to a SQLite database.
    //
    // Opens a file-based or in-memory SQLite database. Attempts WAL journal mode
    // where supported (in-memory databases remain in memory journal mode) and
    // enables foreign key enforcement. Legacy calls without busy_timeout_ms keep
    // best-effort setup; explicit timeout calls return setup errors before
    // registering a connection. Returns a handle for query/execute/transactions.
    // Optional busy_timeout_ms sets the connection's lock-wait timeout before
    // database setup. It must be an Int in 0..=2147483647; 0 disables waiting.
    // Omitting options or passing map {} preserves the driver's default timeout
    // (5000 ms). Invalid options return Result::Err before opening the database.
    // Failure to apply a requested timeout or complete WAL/foreign-key setup
    // under that explicit timeout returns Result::Err, not a connection.
    // @param path File path to the database, or ":memory:" for an in-memory database
    // @param options Optional map with busy_timeout_ms: Int (0..=2147483647); no other keys are accepted
    // @returns Result containing a connection handle map on success, or an error string on failure
    // @see_also close, query, execute
    // @since v0.2.0
    // @tags #database
    // @example connect(":memory:") => Result::Ok(connection) ~ "Open in-memory database"
    // @example connect("app.db") => Result::Ok(connection) ~ "Open file-based database"
    // @example connect("app.db", map { busy_timeout_ms: 5000 }) => Result::Ok(connection) ~ "Set the lock-wait timeout"
    // @gotcha A busy timeout is not a guarantee that every lock conflict will wait; SQLite may return busy immediately to avoid deadlock
    // @error Result::Err ~ "connect() busy_timeout_ms must be an Int in 0..=2147483647" fix: "Use an integer millisecond timeout within the supported range"
    // @error Result::Err ~ "connect() options supports only busy_timeout_ms" fix: "Remove unknown option keys"
    // @error Result::Err ~ "connect() options must be a map with optional busy_timeout_ms" fix: "Omit options or pass map { busy_timeout_ms: 5000 }"
    // @error TypeError ~ "connect() requires a database path string" fix: "Pass a String path argument"
    module.insert(
        "connect".to_string(),
        Value::NativeFunction {
            name: "connect".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: |args| match &args[0] {
                Value::String(path) => sqlite_connect_with_options(path, args.get(1)),
                _ => Err(IntentError::type_error(
                    "connect() requires a database path string".to_string(),
                )),
            },
        },
    );

    // @ntnt query
    // @module std/db/sqlite
    // @signature query(conn: Connection, sql: String, params: Array) -> Result<Array<Map>, String>
    // Execute a SELECT query and return all matching rows.
    //
    // Runs a parameterized SQL query against the database and returns all
    // result rows as an array of maps. Each map represents a row with column
    // names as keys. Use positional `?` placeholders for parameterized queries
    // to prevent SQL injection.
    // @param conn A connection handle obtained from connect()
    // @param sql SQL query string with optional `?` placeholders
    // @param params Array of parameter values to bind, or unit for no parameters
    // @returns Result containing an Array of row Maps on success, or an error string on failure
    // @see_also query_one, execute, connect
    // @since v0.2.0
    // @tags #database
    // @example query(db, "SELECT * FROM users", []) => Result::Ok([...]) ~ "Fetch all rows"
    // @example query(db, "SELECT * FROM users WHERE id = ?", [1]) => Result::Ok([...]) ~ "Parameterized query"
    // @gotcha SQL NULL column values are returned as None, not Unit
    // @error TypeError ~ "query() requires (connection, sql_string, params_array)" fix: "Pass (connection, sql_string, params_array)"
    // @error RuntimeError ~ "Query preparation failed: ..." fix: "Check SQL syntax and table/column names"
    // @error RuntimeError ~ "Failed to lock connection: ..." fix: "Ensure connection is not used concurrently in conflicting ways"
    module.insert(
        "query".to_string(),
        Value::NativeFunction {
            name: "query".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| match (&args[0], &args[1], &args[2]) {
                (conn, Value::String(sql), Value::Array(params)) => sqlite_query(conn, sql, params),
                (conn, Value::String(sql), Value::Unit) => sqlite_query(conn, sql, &[]),
                _ => Err(IntentError::type_error(
                    "query() requires (connection, sql_string, params_array)".to_string(),
                )),
            },
        },
    );

    // @ntnt query_one
    // @module std/db/sqlite
    // @signature query_one(conn: Connection, sql: String, params: Array) -> Result<Map | None, String>
    // Execute a SELECT query and return a single row.
    //
    // Runs a parameterized SQL query expecting at most one result row.
    // Returns the row as a map if found, or None if no rows match.
    // Useful for lookups by primary key or unique constraint.
    // @param conn A connection handle obtained from connect()
    // @param sql SQL query string with optional `?` placeholders
    // @param params Array of parameter values to bind, or unit for no parameters
    // @returns Result containing a row Map if found, None if no match, or an error string on failure
    // @see_also query, execute, connect
    // @since v0.2.0
    // @tags #database
    // @example query_one(db, "SELECT * FROM users WHERE id = ?", [1]) => Result::Ok({...}) ~ "Fetch single row"
    // @example query_one(db, "SELECT * FROM users WHERE id = ?", [999]) => Result::Ok(None) ~ "No matching row"
    // @gotcha SQL NULL column values are returned as None, not Unit
    // @gotcha After `otherwise`, the value is a Map (row found) or None (no match). Use `is_none(user)` or `user == None` to check for no match — both work.
    // @error TypeError ~ "query_one() requires (connection, sql_string, params_array)" fix: "Pass (connection, sql_string, params_array)"
    // @error RuntimeError ~ "Query preparation failed: ..." fix: "Check SQL syntax and table/column names"
    // @error RuntimeError ~ "Failed to lock connection: ..." fix: "Ensure connection is not used concurrently in conflicting ways"
    module.insert(
        "query_one".to_string(),
        Value::NativeFunction {
            name: "query_one".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| match (&args[0], &args[1], &args[2]) {
                (conn, Value::String(sql), Value::Array(params)) => {
                    sqlite_query_one(conn, sql, params)
                }
                (conn, Value::String(sql), Value::Unit) => sqlite_query_one(conn, sql, &[]),
                _ => Err(IntentError::type_error(
                    "query_one() requires (connection, sql_string, params_array)".to_string(),
                )),
            },
        },
    );

    // @ntnt execute
    // @module std/db/sqlite
    // @signature execute(conn: Connection, sql: String, params: Array) -> Result<Int, String>
    // Execute a SQL statement and return the number of affected rows.
    //
    // Runs a parameterized INSERT, UPDATE, DELETE, or DDL statement against the
    // database. Returns the count of rows affected by the operation. Use
    // positional `?` placeholders for parameterized statements to prevent
    // SQL injection.
    // @param conn A connection handle obtained from connect()
    // @param sql SQL statement string with optional `?` placeholders
    // @param params Array of parameter values to bind, or unit for no parameters
    // @returns Result containing the number of affected rows (Int) on success, or an error string on failure
    // @see_also query, query_one, connect
    // @since v0.2.0
    // @tags #database
    // @example execute(db, "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)", []) => Result::Ok(0) ~ "Create table"
    // @example execute(db, "INSERT INTO users (name) VALUES (?)", ["Alice"]) => Result::Ok(1) ~ "Insert row"
    // @error TypeError ~ "execute() requires (connection, sql_string, params_array)" fix: "Pass (connection, sql_string, params_array)"
    // @error RuntimeError ~ "Execute failed: ..." fix: "Check SQL syntax, table/column names, and constraint violations"
    // @error RuntimeError ~ "Failed to lock connection: ..." fix: "Ensure connection is not used concurrently in conflicting ways"
    module.insert(
        "execute".to_string(),
        Value::NativeFunction {
            name: "execute".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| match (&args[0], &args[1], &args[2]) {
                (conn, Value::String(sql), Value::Array(params)) => {
                    sqlite_execute(conn, sql, params)
                }
                (conn, Value::String(sql), Value::Unit) => sqlite_execute(conn, sql, &[]),
                _ => Err(IntentError::type_error(
                    "execute() requires (connection, sql_string, params_array)".to_string(),
                )),
            },
        },
    );

    // @ntnt close
    // @module std/db/sqlite
    // @signature close(conn: Connection) -> Bool
    // Close a SQLite database connection.
    //
    // Removes the connection from the internal registry and releases
    // the underlying SQLite resources. Returns true if the connection
    // was found and closed, false otherwise. After closing, any further
    // operations on the connection handle will fail.
    // @param conn A connection handle obtained from connect()
    // @returns true if the connection was successfully closed, false otherwise
    // @see_also connect
    // @since v0.2.0
    // @tags #database
    // @example close(db) => true ~ "Close an open connection"
    // @error TypeError ~ "Expected a SQLite connection handle" fix: "Pass a valid connection handle from connect()"
    module.insert(
        "close".to_string(),
        Value::NativeFunction {
            name: "close".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| sqlite_close(&args[0]),
        },
    );

    // @ntnt begin
    // @module std/db/sqlite
    // @signature begin(conn: Connection, options?: Map) -> Result<Connection, String>
    // Begin a database transaction.
    //
    // Starts a new SQLite transaction on the given connection. All subsequent
    // execute and query calls on this connection will be part of the transaction
    // until commit() or rollback() is called. Returns the same connection handle
    // wrapped in a Result for chaining. If a request, task, job or WebSocket
    // callback opens a transaction and ends without finishing it, it is rolled back.
    // Omitting options or passing map {} starts a deferred transaction, as does
    // mode: "deferred". Use mode: "immediate" to reserve the writer at BEGIN,
    // before any read-modify-write work; competing writers may return Result::Err
    // after the connection's busy timeout. Mode "exclusive" also blocks readers
    // outside WAL mode; in WAL mode it has the same locking behavior as immediate.
    // Modes are exact lowercase strings. Invalid options return Result::Err
    // without starting a transaction. Nested transactions remain unsupported.
    // @param conn A connection handle obtained from connect()
    // @param options Optional map with mode: "deferred", "immediate", or "exclusive"; no other keys are accepted
    // @returns Result containing the connection handle on success, or an error string on failure
    // @see_also commit, rollback
    // @since v0.2.0
    // @tags #database
    // @example begin(db) => Result::Ok(db) ~ "Start a transaction"
    // @example begin(db, map { mode: "immediate" }) => Result::Ok(db) ~ "Reserve the writer before read-modify-write work"
    // @error Result::Err ~ "begin() mode must be a String: deferred, immediate, or exclusive" fix: "Pass one of the exact lowercase mode strings"
    // @error Result::Err ~ "begin() options supports only mode" fix: "Remove unknown option keys"
    // @error Result::Err ~ "begin() options must be a map with optional mode" fix: "Omit options or pass map { mode: \"immediate\" }"
    // @error Result::Err ~ "BEGIN failed: ..." fix: "Ensure no transaction is already active; handle writer contention or configure busy_timeout_ms at connect()"
    // @error RuntimeError ~ "Invalid or closed SQLite connection" fix: "Use an open connection handle from connect()"
    // @error RuntimeError ~ "Failed to lock connection: ..." fix: "Ensure connection is not used concurrently in conflicting ways"
    module.insert(
        "begin".to_string(),
        Value::NativeFunction {
            name: "begin".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: |args| sqlite_begin_with_options(&args[0], args.get(1)),
        },
    );

    // @ntnt commit
    // @module std/db/sqlite
    // @signature commit(conn: Connection) -> Result<Bool, String>
    // Commit the current transaction.
    //
    // Commits all changes made since the last begin() call, making them
    // permanent in the database. Returns true on success. If no transaction
    // is active, SQLite will return an error.
    // @param conn A connection handle with an active transaction
    // @returns true on success, or a Result::Err with an error string on failure
    // @see_also begin, rollback
    // @since v0.2.0
    // @tags #database
    // @example commit(db) => true ~ "Commit the active transaction"
    // @error RuntimeError ~ "COMMIT failed: ..." fix: "Ensure a transaction was started with begin() before committing"
    // @error RuntimeError ~ "Invalid or closed SQLite connection" fix: "Use an open connection handle from connect()"
    // @error RuntimeError ~ "Failed to lock connection: ..." fix: "Ensure connection is not used concurrently in conflicting ways"
    module.insert(
        "commit".to_string(),
        Value::NativeFunction {
            name: "commit".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| sqlite_commit(&args[0]),
        },
    );

    // @ntnt rollback
    // @module std/db/sqlite
    // @signature rollback(conn: Connection) -> Result<Bool, String>
    // Roll back the current transaction.
    //
    // Discards all changes made since the last begin() call, reverting
    // the database to the state before the transaction started. Returns
    // true on success. Typically used in error-handling paths to undo
    // partial changes.
    // @param conn A connection handle with an active transaction
    // @returns true on success, or a Result::Err with an error string on failure
    // @see_also begin, commit
    // @since v0.2.0
    // @tags #database
    // @example rollback(db) => true ~ "Roll back the active transaction"
    // @error RuntimeError ~ "ROLLBACK failed: ..." fix: "Ensure a transaction was started with begin() before rolling back"
    // @error RuntimeError ~ "Invalid or closed SQLite connection" fix: "Use an open connection handle from connect()"
    // @error RuntimeError ~ "Failed to lock connection: ..." fix: "Ensure connection is not used concurrently in conflicting ways"
    module.insert(
        "rollback".to_string(),
        Value::NativeFunction {
            name: "rollback".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| sqlite_rollback(&args[0]),
        },
    );

    module
}

#[cfg(test)]
mod options_tests;

#[cfg(test)]
mod tests {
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

    #[test]
    fn test_in_memory_connect() {
        let result = sqlite_connect(":memory:");
        assert!(result.is_ok());
        let value = result.unwrap();
        match &value {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match &values[0] {
                    Value::Map(map) => {
                        assert!(map.contains_key("_sqlite_connection_id"));
                        match map.get("connected") {
                            Some(Value::Bool(true)) => {}
                            _ => panic!("Expected connected=true"),
                        }
                    }
                    _ => panic!("Expected Map in Ok variant"),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        // Clean up
        if let Value::EnumValue { values, .. } = value {
            sqlite_close(&values[0]).unwrap();
        }
    }

    #[test]
    fn test_create_table_and_insert() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        // Create table
        let create_result = sqlite_execute(
            &conn,
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT, score REAL)",
            &[],
        );
        assert!(create_result.is_ok());

        // Insert a row
        let insert_result = sqlite_execute(
            &conn,
            "INSERT INTO test (name, score) VALUES (?, ?)",
            &[Value::String("Alice".to_string()), Value::Float(95.5)],
        );
        match insert_result.unwrap() {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match &values[0] {
                    Value::Int(1) => {}
                    other => panic!("Expected Int(1), got {:?}", other),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        sqlite_close(&conn).unwrap();
    }

    #[test]
    fn test_query_returns_rows() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        sqlite_execute(
            &conn,
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .unwrap();

        sqlite_execute(
            &conn,
            "INSERT INTO test (name) VALUES (?)",
            &[Value::String("Alice".to_string())],
        )
        .unwrap();

        sqlite_execute(
            &conn,
            "INSERT INTO test (name) VALUES (?)",
            &[Value::String("Bob".to_string())],
        )
        .unwrap();

        let result = sqlite_query(&conn, "SELECT * FROM test ORDER BY id", &[]).unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match &values[0] {
                    Value::Array(rows) => {
                        assert_eq!(rows.len(), 2);
                        // Check first row
                        match &rows[0] {
                            Value::Map(map) => {
                                match map.get("name") {
                                    Some(Value::String(s)) => assert_eq!(s, "Alice"),
                                    other => panic!("Expected name=Alice, got {:?}", other),
                                }
                                match map.get("id") {
                                    Some(Value::Int(1)) => {}
                                    other => panic!("Expected id=1, got {:?}", other),
                                }
                            }
                            _ => panic!("Expected Map row"),
                        }
                    }
                    _ => panic!("Expected Array"),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        sqlite_close(&conn).unwrap();
    }

    #[test]
    fn test_query_one() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        sqlite_execute(
            &conn,
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .unwrap();

        sqlite_execute(
            &conn,
            "INSERT INTO test (name) VALUES (?)",
            &[Value::String("Alice".to_string())],
        )
        .unwrap();

        // Query existing row
        let result =
            sqlite_query_one(&conn, "SELECT * FROM test WHERE id = ?", &[Value::Int(1)]).unwrap();
        match &result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match &values[0] {
                    Value::Map(map) => match map.get("name") {
                        Some(Value::String(s)) => assert_eq!(s, "Alice"),
                        other => panic!("Expected name=Alice, got {:?}", other),
                    },
                    _ => panic!("Expected Map"),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        // Query non-existing row returns None
        let result =
            sqlite_query_one(&conn, "SELECT * FROM test WHERE id = ?", &[Value::Int(999)]).unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match &values[0] {
                    Value::EnumValue {
                        enum_name, variant, ..
                    } if enum_name == "Option" && variant == "None" => {}
                    other => panic!("Expected None, got {:?}", other),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        sqlite_close(&conn).unwrap();
    }

    #[test]
    fn test_parameterized_query() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        sqlite_execute(
            &conn,
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT, active INTEGER)",
            &[],
        )
        .unwrap();

        sqlite_execute(
            &conn,
            "INSERT INTO test (name, active) VALUES (?, ?)",
            &[Value::String("Alice".to_string()), Value::Bool(true)],
        )
        .unwrap();

        sqlite_execute(
            &conn,
            "INSERT INTO test (name, active) VALUES (?, ?)",
            &[Value::String("Bob".to_string()), Value::Bool(false)],
        )
        .unwrap();

        // Query with parameter
        let result = sqlite_query(
            &conn,
            "SELECT * FROM test WHERE active = ?",
            &[Value::Bool(true)],
        )
        .unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match &values[0] {
                    Value::Array(rows) => assert_eq!(rows.len(), 1),
                    _ => panic!("Expected Array"),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        sqlite_close(&conn).unwrap();
    }

    #[test]
    fn test_transaction() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        sqlite_execute(
            &conn,
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .unwrap();

        // Begin transaction
        let tx_result = sqlite_begin(&conn).unwrap();
        match &tx_result {
            Value::EnumValue { variant, .. } => assert_eq!(variant, "Ok"),
            _ => panic!("Expected EnumValue"),
        }

        // Insert within transaction
        sqlite_execute(
            &conn,
            "INSERT INTO test (name) VALUES (?)",
            &[Value::String("Alice".to_string())],
        )
        .unwrap();

        // Rollback
        let rollback_result = sqlite_rollback(&conn).unwrap();
        match rollback_result {
            Value::Bool(true) => {}
            other => panic!("Expected Bool(true), got {:?}", other),
        }

        // Verify row was rolled back
        let result = sqlite_query(&conn, "SELECT * FROM test", &[]).unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant.as_str(), "Ok");
                match &values[0] {
                    Value::Array(rows) => {
                        assert_eq!(rows.len(), 0, "Rollback should remove inserted row")
                    }
                    _ => panic!("Expected Array"),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        // Now test commit
        sqlite_begin(&conn).unwrap();
        sqlite_execute(
            &conn,
            "INSERT INTO test (name) VALUES (?)",
            &[Value::String("Bob".to_string())],
        )
        .unwrap();
        sqlite_commit(&conn).unwrap();

        // Verify row persists
        let result = sqlite_query(&conn, "SELECT * FROM test", &[]).unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant.as_str(), "Ok");
                match &values[0] {
                    Value::Array(rows) => assert_eq!(rows.len(), 1, "Committed row should persist"),
                    _ => panic!("Expected Array"),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        sqlite_close(&conn).unwrap();
    }

    #[test]
    fn test_null_handling() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        sqlite_execute(
            &conn,
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .unwrap();

        // Insert with NULL (using None)
        sqlite_execute(
            &conn,
            "INSERT INTO test (name) VALUES (?)",
            &[Value::none()],
        )
        .unwrap();

        let result = sqlite_query(&conn, "SELECT * FROM test", &[]).unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match &values[0] {
                    Value::Array(rows) => match &rows[0] {
                        Value::Map(map) => match map.get("name") {
                            Some(Value::EnumValue {
                                enum_name, variant, ..
                            }) if enum_name == "Option" && variant == "None" => {}
                            other => panic!("Expected name=None, got {:?}", other),
                        },
                        _ => panic!("Expected Map"),
                    },
                    _ => panic!("Expected Array"),
                }
            }
            _ => panic!("Expected EnumValue"),
        }

        sqlite_close(&conn).unwrap();
    }

    #[test]
    fn test_close_connection() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        let result = sqlite_close(&conn).unwrap();
        match result {
            Value::Bool(true) => {}
            other => panic!("Expected Bool(true), got {:?}", other),
        }

        // Using closed connection should fail
        let query_result = sqlite_query(&conn, "SELECT 1", &[]);
        assert!(query_result.is_err());
    }

    #[test]
    fn test_value_to_sqlite_conversion() {
        match value_to_sqlite(&Value::Int(42)).expect("integer parameter") {
            rusqlite::types::Value::Integer(v) => assert_eq!(v, 42),
            _ => panic!("Expected Integer"),
        }
        match value_to_sqlite(&Value::Float(12.34)).expect("float parameter") {
            rusqlite::types::Value::Real(v) => assert!((v - 12.34).abs() < f64::EPSILON),
            _ => panic!("Expected Real"),
        }
        match value_to_sqlite(&Value::String("hello".to_string())).expect("string parameter") {
            rusqlite::types::Value::Text(v) => assert_eq!(v, "hello"),
            _ => panic!("Expected Text"),
        }
        match value_to_sqlite(&Value::Bool(true)).expect("boolean parameter") {
            rusqlite::types::Value::Integer(v) => assert_eq!(v, 1),
            _ => panic!("Expected Integer for true"),
        }
        match value_to_sqlite(&Value::Bool(false)).expect("boolean parameter") {
            rusqlite::types::Value::Integer(v) => assert_eq!(v, 0),
            _ => panic!("Expected Integer for false"),
        }
        match value_to_sqlite(&Value::Unit).expect("unit parameter") {
            rusqlite::types::Value::Null => {}
            _ => panic!("Expected Null for Unit"),
        }
        match value_to_sqlite(&Value::none()).expect("none parameter") {
            rusqlite::types::Value::Null => {}
            _ => panic!("Expected Null for None"),
        }
    }

    #[test]
    fn secret_values_are_rejected_from_sqlite_parameters() {
        let canary = "sqlite-secret-canary";
        let value = Value::Map(HashMap::from([(
            "token".to_string(),
            Value::Secret(
                crate::interpreter::SecretValue::new("SQLITE_SECRET", canary)
                    .expect("valid secret"),
            ),
        )]));

        let error = value_to_sqlite(&value).expect_err("SQLite must reject secrets");
        assert!(!error.to_string().contains(canary));
    }

    #[test]
    fn test_error_on_invalid_sql() {
        let conn = match sqlite_connect(":memory:").unwrap() {
            Value::EnumValue { values, .. } => values.into_iter().next().unwrap(),
            _ => panic!("Expected EnumValue"),
        };

        let result = sqlite_execute(&conn, "INVALID SQL", &[]).unwrap();
        match result {
            Value::EnumValue { variant, .. } => assert_eq!(variant, "Err"),
            _ => panic!("Expected EnumValue"),
        }

        sqlite_close(&conn).unwrap();
    }
}
