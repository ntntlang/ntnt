//! Session policy layers NTNT bounds below the physical login's limits. Do
//! not mask role/database settings with startup options on operator sessions.
use super::*;

#[derive(Default)]
pub(super) struct NativeLimits {
    statement_ms: u32,
    lock_ms: u32,
    idle_ms: u32,
    disconnect_ms: u32,
}

impl NativeLimits {
    pub(super) async fn configure_login(client: &Client) -> Result<Self> {
        if WorkPolicy::current() == WorkPolicy::Legacy {
            return Ok(Self::default());
        }
        // pg_settings normalizes these integer GUCs to milliseconds. Capture
        // the actual login before setting our shorter metadata limits.
        let row = bounded(client.query_one(r#"
SELECT max(setting::int) FILTER (WHERE name='statement_timeout'),
       max(setting::int) FILTER (WHERE name='lock_timeout'),
       max(setting::int) FILTER (WHERE name='idle_in_transaction_session_timeout'),
       max(setting::int) FILTER (WHERE name='client_connection_check_interval')
FROM pg_catalog.pg_settings
WHERE name IN ('statement_timeout','lock_timeout','idle_in_transaction_session_timeout','client_connection_check_interval')"#, &[])).await?;
        // An unsupported server or restricted settings view must fail closed
        // instead of defaulting an unobserved ceiling to zero.
        let value = |i: usize| {
            row.try_get::<_, i32>(i).map(|v| v as u32).map_err(|_| {
                Diagnostic::new(
                    "DB_CONNECTION_CONFIG",
                    "Could not inspect native PostgreSQL timeout settings on this login.",
                )
            })
        };
        let login_probe_ms = value(3)?;
        let mut limits = Self {
            statement_ms: value(0)?,
            lock_ms: value(1)?,
            idle_ms: value(2)?,
            disconnect_ms: if login_probe_ms == 0 {
                1000
            } else {
                login_probe_ms.min(1000)
            },
        };
        bounded(client.batch_execute(&limits.required_session_settings())).await?;
        // Try only this optional SET in its own autocommit exchange. Some
        // server kernels (including Windows) only accept zero. An error in a
        // required setting or an open migration transaction cannot land here.
        let supported = bounded(async {
            match client.batch_execute(&limits.disconnect_setting()).await {
                Ok(()) => Ok(true),
                Err(e)
                    if login_probe_ms == 0
                        && e.code()
                            == Some(&tokio_postgres::error::SqlState::INVALID_PARAMETER_VALUE) =>
                {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        })
        .await?;
        if !supported {
            limits.disconnect_ms = 0;
        }
        Ok(limits)
    }
    fn setting(scope: &str, name: &str, requested: Option<Duration>, login_ms: u32) -> String {
        // DEFAULT, not zero, also honors a role/database-configured ceiling
        // when there is no NTNT statement limit at all.
        match requested {
            Some(d) => {
                let ms = if login_ms == 0 {
                    d.as_millis()
                } else {
                    d.as_millis().min(u128::from(login_ms))
                };
                format!("SET {scope} {name}={ms};")
            }
            None => format!("SET {scope} {name}=DEFAULT;"),
        }
    }
    pub(super) fn statement(&self, scope: &str, limit: Option<Duration>) -> String {
        Self::setting(scope, "statement_timeout", limit, self.statement_ms)
    }
    pub(super) fn lock(&self, scope: &str, limit: Duration) -> String {
        Self::setting(scope, "lock_timeout", Some(limit), self.lock_ms)
    }
    pub(super) fn metadata(&self, scope: &str) -> String {
        self.statement(scope, Some(IO_TIMEOUT)) + &self.lock(scope, Duration::from_secs(2))
    }
    fn required_session_settings(&self) -> String {
        let mut settings = self.metadata("SESSION");
        if WorkPolicy::current() != WorkPolicy::Legacy {
            settings += &Self::setting(
                "SESSION",
                "idle_in_transaction_session_timeout",
                Some(Duration::from_secs(10)),
                self.idle_ms,
            );
        }
        settings
    }
    fn disconnect_setting(&self) -> String {
        format!(
            "SET SESSION client_connection_check_interval={};",
            self.disconnect_ms
        )
    }
    pub(super) fn session_settings(&self) -> String {
        let mut settings = self.required_session_settings();
        if self.disconnect_ms != 0 {
            settings += &self.disconnect_setting();
        }
        settings
    }
    pub(super) fn ownership(&self, wait: Duration) -> String {
        self.lock("SESSION", wait) + &self.statement("SESSION", Some(wait + Duration::from_secs(1)))
    }
}

/// No synthetic deadline for an operator who selected none. A finite
/// client backstop gives the server first chance to return its SQLSTATE.
pub(super) async fn work_classified<T>(
    client_limit: Option<Duration>,
    future: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
    classify: impl FnOnce(&tokio_postgres::Error) -> Option<Diagnostic>,
) -> Result<T> {
    match client_limit {
        Some(limit) => bounded_classified(limit, future, classify).await,
        None => future
            .await
            .map_err(|e| classify(&e).unwrap_or_else(|| driver_error(&e))),
    }
}
