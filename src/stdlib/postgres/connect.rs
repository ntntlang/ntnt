//! Apply connect_timeout to a physical connection, not to checkout or SQL.
//! A timeout on deadpool's whole create future would also cancel later hosts.
//! The pool and the auth store's blocking sessions both connect here.
#[cfg(test)]
#[path = "connect_tests.rs"]
mod connect_tests;

use super::runtime_tls;
use crate::migrations::postgres_tls::MakeRustls;
use deadpool::managed;
use deadpool_postgres::{ClientWrapper, ConfigConnectImpl, Connect};
use rand::seq::SliceRandom;
use std::collections::HashMap;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::{timeout_at, Instant};
use tokio_postgres::config::{Host, LoadBalanceHosts, TargetSessionAttrs};
use tokio_postgres::{Config, NoTls, SimpleQueryMessage};

pub(super) type Pool = managed::Pool<Manager>;
pub(super) type Client = managed::Object<Manager>;
/// A connected session and the task that drives its socket.
pub(super) type Session = (tokio_postgres::Client, JoinHandle<()>);

pub(super) struct Manager {
    config: Config,
    tls: Option<MakeRustls>,
    limit: Duration,
    lookups: Arc<Semaphore>,
}

impl Manager {
    pub(super) fn new(config: Config, tls: Option<MakeRustls>) -> Result<Self, String> {
        // pool_config already supplies names for address-only connections.
        let hosts = config.get_hosts().len();
        let addresses = config.get_hostaddrs().len();
        let ports = config.get_ports().len();
        if hosts == 0 || (addresses != 0 && addresses != hosts) || (ports > 1 && ports != hosts) {
            return Err("invalid PostgreSQL host, hostaddr or port count".into());
        }
        let limit = runtime_tls::handshake_timeout(&config);
        // Leave headroom for Tokio's millisecond rounding and for the
        // driver's later relative timers, not just the initial checked_add.
        if limit.as_secs() > i32::MAX as u64 {
            return Err("PostgreSQL connect_timeout is too large".into());
        }
        let lookups = lookup_budget(config.get_hosts());
        Ok(Self {
            config,
            tls,
            limit,
            lookups,
        })
    }

    /// Each address's connection budget: connect_timeout, or 10 seconds.
    pub(super) fn limit(&self) -> Duration {
        self.limit
    }

    fn deadline(&self) -> Result<Instant, String> {
        Instant::now()
            .checked_add(self.limit)
            .ok_or_else(|| "PostgreSQL connect_timeout is too large".to_string())
    }

    /// One physical connection: each configured host in order (or shuffled
    /// with load_balance_hosts=random), each address with its own budget.
    pub(super) async fn connect(&self) -> Result<Session, String> {
        let mut order: Vec<_> = (0..self.config.get_hosts().len()).collect();
        if self.config.get_load_balance_hosts() == LoadBalanceHosts::Random {
            order.shuffle(&mut rand::rng());
        }
        let mut last = None;
        for index in order {
            match self
                .connect_host(index, |name, port| {
                    resolve(self.lookups.clone(), move || {
                        (name.as_str(), port)
                            .to_socket_addrs()
                            .map(|iter| iter.map(|addr| addr.ip()).collect())
                    })
                })
                .await
            {
                Ok(session) => return Ok(session),
                Err(error) => last = Some((index, error)),
            }
        }
        let (index, error) = last.expect("validated nonempty PostgreSQL host list");
        let count = self.config.get_hosts().len();
        Err(if count == 1 {
            error
        } else {
            format!("{error} (host {} of {count})", index + 1)
        })
    }

    async fn connect_host<F>(
        &self,
        index: usize,
        lookup: impl FnOnce(String, u16) -> F,
    ) -> Result<Session, String>
    where
        F: std::future::Future<Output = Result<Vec<IpAddr>, String>>,
    {
        let host = &self.config.get_hosts()[index];
        let ports = self.config.get_ports();
        let port = ports.get(index).or(ports.first()).copied().unwrap_or(5432);
        let mut deadline = self.deadline()?;
        if let Some(ip) = self.config.get_hostaddrs().get(index) {
            return self.attempt(host, Some(*ip), port, deadline).await;
        }
        let name = match host {
            Host::Tcp(name) => name,
            #[cfg(unix)]
            Host::Unix(_) => return self.attempt(host, None, port, deadline).await,
        };
        if let Ok(ip) = name.parse::<IpAddr>() {
            return self.attempt(host, Some(ip), port, deadline).await;
        }
        let late_lookup = || {
            format!(
                "PostgreSQL host lookup did not finish within {:?}",
                self.limit
            )
        };
        let mut addresses = timeout_at(deadline, lookup(name.clone(), port))
            .await
            .map_err(|_| late_lookup())??;
        // A ready future wins a tie with Tokio's timer. Reject the whole
        // stale result, not just its first address.
        if Instant::now() >= deadline {
            return Err(late_lookup());
        }
        if self.config.get_load_balance_hosts() == LoadBalanceHosts::Random {
            addresses.shuffle(&mut rand::rng());
        }
        let mut last = "PostgreSQL host lookup returned no addresses".to_string();
        for (i, ip) in addresses.into_iter().enumerate() {
            // Charge lookup to the first address, not to each subsequent one.
            if i != 0 {
                deadline = self.deadline()?;
            }
            match self.attempt(host, Some(ip), port, deadline).await {
                Ok(session) => return Ok(session),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    async fn attempt(
        &self,
        host: &Host,
        ip: Option<IpAddr>,
        port: u16,
        deadline: Instant,
    ) -> Result<Session, String> {
        let mut config = single_endpoint(&self.config, host, ip, port);
        // The driver's own check returns at its row and leaves the rest of the
        // reply for the session's first query to wait on. Check here instead.
        let attrs = config.get_target_session_attrs();
        config.target_session_attrs(TargetSessionAttrs::Any);
        let expired = || {
            format!(
                "PostgreSQL connection setup did not finish within {:?}; the connection was closed",
                self.limit
            )
        };
        if Instant::now() >= deadline {
            return Err(expired());
        }
        // Keep the driver in charge of socket options, TLS and startup. No
        // connection task exists until it succeeds.
        let connect = async {
            let (client, task) = match &self.tls {
                Some(tls) => {
                    ConfigConnectImpl {
                        tls: tls.clone().with_attempt_deadline(deadline),
                    }
                    .connect(&config)
                    .await
                }
                None => ConfigConnectImpl { tls: NoTls }.connect(&config).await,
            }
            .map_err(|error| runtime_tls::connect_error(&error))?;
            let task = Unpublished(Some(task));
            check_session(&client, attrs).await?;
            Ok::<_, String>((client, task))
        };
        let (client, task) = timeout_at(deadline, connect)
            .await
            .map_err(|_| expired())??;
        // Tokio polls the inner future first. Do not publish a late success
        // when the final reply and the deadline became ready together.
        if Instant::now() >= deadline {
            return Err(expired());
        }
        Ok((client, task.publish()))
    }
}

/// The target_session_attrs check, read through ReadyForQuery. It accepts what
/// tokio-postgres accepts: a read-write session refuses `on`, a read-only one
/// `off`.
async fn check_session(
    client: &tokio_postgres::Client,
    attrs: TargetSessionAttrs,
) -> Result<(), String> {
    let (refused, problem) = match attrs {
        TargetSessionAttrs::ReadWrite => ("on", "does not allow writes"),
        TargetSessionAttrs::ReadOnly => ("off", "is not read-only"),
        _ => return Ok(()),
    };
    let reply = client
        .simple_query("SHOW transaction_read_only")
        .await
        .map_err(|error| runtime_tls::connect_error(&error))?;
    let row = reply.iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => Some(row),
        _ => None,
    });
    let read_only = row
        .ok_or("PostgreSQL session check returned no row")?
        .try_get(0)
        .map_err(|error| error.to_string())?;
    if read_only == Some(refused) {
        return Err(format!(
            "PostgreSQL session {problem} (target_session_attrs)"
        ));
    }
    Ok(())
}

/// The connection task of a session not yet returned: aborting it closes the
/// socket of an attempt that fails or runs out of time.
struct Unpublished(Option<JoinHandle<()>>);

impl Unpublished {
    fn publish(mut self) -> JoinHandle<()> {
        self.0.take().expect("connection task")
    }
}

impl Drop for Unpublished {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

impl managed::Manager for Manager {
    type Type = ClientWrapper;
    type Error = String;

    async fn create(&self) -> Result<ClientWrapper, String> {
        let (client, task) = self.connect().await?;
        Ok(ClientWrapper::new(client, task))
    }

    async fn recycle(
        &self,
        client: &mut ClientWrapper,
        _: &managed::Metrics,
    ) -> managed::RecycleResult<String> {
        // RecyclingMethod::Fast: no round trip or implicit SQL command.
        if client.is_closed() {
            return Err(managed::RecycleError::message("Connection closed"));
        }
        Ok(())
    }
}

// A pool may be discarded while its DNS calls are still running. Share the
// budget across retries of the same host list (without storing credentials).
// Weak entries disappear on the next admission after the final job finishes.
fn lookup_budget(hosts: &[Host]) -> Arc<Semaphore> {
    static TARGETS: LazyLock<Mutex<HashMap<String, Weak<Semaphore>>>> =
        LazyLock::new(Mutex::default);
    let key = super::hash_pool_key(&format!("{hosts:?}"));
    let mut targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slots) = targets.get(&key).and_then(Weak::upgrade) {
        return slots;
    }
    targets.retain(|_, slots| slots.strong_count() != 0);
    let slots = Arc::new(Semaphore::new(8));
    targets.insert(key, Arc::downgrade(&slots));
    slots
}

// Acquire the local permit first: a saturated target cannot queue with a
// global permit. Keep both in the actual OS job after caller cancellation.
async fn resolve(
    budget: Arc<Semaphore>,
    lookup: impl FnOnce() -> std::io::Result<Vec<IpAddr>> + Send + 'static,
) -> Result<Vec<IpAddr>, String> {
    static SLOTS: Semaphore = Semaphore::const_new(32);
    let local = budget
        .acquire_owned()
        .await
        .expect("target resolver is never closed");
    let shared = SLOTS
        .acquire()
        .await
        .expect("resolver semaphore is never closed");
    tokio::task::spawn_blocking(move || {
        let _permits = (local, shared);
        lookup()
    })
    .await
    .map_err(|_| "PostgreSQL resolver unavailable")?
    .map_err(|_| "PostgreSQL host lookup failed".into())
}

// Config only appends hosts and ports. Rebuild from the parsed options rather
// than re-parsing credentials or replacing the TLS identity with a resolved IP.
fn single_endpoint(source: &Config, host: &Host, ip: Option<IpAddr>, port: u16) -> Config {
    let mut config = Config::new();
    match host {
        Host::Tcp(name) => config.host(name),
        #[cfg(unix)]
        Host::Unix(path) => config.host_path(path),
    };
    if let Some(ip) = ip {
        config.hostaddr(ip);
    }
    if let Some(user) = source.get_user() {
        config.user(user);
    }
    if let Some(password) = source.get_password() {
        config.password(password);
    }
    if let Some(dbname) = source.get_dbname() {
        config.dbname(dbname);
    }
    if let Some(options) = source.get_options() {
        config.options(options);
    }
    if let Some(name) = source.get_application_name() {
        config.application_name(name);
    }
    if let Some(limit) = source.get_connect_timeout() {
        config.connect_timeout(*limit);
    }
    if let Some(limit) = source.get_tcp_user_timeout() {
        config.tcp_user_timeout(*limit);
    }
    if let Some(interval) = source.get_keepalives_interval() {
        config.keepalives_interval(interval);
    }
    if let Some(retries) = source.get_keepalives_retries() {
        config.keepalives_retries(retries);
    }
    config
        .port(port)
        .keepalives(source.get_keepalives())
        .keepalives_idle(source.get_keepalives_idle())
        .ssl_mode(source.get_ssl_mode())
        .ssl_negotiation(source.get_ssl_negotiation())
        .channel_binding(source.get_channel_binding())
        .target_session_attrs(source.get_target_session_attrs());
    config
}

#[cfg(test)]
pub(super) fn unopened_pool() -> Result<Pool, String> {
    let target =
        runtime_tls::resolve("host=localhost user=postgres dbname=postgres sslmode=disable")?;
    super::build_pool(target.pool_config()?, None)
}
