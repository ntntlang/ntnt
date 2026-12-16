use super::*;

mod postgres_schema;

pub(super) fn initialize_session_store(config: &AuthConfig) -> std::result::Result<(), String> {
    match &config.session_store {
        SessionStore::Sqlite(path) => init_sqlite_sessions(path),
        SessionStore::Postgres(url) => init_postgres_sessions(url, config.return_to_requested_url),
        SessionStore::Redis(url) => init_redis_sessions(url),
        SessionStore::Memory => Ok(()),
    }
}

pub fn parse_auth_session_store(value: &str) -> std::result::Result<SessionStore, String> {
    if value == "memory" || value.is_empty() {
        return Ok(SessionStore::Memory);
    }
    if value.starts_with("sqlite:") {
        let path = value.strip_prefix("sqlite:").unwrap_or("./sessions.db");
        let path = if path.is_empty() {
            "./sessions.db"
        } else {
            path
        };
        return Ok(SessionStore::Sqlite(path.to_string()));
    }
    if value.starts_with("postgres://") || value.starts_with("postgresql://") {
        return Ok(SessionStore::Postgres(value.to_string()));
    }
    if crate::stdlib::redis_tls::is_redis_url(value) {
        return Ok(SessionStore::Redis(value.to_string()));
    }

    Err("session_store must be one of: memory, sqlite:PATH, postgres://..., postgresql://..., redis://..., rediss://..., valkey://..., valkeys://...".to_string())
}

pub fn ensure_auth_session_store(config: &AuthConfig) -> std::result::Result<(), String> {
    initialize_session_store(config)
}

pub(crate) const AUTH_OPTIONS: &[&str] = &[
    "session_secret",
    "session_ttl",
    "refresh_ttl",
    "sliding_sessions",
    "refresh_throttle",
    "max_session_ttl",
    "success_url",
    "after_login",
    "failure_url",
    "after_failure",
    "logout_url",
    "after_logout",
    "route_prefix",
    "login_page",
    "login_page_title",
    "login_page_logo_url",
    "login_page_heading",
    "login_page_copy",
    "cookie_name",
    "cookie_secure",
    "cookie_same_site",
    "cookie_http_only",
    "session_store",
    "store_tokens",
    "health_endpoint",
    "protected_paths",
    "return_to_requested_url",
];

pub(crate) fn auth_option_suggestion(key: &str) -> Option<String> {
    AUTH_OPTIONS
        .iter()
        .map(|candidate| {
            (
                *candidate,
                crate::error::levenshtein_distance(key, candidate),
            )
        })
        .filter(|(_, distance)| *distance <= 4)
        .min_by_key(|(_, distance)| *distance)
        .map(|(candidate, _)| candidate.to_string())
}

/// Initialize auth with config
pub fn init_auth(config: AuthConfig) {
    let is_prod = std::env::var("NTNT_ENV")
        .map(|v| v == "production" || v == "prod")
        .unwrap_or(false);

    // SECURITY: Require secure session_secret in production
    if is_prod && config.session_secret == DEFAULT_SESSION_SECRET_SENTINEL {
        eprintln!("┌─────────────────────────────────────────────────────────────────┐");
        eprintln!("│ FATAL: Cannot use default session_secret in production!        │");
        eprintln!("│                                                                 │");
        eprintln!("│ Set a secure random secret in enable_auth():                   │");
        eprintln!("│   enable_auth([...], map {{ \"session_secret\": get_env(\"SECRET\") }}) │");
        eprintln!("│                                                                 │");
        eprintln!("│ Generate a secret: openssl rand -base64 32                      │");
        eprintln!("└─────────────────────────────────────────────────────────────────┘");
        crate::stdlib::shutdown_runtimes();
        std::process::exit(1);
    }

    // In dev mode with no explicit secret, use auto-generated random secret
    let config = if !is_prod && config.session_secret == DEFAULT_SESSION_SECRET_SENTINEL {
        eprintln!(
            "[auth] Using auto-generated session secret (sessions won't persist across restarts)"
        );
        eprintln!("       Set session_secret in enable_auth() for production.");
        let mut config = config;
        config.session_secret = dev_session_secret().to_string();
        config
    } else {
        config
    };

    // Log session storage type
    match &config.session_store {
        SessionStore::Memory => {
            eprintln!("[auth] Using in-memory session storage");
            eprintln!("       Sessions will be lost on server restart.");
            if is_prod {
                eprintln!("       WARNING: Running in production without persistent storage!");
            }
            // Start background cleanup task for expired sessions (every 5 minutes)
            let store = SESSION_STORE.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(300));
                if let Ok(mut s) = store.lock() {
                    let now = chrono::Utc::now().timestamp();
                    let removed_sessions = s.cleanup_expired(now);
                    let removed_challenges = s.cleanup_expired_auth_challenges(now);
                    let removed_rate_limits = s.cleanup_expired_rate_limits(now);
                    s.cleanup_expired_oauth_states(now - 600);
                    s.cleanup_expired_exchange_tokens(now);
                    if removed_sessions > 0 {
                        eprintln!("[auth] Cleaned up {} expired session(s)", removed_sessions);
                    }
                    if removed_challenges > 0 {
                        eprintln!(
                            "[auth] Cleaned up {} expired auth challenge(s)",
                            removed_challenges
                        );
                    }
                    if removed_rate_limits > 0 {
                        eprintln!(
                            "[auth] Cleaned up {} expired auth rate-limit counter(s)",
                            removed_rate_limits
                        );
                    }
                }
            });
        }
        SessionStore::Sqlite(path) => {
            eprintln!("[auth] Using SQLite session storage: {}", path);
        }
        SessionStore::Postgres(_url) => {
            eprintln!("[auth] Using PostgreSQL session storage");
            // Don't log connection URL (may contain password)
        }
        SessionStore::Redis(url) => {
            let backend = if crate::stdlib::redis_tls::backend_name(url) == "valkey" {
                "Valkey"
            } else {
                "Redis"
            };
            eprintln!("[auth] Using {} session storage", backend);
            // Don't log connection URL (may contain password)
        }
    }

    let mut auth_config = AUTH_CONFIG.lock().unwrap();
    *auth_config = Some(config.clone());

    super::guards::replace_protected_paths_unless_serving(&config.protected_paths);
}

fn ignore_duplicate_column_sqlite(
    result: rusqlite::Result<usize>,
) -> std::result::Result<(), String> {
    match result {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(err, msg))
            if err.extended_code == rusqlite::ffi::SQLITE_ERROR
                && msg
                    .as_deref()
                    .unwrap_or("")
                    .contains("duplicate column name") =>
        {
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn postgres_schema_error(action: &str, error: &postgres::Error) -> String {
    let detail = error
        .as_db_error()
        .map(|e| format!("{} (SQLSTATE {})", e.message(), e.code().code()))
        .unwrap_or_else(|| error.to_string());
    format!("PostgreSQL auth schema: {action}: {detail}. Bootstrap/migrate with the schema owner, then restart with the runtime DML role")
}

fn ensure_postgres_table(
    client: &mut impl postgres::GenericClient,
    table: &str,
    sql: &str,
) -> std::result::Result<(), String> {
    let exists: bool = client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
        .map_err(|e| postgres_schema_error(table, &e))?
        .get(0);
    if !exists {
        client
            .batch_execute(sql)
            .map_err(|e| postgres_schema_error(table, &e))?;
    }
    Ok(())
}

fn ensure_postgres_column(
    client: &mut impl postgres::GenericClient,
    table: &str,
    column: &str,
    sql: &str,
) -> std::result::Result<(), String> {
    let exists: bool = client.query_one(
        "SELECT EXISTS(SELECT 1 FROM pg_attribute WHERE attrelid = to_regclass($1) AND attname = $2 AND NOT attisdropped)",
        &[&table, &column]
    ).map_err(|e| postgres_schema_error(table, &e))?.get(0);
    if !exists {
        client
            .batch_execute(sql)
            .map_err(|e| postgres_schema_error(&format!("{table}.{column}"), &e))?;
    }
    Ok(())
}

fn ensure_postgres_index(
    client: &mut impl postgres::GenericClient,
    table: &str,
    index: &str,
    sql: &str,
) -> std::result::Result<(), String> {
    let exists: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_class i JOIN pg_class t ON t.oid = to_regclass($1)
          WHERE i.relnamespace = t.relnamespace AND i.relname = $2)",
            &[&table, &index],
        )
        .map_err(|e| postgres_schema_error(index, &e))?
        .get(0);
    if !exists {
        client
            .batch_execute(sql)
            .map_err(|e| postgres_schema_error(index, &e))?;
    }
    Ok(())
}

// Initialize SQLite session storage
fn init_sqlite_sessions(path: &str) -> std::result::Result<(), String> {
    let mut conn =
        rusqlite::Connection::open(path).map_err(|e| format!("Failed to open SQLite: {}", e))?;

    conn.execute("PRAGMA foreign_keys = ON", [])
        .map_err(|e| format!("Failed to enable SQLite foreign key enforcement: {}", e))?;

    // SQLite ignores changes to foreign_keys inside a transaction. Start it
    // only after the pragma, and publish the connection only after commit.
    let setup = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("Failed to begin SQLite auth setup: {e}"))?;
    ensure_sqlite_auth_schema(&setup)?;
    setup
        .commit()
        .map_err(|e| format!("Failed to commit SQLite auth setup: {e}"))?;

    let mut sqlite_conn = SQLITE_CONN.lock().unwrap();
    *sqlite_conn = Some(conn);
    Ok(())
}

fn ensure_sqlite_auth_schema(conn: &rusqlite::Transaction<'_>) -> std::result::Result<(), String> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_sessions (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            email TEXT,
            name TEXT,
            picture TEXT,
            raw_json TEXT NOT NULL,
            data_json TEXT NOT NULL,
            csrf_token TEXT NOT NULL DEFAULT '',
            access_token TEXT,
            refresh_token TEXT,
            token_expires_at INTEGER,
            device_name TEXT,
            user_agent_hash TEXT,
            last_ip_hash TEXT,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        )",
        [],
    )
    .map_err(|e| format!("Failed to create sessions table: {}", e))?;

    ignore_duplicate_column_sqlite(
        conn.execute("ALTER TABLE auth_sessions ADD COLUMN device_name TEXT", []),
    )?;
    ignore_duplicate_column_sqlite(conn.execute(
        "ALTER TABLE auth_sessions ADD COLUMN user_agent_hash TEXT",
        [],
    ))?;
    ignore_duplicate_column_sqlite(
        conn.execute("ALTER TABLE auth_sessions ADD COLUMN last_ip_hash TEXT", []),
    )?;

    // Index for cleanup queries
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_sessions_expires ON auth_sessions(expires_at)",
        [],
    )
    .map_err(|e| format!("Failed to create index: {}", e))?;

    // OAuth state table for CSRF protection
    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_oauth_states (
            state TEXT PRIMARY KEY,
            nonce TEXT,
            pkce_verifier TEXT,
            provider TEXT NOT NULL,
            redirect_url TEXT NOT NULL,
            remember_me INTEGER NOT NULL DEFAULT 0,
            device_name TEXT,
            user_agent_hash TEXT,
            last_ip_hash TEXT,
            created_at INTEGER NOT NULL,
            return_to TEXT
        )",
        [],
    )
    .map_err(|e| format!("Failed to create oauth_states table: {}", e))?;

    ignore_duplicate_column_sqlite(conn.execute(
        "ALTER TABLE auth_oauth_states ADD COLUMN remember_me INTEGER NOT NULL DEFAULT 0",
        [],
    ))?;
    ignore_duplicate_column_sqlite(conn.execute(
        "ALTER TABLE auth_oauth_states ADD COLUMN return_to TEXT",
        [],
    ))?;
    ignore_duplicate_column_sqlite(conn.execute(
        "ALTER TABLE auth_oauth_states ADD COLUMN device_name TEXT",
        [],
    ))?;
    ignore_duplicate_column_sqlite(conn.execute(
        "ALTER TABLE auth_oauth_states ADD COLUMN user_agent_hash TEXT",
        [],
    ))?;
    ignore_duplicate_column_sqlite(conn.execute(
        "ALTER TABLE auth_oauth_states ADD COLUMN last_ip_hash TEXT",
        [],
    ))?;

    // Exchange token table for Safari ITP cookie workaround
    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_exchange_tokens (
            token TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            created_at INTEGER NOT NULL
        )",
        [],
    )
    .map_err(|e| format!("Failed to create exchange_tokens table: {}", e))?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_challenges (
            id TEXT PRIMARY KEY,
            subject_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            kind TEXT NOT NULL,
            csrf_token TEXT NOT NULL DEFAULT '',
            data_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        )",
        [],
    )
    .map_err(|e| format!("Failed to create auth_challenges table: {}", e))?;

    ignore_duplicate_column_sqlite(conn.execute(
        "ALTER TABLE auth_challenges ADD COLUMN csrf_token TEXT NOT NULL DEFAULT ''",
        [],
    ))?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_auth_challenges_expires ON auth_challenges(expires_at)",
        [],
    )
    .map_err(|e| format!("Failed to create auth_challenges index: {}", e))?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_rate_limits (
            scope TEXT NOT NULL,
            key_hash TEXT NOT NULL,
            count INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            PRIMARY KEY(scope, key_hash)
        )",
        [],
    )
    .map_err(|e| format!("Failed to create auth_rate_limits table: {}", e))?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_auth_rate_limits_expires ON auth_rate_limits(expires_at)",
        [],
    )
    .map_err(|e| format!("Failed to create auth_rate_limits index: {}", e))?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_local_identities (
            id TEXT PRIMARY KEY,
            identifier_kind TEXT NOT NULL,
            identifier TEXT NOT NULL,
            identifier_normalized TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            state TEXT NOT NULL,
            metadata_json TEXT NOT NULL,
            UNIQUE(identifier_kind, identifier_normalized)
        )",
        [],
    )
    .map_err(|e| format!("Failed to create auth_local_identities table: {}", e))?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_local_credentials (
            local_user_id TEXT PRIMARY KEY,
            password_hash TEXT NOT NULL,
            password_hash_algorithm TEXT NOT NULL,
            password_hash_params_json TEXT NOT NULL,
            password_changed_at INTEGER NOT NULL,
            must_change_password INTEGER NOT NULL DEFAULT 0,
            FOREIGN KEY(local_user_id) REFERENCES auth_local_identities(id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| format!("Failed to create auth_local_credentials table: {}", e))?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS auth_local_one_time_tokens (
            purpose TEXT NOT NULL CHECK (purpose IN ('password_reset', 'magic_link')),
            selector TEXT PRIMARY KEY,
            local_user_id TEXT NOT NULL,
            token_hash TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            FOREIGN KEY(local_user_id) REFERENCES auth_local_identities(id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| format!("Failed to create auth_local_one_time_tokens table: {}", e))?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_auth_local_one_time_tokens_expires ON auth_local_one_time_tokens(purpose, expires_at)",
        [],
    )
    .map_err(|e| format!("Failed to create auth_local_one_time_tokens index: {}", e))?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_auth_local_one_time_tokens_user_purpose ON auth_local_one_time_tokens(local_user_id, purpose)",
        [],
    )
    .map_err(|e| format!("Failed to create auth_local_one_time_tokens user index: {}", e))?;
    conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_local_one_time_tokens_one_magic_link ON auth_local_one_time_tokens(local_user_id) WHERE purpose = 'magic_link'",
        [],
    )
    .map_err(|e| format!("Failed to create auth_local_one_time_tokens magic-link index: {}", e))?;

    let has_legacy_reset_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'auth_local_password_reset_tokens')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|exists| exists != 0)
        .map_err(|e| format!("Failed to inspect legacy password reset table: {}", e))?;
    if has_legacy_reset_table {
        conn
            .execute(
                "INSERT OR IGNORE INTO auth_local_one_time_tokens
                 (purpose, selector, local_user_id, token_hash, created_at, expires_at)
                 SELECT 'password_reset', selector, local_user_id, token_hash, created_at, expires_at
                 FROM auth_local_password_reset_tokens",
                [],
            )
            .map_err(|e| format!("Failed to migrate legacy password reset tokens: {}", e))?;
        conn.execute("DELETE FROM auth_local_password_reset_tokens", [])
            .map_err(|e| format!("Failed to clear legacy password reset tokens: {}", e))?;
        conn.execute("DROP TABLE auth_local_password_reset_tokens", [])
            .map_err(|e| format!("Failed to drop legacy password reset table: {}", e))?;
    }
    Ok(())
}

/// Longest a PostgreSQL auth initialization waits for any lock.
const AUTH_INIT_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The `lock_timeout` of this initialization in milliseconds:
/// [`AUTH_INIT_LOCK_TIMEOUT`], or in unit tests none (0) on a thread inside
/// `with_unbounded_init_lock_wait`.
fn init_lock_timeout_ms() -> u128 {
    #[cfg(test)]
    if UNBOUNDED_INIT_LOCK_WAIT.with(std::cell::Cell::get) {
        return 0;
    }
    AUTH_INIT_LOCK_TIMEOUT.as_millis()
}

#[cfg(test)]
thread_local! {
    static UNBOUNDED_INIT_LOCK_WAIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with no lock timeout for auth initialization on this thread, so a
/// test that holds the initialization lock itself decides when the wait ends.
#[cfg(test)]
pub(super) fn with_unbounded_init_lock_wait<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            UNBOUNDED_INIT_LOCK_WAIT.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(UNBOUNDED_INIT_LOCK_WAIT.with(|cell| cell.replace(true)));
    f()
}

/// Initialize PostgreSQL session storage. `oauth_return_to` adds and requires
/// `auth_oauth_states.return_to`, which `return_to_requested_url` uses; an app
/// without that option starts on an older store without DDL rights.
fn init_postgres_sessions(url: &str, oauth_return_to: bool) -> std::result::Result<(), String> {
    // Serialize bootstrap/migration, including concurrent legacy-token upgrades.
    // Already-current startup below performs catalog reads only.
    let mut connection =
        auth_postgres_client(url).map_err(|e| format!("Failed to connect to PostgreSQL: {}", e))?;
    let mut client = connection
        .transaction()
        .map_err(|e| postgres_schema_error("begin initialization", &e))?;
    // Bound every lock wait in this transaction (the advisory lock and any
    // later ALTER TABLE): a stalled holder fails startup with an error instead
    // of hanging every process that starts.
    client
        .batch_execute(&format!(
            "SET LOCAL lock_timeout = '{}ms'",
            init_lock_timeout_ms()
        ))
        .map_err(|e| postgres_schema_error("set lock timeout", &e))?;
    client.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('ntnt:auth:local-one-time-token-migration', 0))", &[]
    ).map_err(|e| postgres_schema_error("lock initialization", &e))?;

    ensure_postgres_table(
        &mut client,
        "auth_sessions",
        "CREATE TABLE IF NOT EXISTS auth_sessions (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            email TEXT,
            name TEXT,
            picture TEXT,
            raw_json TEXT NOT NULL,
            data_json TEXT NOT NULL,
            csrf_token TEXT NOT NULL DEFAULT '',
            access_token TEXT,
            refresh_token TEXT,
            token_expires_at BIGINT,
            device_name TEXT,
            user_agent_hash TEXT,
            last_ip_hash TEXT,
            created_at BIGINT NOT NULL,
            expires_at BIGINT NOT NULL
        )",
    )?;

    ensure_postgres_column(
        &mut client,
        "auth_sessions",
        "device_name",
        "ALTER TABLE auth_sessions ADD COLUMN IF NOT EXISTS device_name TEXT",
    )?;
    ensure_postgres_column(
        &mut client,
        "auth_sessions",
        "user_agent_hash",
        "ALTER TABLE auth_sessions ADD COLUMN IF NOT EXISTS user_agent_hash TEXT",
    )?;
    ensure_postgres_column(
        &mut client,
        "auth_sessions",
        "last_ip_hash",
        "ALTER TABLE auth_sessions ADD COLUMN IF NOT EXISTS last_ip_hash TEXT",
    )?;

    // Index for cleanup queries
    ensure_postgres_index(
        &mut client,
        "auth_sessions",
        "idx_sessions_expires",
        "CREATE INDEX IF NOT EXISTS idx_sessions_expires ON auth_sessions(expires_at)",
    )?;

    // OAuth state table for CSRF protection
    ensure_postgres_table(
        &mut client,
        "auth_oauth_states",
        "CREATE TABLE IF NOT EXISTS auth_oauth_states (
            state TEXT PRIMARY KEY,
            nonce TEXT,
            pkce_verifier TEXT,
            provider TEXT NOT NULL,
            redirect_url TEXT NOT NULL,
            remember_me BOOLEAN NOT NULL DEFAULT FALSE,
            device_name TEXT,
            user_agent_hash TEXT,
            last_ip_hash TEXT,
            created_at BIGINT NOT NULL,
            return_to TEXT
        )",
    )?;

    ensure_postgres_column(
        &mut client, "auth_oauth_states", "remember_me",
        "ALTER TABLE auth_oauth_states ADD COLUMN IF NOT EXISTS remember_me BOOLEAN NOT NULL DEFAULT FALSE",
    )?;
    if oauth_return_to {
        ensure_postgres_column(
            &mut client,
            "auth_oauth_states",
            "return_to",
            "ALTER TABLE auth_oauth_states ADD COLUMN IF NOT EXISTS return_to TEXT",
        )?;
    }
    ensure_postgres_column(
        &mut client,
        "auth_oauth_states",
        "device_name",
        "ALTER TABLE auth_oauth_states ADD COLUMN IF NOT EXISTS device_name TEXT",
    )?;
    ensure_postgres_column(
        &mut client,
        "auth_oauth_states",
        "user_agent_hash",
        "ALTER TABLE auth_oauth_states ADD COLUMN IF NOT EXISTS user_agent_hash TEXT",
    )?;
    ensure_postgres_column(
        &mut client,
        "auth_oauth_states",
        "last_ip_hash",
        "ALTER TABLE auth_oauth_states ADD COLUMN IF NOT EXISTS last_ip_hash TEXT",
    )?;

    // Exchange token table for Safari ITP cookie workaround
    ensure_postgres_table(
        &mut client,
        "auth_exchange_tokens",
        "CREATE TABLE IF NOT EXISTS auth_exchange_tokens (
            token TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            created_at BIGINT NOT NULL
        )",
    )?;

    ensure_postgres_table(
        &mut client,
        "auth_challenges",
        "CREATE TABLE IF NOT EXISTS auth_challenges (
            id TEXT PRIMARY KEY,
            subject_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            kind TEXT NOT NULL,
            csrf_token TEXT NOT NULL DEFAULT '',
            data_json TEXT NOT NULL,
            created_at BIGINT NOT NULL,
            expires_at BIGINT NOT NULL
        )",
    )?;

    ensure_postgres_column(
        &mut client,
        "auth_challenges",
        "csrf_token",
        "ALTER TABLE auth_challenges ADD COLUMN IF NOT EXISTS csrf_token TEXT NOT NULL DEFAULT ''",
    )?;

    ensure_postgres_index(
        &mut client,
        "auth_challenges",
        "idx_auth_challenges_expires",
        "CREATE INDEX IF NOT EXISTS idx_auth_challenges_expires ON auth_challenges(expires_at)",
    )?;

    ensure_postgres_table(
        &mut client,
        "auth_rate_limits",
        "CREATE TABLE IF NOT EXISTS auth_rate_limits (
            scope TEXT NOT NULL,
            key_hash TEXT NOT NULL,
            count BIGINT NOT NULL,
            expires_at BIGINT NOT NULL,
            PRIMARY KEY(scope, key_hash)
        )",
    )?;

    ensure_postgres_index(
        &mut client,
        "auth_rate_limits",
        "idx_auth_rate_limits_expires",
        "CREATE INDEX IF NOT EXISTS idx_auth_rate_limits_expires ON auth_rate_limits(expires_at)",
    )?;

    ensure_postgres_table(
        &mut client,
        "auth_local_identities",
        "CREATE TABLE IF NOT EXISTS auth_local_identities (
            id TEXT PRIMARY KEY,
            identifier_kind TEXT NOT NULL,
            identifier TEXT NOT NULL,
            identifier_normalized TEXT NOT NULL,
            created_at BIGINT NOT NULL,
            updated_at BIGINT NOT NULL,
            state TEXT NOT NULL,
            metadata_json TEXT NOT NULL,
            UNIQUE(identifier_kind, identifier_normalized)
        )",
    )?;

    ensure_postgres_table(
        &mut client,
        "auth_local_credentials",
        "CREATE TABLE IF NOT EXISTS auth_local_credentials (
            local_user_id TEXT PRIMARY KEY REFERENCES auth_local_identities(id) ON DELETE CASCADE,
            password_hash TEXT NOT NULL,
            password_hash_algorithm TEXT NOT NULL,
            password_hash_params_json TEXT NOT NULL,
            password_changed_at BIGINT NOT NULL,
            must_change_password BOOLEAN NOT NULL DEFAULT FALSE
        )",
    )?;

    ensure_postgres_table(
        &mut client,
        "auth_local_one_time_tokens",
        "CREATE TABLE IF NOT EXISTS auth_local_one_time_tokens (
            purpose TEXT NOT NULL CHECK (purpose IN ('password_reset', 'magic_link')),
            selector TEXT PRIMARY KEY,
            local_user_id TEXT NOT NULL REFERENCES auth_local_identities(id) ON DELETE CASCADE,
            token_hash TEXT NOT NULL,
            created_at BIGINT NOT NULL,
            expires_at BIGINT NOT NULL
        )",
    )?;

    ensure_postgres_index(&mut client, "auth_local_one_time_tokens", "idx_auth_local_one_time_tokens_expires", "CREATE INDEX IF NOT EXISTS idx_auth_local_one_time_tokens_expires ON auth_local_one_time_tokens(purpose, expires_at)")?;

    ensure_postgres_index(&mut client, "auth_local_one_time_tokens", "idx_auth_local_one_time_tokens_user_purpose", "CREATE INDEX IF NOT EXISTS idx_auth_local_one_time_tokens_user_purpose ON auth_local_one_time_tokens(local_user_id, purpose)")?;

    ensure_postgres_index(&mut client, "auth_local_one_time_tokens", "idx_auth_local_one_time_tokens_one_magic_link", "CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_local_one_time_tokens_one_magic_link ON auth_local_one_time_tokens(local_user_id) WHERE purpose = 'magic_link'")?;

    postgres_schema::validate(&mut client, oauth_return_to)?;

    let has_legacy_reset_table: bool = client
        .query_one(
            "SELECT to_regclass('auth_local_password_reset_tokens') IS NOT NULL",
            &[],
        )
        .map_err(|e| postgres_schema_error("Failed to inspect legacy password reset table", &e))?
        .get(0);
    if has_legacy_reset_table {
        client
            .execute(
                "INSERT INTO auth_local_one_time_tokens
                 (purpose, selector, local_user_id, token_hash, created_at, expires_at)
                 SELECT 'password_reset', selector, local_user_id, token_hash, created_at, expires_at
                 FROM auth_local_password_reset_tokens
                 ON CONFLICT DO NOTHING",
                &[],
            )
            .map_err(|e| postgres_schema_error("Failed to migrate legacy password reset tokens", &e))?;
        client
            .execute("DELETE FROM auth_local_password_reset_tokens", &[])
            .map_err(|e| {
                postgres_schema_error("Failed to clear legacy password reset tokens", &e)
            })?;
        client
            .execute("DROP TABLE auth_local_password_reset_tokens", &[])
            .map_err(|e| postgres_schema_error("Failed to drop legacy password reset table", &e))?;
    }
    client.commit().map_err(|e| {
        postgres_schema_error("Failed to commit local one-time token migration", &e)
    })?;

    // Store URL for later connections
    let mut pg_url = POSTGRES_URL.lock().unwrap();
    *pg_url = Some(url.to_string());
    Ok(())
}

fn purge_legacy_redis_password_reset_keys(
    conn: &mut redis::Connection,
) -> std::result::Result<(), String> {
    for pattern in [
        "ntnt:local_password_reset:*",
        "ntnt:local_password_resets_for_user:*",
    ] {
        let mut cursor = 0_u64;
        loop {
            let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(256)
                .query(conn)
                .map_err(|e| format!("Failed to scan legacy Redis password reset keys: {}", e))?;
            if !keys.is_empty() {
                redis::cmd("DEL")
                    .arg(keys)
                    .query::<usize>(conn)
                    .map_err(|e| {
                        format!("Failed to purge legacy Redis password reset keys: {}", e)
                    })?;
            }
            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }
    }
    Ok(())
}

/// Initialize Redis session storage
fn init_redis_sessions(url: &str) -> std::result::Result<(), String> {
    // valkey:// and valkeys:// become the redis crate's redis:// and rediss://.
    let redis_url = crate::stdlib::redis_tls::normalize(url);

    // Test connection (TLS for rediss://, verified against the host CA store)
    let mut conn = auth_redis_connection(&redis_url)
        .map_err(|e| format!("Failed to connect to Redis: {}", e))?;

    // Test with a PING
    let _: String = redis::cmd("PING")
        .query(&mut conn)
        .map_err(|e| format!("Redis PING failed: {}", e))?;
    purge_legacy_redis_password_reset_keys(&mut conn)?;

    // Store URL for later connections
    let mut redis_url_store = REDIS_URL.lock().unwrap();
    *redis_url_store = Some(redis_url);
    Ok(())
}
