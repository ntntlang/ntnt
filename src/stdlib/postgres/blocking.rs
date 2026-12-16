//! Blocking PostgreSQL sessions for the std/auth store.
//!
//! The pool's connector opens each session (`connect.rs`): a name lookup, the
//! SSLRequest exchange, TLS, startup, authentication and any
//! `target_session_attrs` check share one `connect_timeout` budget per address
//! (10 seconds by default), and the next address or host gets a fresh one. A
//! stalled attempt is closed and the caller gets the error; nothing is retried.
//! Statements then run to completion on the database runtime with no deadline
//! of their own, as they did through the synchronous `postgres` crate. Ending a
//! session waits for its close, as that crate did, but at most that budget.
#[cfg(test)]
#[path = "blocking_tests.rs"]
mod blocking_tests;

use super::connect::Manager;
use super::{runtime_tls, DB_RUNTIME};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Error, Row, ToStatement};

/// An open session. Dropping it ends the session; see [`close_within`].
pub(crate) struct Client {
    open: Option<(tokio_postgres::Client, JoinHandle<()>)>,
    limit: Duration,
}

/// A transaction on a [`Client`]. Dropping it without `commit` rolls back.
pub(crate) struct Transaction<'a>(Option<tokio_postgres::Transaction<'a>>);

/// Statements on a [`Client`] or inside a [`Transaction`], with the signatures
/// of the `postgres` crate's `GenericClient`.
pub(crate) trait GenericClient {
    /// The session the statements run on.
    fn client(&self) -> &tokio_postgres::Client;

    fn execute<T>(&mut self, statement: &T, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error>
    where
        T: ?Sized + ToStatement,
    {
        DB_RUNTIME.block_on(self.client().execute(statement, params))
    }

    fn query<T>(&mut self, statement: &T, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error>
    where
        T: ?Sized + ToStatement,
    {
        DB_RUNTIME.block_on(self.client().query(statement, params))
    }

    fn query_one<T>(&mut self, statement: &T, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error>
    where
        T: ?Sized + ToStatement,
    {
        DB_RUNTIME.block_on(self.client().query_one(statement, params))
    }

    fn query_opt<T>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error>
    where
        T: ?Sized + ToStatement,
    {
        DB_RUNTIME.block_on(self.client().query_opt(statement, params))
    }

    fn batch_execute(&mut self, statements: &str) -> Result<(), Error> {
        DB_RUNTIME.block_on(self.client().batch_execute(statements))
    }
}

impl GenericClient for Client {
    fn client(&self) -> &tokio_postgres::Client {
        &self.open.as_ref().expect("open session").0
    }
}

impl GenericClient for Transaction<'_> {
    fn client(&self) -> &tokio_postgres::Client {
        self.0.as_ref().expect("open transaction").client()
    }
}

impl Client {
    pub(crate) fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        let (session, _) = self.open.as_mut().expect("open session");
        DB_RUNTIME
            .block_on(session.transaction())
            .map(|transaction| Transaction(Some(transaction)))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some((session, connection)) = self.open.take() {
            drop(session);
            DB_RUNTIME.block_on(close_within(self.limit, connection));
        }
    }
}

/// Wait for an ended session's connection task. It answers any statement
/// cleanup still queued (tokio-postgres closes each prepared statement), then
/// sends Terminate. A server that stops answering gets the session's connect
/// budget; then the socket is closed anyway.
pub(super) async fn close_within(limit: Duration, mut connection: JoinHandle<()>) {
    if timeout(limit, &mut connection).await.is_err() {
        connection.abort();
        // Cancelled, as requested: the task and its socket are gone.
        let _ = connection.await;
    }
}

impl Transaction<'_> {
    pub(crate) fn commit(mut self) -> Result<(), Error> {
        let transaction = self.0.take().expect("open transaction");
        DB_RUNTIME.block_on(transaction.commit())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if let Some(transaction) = self.0.take() {
            // As in the `postgres` crate: a rollback that cannot be delivered
            // means the session is already broken, and the server rolls back
            // when it ends.
            let _ = DB_RUNTIME.block_on(transaction.rollback());
        }
    }
}

/// Open a session under the runtime TLS policy (see `runtime_tls`). Errors
/// never echo the connection string.
pub(crate) fn connect(connection_string: &str) -> Result<Client, String> {
    let manager = prepared(connection_string)?;
    // The connection task runs on the database runtime until the session ends.
    let session = DB_RUNTIME.block_on(manager.connect())?;
    Ok(Client {
        open: Some(session),
        limit: manager.limit(),
    })
}

/// The connector for a connection string. Its configuration and trust anchors
/// are resolved once, so a request does not re-read `sslrootcert`; restart
/// after changing trust. One slot: the auth store uses one connection string
/// per process.
pub(super) fn prepared(connection_string: &str) -> Result<Arc<Manager>, String> {
    static LAST: Mutex<Option<([u8; 32], Arc<Manager>)>> = Mutex::new(None);
    let digest: [u8; 32] = Sha256::digest(connection_string.as_bytes()).into();
    if let Some((key, manager)) = &*LAST.lock().unwrap_or_else(|e| e.into_inner()) {
        if *key == digest {
            return Ok(manager.clone());
        }
    }
    let target = runtime_tls::resolve(connection_string)?;
    let config = target.driver_config()?;
    let tls = target.connector_blocking(runtime_tls::handshake_timeout(&config))?;
    let manager = Arc::new(Manager::new(config, tls)?);
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((digest, manager.clone()));
    Ok(manager)
}
