//! Single-owner Redis/Valkey sessions with bounded setup. Only the connection
//! handshake may fail over. After setup, a missing reply can mean a committed
//! write, so discard the stream and let the caller decide what to do next.
mod blocking;
pub(crate) use blocking::Connection;
#[cfg(test)]
mod tests;

#[cfg(test)]
tokio::task_local! { pub(crate) static FAIL_CALL_SPAWN: (); }

#[cfg(test)]
thread_local! {
    // Let a blocking store call use the same paused clock as its loopback peer.
    pub(crate) static TEST_RUNTIME: std::cell::RefCell<Option<tokio::runtime::Handle>> =
        const { std::cell::RefCell::new(None) };
}

use super::{redis_tls, tls_trust};
use redis::{aio::MultiplexedConnection, ConnectionAddr, FromRedisValue, RedisConnectionInfo};
use rustls::pki_types::ServerName;
use std::future::Future;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;

// Startup is synchronous and may itself run inside a Tokio runtime. Drive the
// socket on a private thread, not on the executor whose caller is waiting.
pub(crate) fn run(
    operation: impl Future<Output = Result<(), String>> + Send,
) -> Result<(), String> {
    const FAILED: &str = "Redis startup runtime unavailable";
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("ntnt-redis-setup".into())
            .spawn_scoped(scope, move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| FAILED)?;
                let result = runtime.block_on(operation);
                // An expired native lookup is not cancellable. Never wait for it
                // again when dropping the runtime. No socket task is detached.
                runtime.shutdown_background();
                result
            })
            .map_err(|_| FAILED)?
            .join()
            .map_err(|_| FAILED)?
    })
}

async fn until<F: Future>(end: Instant, work: F) -> Option<F::Output> {
    if Instant::now() >= end {
        return None;
    }
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(end) => None,
        result = work => (Instant::now() < end).then_some(result),
    }
}

// The permit follows the OS call, not its waiter. Repeated stalled lookups
// cannot create an unbounded collection of abandoned native threads.
async fn native<T: Send + 'static>(
    slots: &'static Semaphore,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let permit = slots.acquire().await.expect("permanent semaphore");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| "Redis setup helper unavailable")?
}

type Tls = (TlsConnector, ServerName<'static>);

async fn prepare_tls(host: &str) -> Result<Tls, ConnectError> {
    static ROOTS: Semaphore = Semaphore::const_new(1);
    let name = ServerName::try_from(host.to_owned())
        .map_err(|_| "Invalid Redis TLS host name".to_owned())?;
    let roots = native(&ROOTS, || tls_trust::host_trust().map(|t| t.roots.clone())).await?;
    tls_trust::ensure_default_rustls_provider();
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok((TlsConnector::from(Arc::new(config)), name))
}

async fn resolve(host: String, port: u16) -> Result<Vec<SocketAddr>, ConnectError> {
    static DNS: Semaphore = Semaphore::const_new(32);
    let addresses = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            let endpoint = format!("{host}:{port}");
            native(&DNS, move || {
                Ok((host.as_str(), port)
                    .to_socket_addrs()
                    .map(Iterator::collect))
            })
            .await?
            .map_err(|e| ConnectError::io(format!("Redis lookup for {endpoint}"), e))?
        }
    };
    Ok(addresses)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KvTimeouts {
    pub connect: Option<Duration>,
    pub operation: Option<Duration>,
    pub idle: Option<Duration>,
}

#[derive(Clone, Copy)]
enum Purpose {
    Auth,
    PublicKv(KvTimeouts),
    Queue(KvTimeouts),
    Renewal(Duration),
}

impl Purpose {
    // A command limit does not opt a queue into a whole setup deadline.
    fn socket_waits(self) -> bool {
        matches!(self, Self::Queue(policy) if policy.connect.is_none())
    }
}

#[derive(Debug)]
enum Failure {
    Transport(String),
    Timeout,
    IncompleteTimeout,
    Stop(String),
}

// Only the owning exchange polls the driver. Observe Redis bytes above TLS,
// not wakeups, TLS control traffic or bytes queued by the caller.
// The same driver can alternate between a caller's idle limit and the
// worker's coordination guard. Both start afresh with the next command.
#[derive(Default)]
struct Idle(std::sync::Mutex<Option<Window>>);

struct Window {
    gap: Duration,
    end: Instant,
}

impl Idle {
    fn start(&self, now: Instant, gap: Duration) {
        *self.0.lock().expect("Redis idle clock") = Some(Window {
            gap,
            end: now + gap,
        });
    }

    fn record(&self) {
        // The driver can be descheduled inside poll. Late partial progress
        // must not revive an expired wait on the next poll.
        let mut window = self.0.lock().expect("Redis idle clock");
        if let Some(window) = window.as_mut() {
            let now = Instant::now();
            if now < window.end {
                window.end = now + window.gap;
            }
        }
    }

    fn deadline(&self) -> Instant {
        self.0
            .lock()
            .expect("Redis idle clock")
            .as_ref()
            .expect("active exchange")
            .end
    }
}

struct Socket {
    idle: Option<Arc<Idle>>,
    client: MultiplexedConnection,
    driver: Pin<Box<dyn Future<Output = ()> + Send>>,
}

#[derive(Clone, Copy)]
enum SetupWait<'a> {
    Deadline(Instant),
    Socket(Duration, &'a Idle),
}

impl SetupWait<'_> {
    async fn run<T>(self, work: impl Future<Output = T>) -> Option<T> {
        match self {
            Self::Deadline(end) => until(end, work).await,
            Self::Socket(gap, clock) => CommandWait::inactivity(gap).run(Some(clock), work).await,
        }
    }
}

async fn protocol_setup(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    info: &RedisConnectionInfo,
    wait: SetupWait<'_>,
    purpose: Purpose,
) -> Result<Socket, Failure> {
    // redis 0.29 pipelines login, SELECT and CLIENT SETINFO. If the peer
    // closes after rejecting login, driver EOF can win over the queued error.
    // Never mask that rejection by accepting a different address. Observe only
    // progress, not credentials or reply contents.
    let answered = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&answered);
    let idle = match purpose {
        // A worker can arm its own guard even on a total-only queue.
        Purpose::Queue(_) => Some(Arc::new(Idle::default())),
        Purpose::PublicKv(policy) => policy.idle.map(|_| Arc::new(Idle::default())),
        _ => None,
    };
    let reads = idle.clone();
    let writes = idle.clone();
    let stream = tokio_util::io::InspectReader::new(stream, move |bytes: &[u8]| {
        if !bytes.is_empty() {
            seen.store(true, Ordering::Relaxed);
            if let Some(clock) = &reads {
                clock.record();
            }
        }
    });
    // InspectWriter reports only non-empty successful writes, including vectored I/O.
    let stream = tokio_util::io::InspectWriter::new(stream, move |_: &[u8]| {
        if let Some(clock) = &writes {
            clock.record();
        }
    });
    let result = wait.run(MultiplexedConnection::new(info, stream)).await;
    // With redis 0.29, default RESP2 without AUTH or SELECT sends only
    // optional CLIENT SETINFO commands. Losing part of that exchange cannot
    // mask a refused login or database, so public KV can still fail over.
    // Keep the auth store's stricter policy and never infer success from
    // partial replies to HELLO, AUTH or SELECT.
    let metadata_only = matches!(purpose, Purpose::PublicKv(_) | Purpose::Queue(_))
        && info.protocol == redis::ProtocolVersion::RESP2
        && info.password.is_none()
        && info.db == 0;
    let ambiguous = !metadata_only && answered.load(Ordering::Relaxed);
    match result {
        Some(Ok((client, driver))) => Ok(Socket {
            idle,
            client,
            driver: Box::pin(driver),
        }),
        Some(Err(e)) if e.is_timeout() && ambiguous => Err(Failure::IncompleteTimeout),
        Some(Err(e)) if e.is_timeout() => Err(Failure::Timeout),
        Some(Err(e)) if e.kind() == redis::ErrorKind::IoError && !ambiguous => Err(
            Failure::Transport("Redis connection lost during setup".into()),
        ),
        Some(Err(e)) => Err(Failure::Stop(format!(
            "Redis setup rejected or incomplete ({:?})",
            e.kind()
        ))),
        None if ambiguous => Err(Failure::IncompleteTimeout),
        None => Err(Failure::Timeout),
    }
}

async fn finish_connection(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    tls: Option<&Tls>,
    info: &RedisConnectionInfo,
    end: Instant,
    purpose: Purpose,
) -> Result<Socket, Failure> {
    if !purpose.socket_waits() {
        return handshake(stream, tls, info, SetupWait::Deadline(end), purpose).await;
    }
    // Match the synchronous driver's socket waits through TLS and Redis
    // setup. Only this scope owns the raw byte clock. After setup even
    // partial TLS records must not count as Redis command progress.
    let gap = end.saturating_duration_since(Instant::now());
    let clock = Arc::new(Idle::default());
    let reads = Arc::downgrade(&clock);
    let writes = reads.clone();
    let stream = tokio_util::io::InspectReader::new(stream, move |bytes: &[u8]| {
        if !bytes.is_empty() {
            if let Some(clock) = reads.upgrade() {
                clock.record();
            }
        }
    });
    let stream = tokio_util::io::InspectWriter::new(stream, move |_: &[u8]| {
        if let Some(clock) = writes.upgrade() {
            clock.record();
        }
    });
    handshake(stream, tls, info, SetupWait::Socket(gap, &clock), purpose).await
}

async fn handshake(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    tls: Option<&Tls>,
    info: &RedisConnectionInfo,
    wait: SetupWait<'_>,
    purpose: Purpose,
) -> Result<Socket, Failure> {
    if let Some((connector, name)) = tls {
        // Pin only the TCP endpoint. SNI and verification always use the URL.
        let stream = wait
            .run(connector.connect(name.clone(), stream))
            .await
            .ok_or(Failure::Timeout)?
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::TimedOut {
                    Failure::Timeout
                } else if e.kind() == std::io::ErrorKind::InvalidData {
                    let reason = redis_tls::describe(&e.into());
                    Failure::Stop(if reason.starts_with("TLS: ") {
                        reason
                    } else {
                        "Redis TLS handshake rejected".into()
                    })
                } else {
                    Failure::Transport(format!("Redis TLS handshake failed ({:?})", e.kind()))
                }
            })?;
        protocol_setup(stream, info, wait, purpose).await
    } else {
        protocol_setup(stream, info, wait, purpose).await
    }
}

// Preserve timeout evidence across the blocking bridge on failed setup.
// A successful failover must not leave timeout evidence on the worker.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConnectError {
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Other(String),
}

impl ConnectError {
    fn io(operation: String, e: std::io::Error) -> Self {
        let message = format!("{operation} failed ({:?})", e.kind());
        if e.kind() == std::io::ErrorKind::TimedOut {
            Self::Timeout(message)
        } else {
            Self::Other(message)
        }
    }
}

impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

#[derive(Clone, Copy)]
enum CommandWait {
    Internal(Duration),
    Public(KvTimeouts),
}

impl CommandWait {
    fn inactivity(gap: Duration) -> Self {
        Self::Public(KvTimeouts {
            idle: Some(gap),
            ..Default::default()
        })
    }

    async fn run<T>(self, idle: Option<&Idle>, work: impl Future<Output = T>) -> Option<T> {
        let policy = match self {
            Self::Internal(limit) => return until(Instant::now() + limit, work).await,
            Self::Public(policy) => policy,
        };
        if policy.operation.is_none() && policy.idle.is_none() {
            return Some(work.await);
        }
        let start = Instant::now();
        let end = policy.operation.map(|limit| start + limit);
        let idle = policy.idle.map(|gap| {
            let clock = idle.expect("idle timeout requires a progress observer");
            clock.start(start, gap);
            clock
        });
        let deadline = || match (end, idle) {
            (Some(end), Some(clock)) => end.min(clock.deadline()),
            (None, Some(clock)) => clock.deadline(),
            (Some(end), None) => end,
            (None, None) => unreachable!("unbounded exchanges do not arm a timer"),
        };
        tokio::pin!(work);
        let timer = tokio::time::sleep_until(deadline());
        tokio::pin!(timer);
        std::future::poll_fn(|cx| {
            // Progress in the last driver poll can make the timer wake early.
            // Recheck before expiring it; no background task owns the socket.
            let next = deadline();
            if timer.deadline() != next {
                timer.as_mut().reset(next);
            }
            if Instant::now() >= next || timer.as_mut().poll(cx).is_ready() {
                return std::task::Poll::Ready(None);
            }
            // Preserve a completed reply even if decoding crossed the deadline.
            work.as_mut().poll(cx).map(Some)
        })
        .await
    }
}

pub(crate) struct Session {
    socket: Option<Socket>,
    command_wait: CommandWait,
}

impl Session {
    pub(crate) async fn connect(url: &str, limit: Duration) -> Result<Self, String> {
        Self::connect_for(url, limit, Purpose::Auth)
            .await
            .map_err(|e| e.to_string())
    }

    async fn connect_for(
        url: &str,
        limit: Duration,
        purpose: Purpose,
    ) -> Result<Self, ConnectError> {
        let info = redis_tls::connection_info(url)?;
        let (host, port, secure) = match info.addr {
            ConnectionAddr::Tcp(host, port) => (host, port, false),
            ConnectionAddr::TcpTls { host, port, .. } => (host, port, true),
            _ => {
                return Err(ConnectError::Other(
                    "Expected a Redis or Valkey TCP URL".into(),
                ))
            }
        };
        // The synchronous queue client loads trust before connecting. An
        // explicit budget, public KV and worker helpers include it instead.
        let socket_waits = purpose.socket_waits();
        let tls = if secure && socket_waits {
            Some(prepare_tls(&host).await?)
        } else {
            None
        };
        let prepare = async move {
            let tls = if secure && !socket_waits {
                Some(prepare_tls(&host).await?)
            } else {
                tls
            };
            Ok((resolve(host, port).await?, tls))
        };
        Self::open(limit, prepare, &info.redis, purpose).await
    }

    async fn open(
        limit: Duration,
        prepare: impl Future<Output = Result<(Vec<SocketAddr>, Option<Tls>), ConnectError>>,
        info: &RedisConnectionInfo,
        purpose: Purpose,
    ) -> Result<Self, ConnectError> {
        Self::open_with(limit, prepare, info, purpose, TcpStream::connect).await
    }

    async fn open_with<F: Future<Output = std::io::Result<TcpStream>>>(
        limit: Duration,
        prepare: impl Future<Output = Result<(Vec<SocketAddr>, Option<Tls>), ConnectError>>,
        info: &RedisConnectionInfo,
        purpose: Purpose,
        mut dial: impl FnMut(SocketAddr) -> F,
    ) -> Result<Self, ConnectError> {
        let first = Instant::now() + limit;
        let timeout = || {
            format!(
                "connection timed out: no answer within {limit:?} during Redis connection setup"
            )
        };
        let (addresses, tls) = if purpose.socket_waits() {
            prepare.await?
        } else {
            until(first, prepare)
                .await
                .ok_or_else(|| ConnectError::Timeout(timeout()))??
        };
        // Match the live connector. It can pin ordinary plaintext addresses
        // independently. For TLS (and scoped IPv6) it shares the budget and
        // commits to the first TCP peer. Skipping that peer after a handshake
        // stall would certify a store the live client cannot reach.
        let independent = tls.is_none() && redis_tls::pinnable(&addresses);
        // Explicit setup time covers the full address list. Without it,
        // preserve the existing per-address plaintext fallback.
        let shared = matches!(purpose, Purpose::PublicKv(policy) | Purpose::Queue(policy) if policy.connect.is_some());
        let mut last = ConnectError::Other("Redis host has no addresses".into());
        let mut prior_timeout = false;
        for (index, addr) in addresses.into_iter().enumerate() {
            prior_timeout |= matches!(last, ConnectError::Timeout(_));
            // As in redis_tls::connection, resolve ordinary plaintext names
            // before starting even the first per-address socket budget.
            let end = if independent && !shared && (index > 0 || purpose.socket_waits()) {
                Instant::now() + limit
            } else {
                first
            };
            let stream = match until(end, dial(addr)).await {
                Some(Ok(stream)) => stream,
                Some(Err(e)) => {
                    last = ConnectError::io(format!("Redis TCP connect to {addr}"), e);
                    continue;
                }
                None => {
                    last = ConnectError::Timeout(format!("{} at {addr}", timeout()));
                    if !independent || shared {
                        break;
                    }
                    continue;
                }
            };
            match finish_connection(stream, tls.as_ref(), info, end, purpose).await {
                Ok(socket) => {
                    return Ok(Self {
                        socket: Some(socket),
                        // Setup is bounded for all callers. A public KV command
                        // does not inherit that limit: a slow reply can otherwise
                        // turn a committed write into a retry of the entire job.
                        command_wait: match purpose {
                            Purpose::Auth => CommandWait::Internal(limit),
                            Purpose::Renewal(wait) => CommandWait::Internal(wait),
                            Purpose::PublicKv(policy) | Purpose::Queue(policy) => {
                                CommandWait::Public(policy)
                            }
                        },
                    });
                }
                Err(Failure::Stop(reason)) => {
                    last = ConnectError::Other(format!("{reason} at {addr}"));
                    break;
                }
                Err(Failure::IncompleteTimeout) => {
                    return Err(ConnectError::Timeout(format!(
                        "Redis setup timed out with an incomplete reply at {addr}"
                    )))
                }
                Err(Failure::Transport(reason)) => {
                    last = ConnectError::Other(format!("{reason} at {addr}"))
                }
                Err(Failure::Timeout) => {
                    last = ConnectError::Timeout(format!("{} at {addr}", timeout()))
                }
            }
            if !independent
                || (shared && matches!(last, ConnectError::Timeout(_)) && Instant::now() >= end)
            {
                break;
            }
        }
        // Keep the last diagnostic, but a reset on another address cannot
        // make the worker forget a timeout. Success returned above.
        Err(match last {
            ConnectError::Other(message) if prior_timeout => ConnectError::Timeout(message),
            error => error,
        })
    }

    pub(crate) async fn query<T: FromRedisValue>(&mut self, cmd: &redis::Cmd) -> Result<T, String> {
        let result = self
            .request(cmd)
            .await
            .and_then(redis::Value::extract_error)
            .and_then(redis::from_owned_redis_value);
        result.map_err(|error| {
            self.socket = None;
            match self.command_wait {
                CommandWait::Internal(limit) if error.is_timeout() => {
                    format!("Redis command timed out after {limit:?}; outcome unconfirmed")
                }
                _ => format!("Redis command failed ({:?})", error.kind()),
            }
        })
    }

    // A complete server error is still a reply. The command layer needs the
    // original response to distinguish NOSCRIPT or unsupported GETDEL from
    // an incomplete exchange, which must never trigger a second command.
    async fn request(&mut self, cmd: &redis::Cmd) -> redis::RedisResult<redis::Value> {
        self.exchange(async |client| client.send_packed_command(cmd).await)
            .await
    }

    async fn exchange<T>(
        &mut self,
        send: impl AsyncFnOnce(&mut MultiplexedConnection) -> redis::RedisResult<T>,
    ) -> redis::RedisResult<T> {
        // Poll the driver in this future. Dropping just a multiplexed request
        // leaves the driver reading late replies. On cancellation, failure or
        // timeout, dropping the local Socket also drops the driver and stream.
        let mut socket = self.socket.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotConnected, "Redis connection closed")
        })?;
        let exchange = async {
            let query = send(&mut socket.client);
            tokio::pin!(query);
            tokio::select! {
                result = &mut query => (result, false),
                // EOF and a complete reply can arrive in one driver poll.
                // Finish the same request, never send another on this stream.
                () = &mut socket.driver => (query.await, true),
            }
        };
        let (reply, closed) = self
            .command_wait
            .run(socket.idle.as_deref(), exchange)
            .await
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Redis command timed out; outcome unconfirmed",
                )
            })?;
        let reply = reply?;
        if !closed {
            self.socket = Some(socket);
        }
        Ok(reply)
    }
}
