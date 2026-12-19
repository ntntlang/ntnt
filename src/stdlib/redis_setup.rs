//! Single-owner Redis/Valkey sessions with bounded setup. Only the connection
//! handshake may fail over. After setup, a missing reply can mean a committed
//! write, so discard the stream and let the caller decide what to do next.
mod blocking;
pub(crate) use blocking::Connection;
#[cfg(test)]
mod tests;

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

async fn prepare(
    host: String,
    port: u16,
    secure: bool,
) -> Result<(Vec<SocketAddr>, Option<Tls>), String> {
    static ROOTS: Semaphore = Semaphore::const_new(1);
    static DNS: Semaphore = Semaphore::const_new(32);
    let tls = if secure {
        let name = ServerName::try_from(host.clone()).map_err(|_| "Invalid Redis TLS host name")?;
        let roots = native(&ROOTS, || tls_trust::host_trust().map(|t| t.roots.clone())).await?;
        tls_trust::ensure_default_rustls_provider();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Some((TlsConnector::from(Arc::new(config)), name))
    } else {
        None
    };
    let addresses = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            native(&DNS, move || {
                (host.as_str(), port)
                    .to_socket_addrs()
                    .map(Iterator::collect)
                    .map_err(|error| {
                        format!("Redis lookup for {host}:{port} failed ({:?})", error.kind())
                    })
            })
            .await?
        }
    };
    Ok((addresses, tls))
}

#[derive(Clone, Copy)]
enum Purpose {
    Auth,
    PublicKv,
}

#[derive(Debug)]
enum Failure {
    Transport(String),
    Timeout,
    Stop(String),
}

struct Socket {
    client: MultiplexedConnection,
    driver: Pin<Box<dyn Future<Output = ()> + Send>>,
}

async fn setup(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    info: &RedisConnectionInfo,
    end: Instant,
    purpose: Purpose,
) -> Result<Socket, Failure> {
    // redis 0.29 pipelines login, SELECT and CLIENT SETINFO. If the peer
    // closes after rejecting login, driver EOF can win over the queued error.
    // Never mask that rejection by accepting a different address. Observe only
    // progress, not credentials or reply contents.
    let answered = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&answered);
    let stream = tokio_util::io::InspectReader::new(stream, move |bytes: &[u8]| {
        if !bytes.is_empty() {
            seen.store(true, Ordering::Relaxed);
        }
    });
    let result = until(end, MultiplexedConnection::new(info, stream)).await;
    // With redis 0.29, default RESP2 without AUTH or SELECT sends only
    // optional CLIENT SETINFO commands. Losing part of that exchange cannot
    // mask a refused login or database, so public KV can still fail over.
    // Keep the auth store's stricter policy and never infer success from
    // partial replies to HELLO, AUTH or SELECT.
    let metadata_only = matches!(purpose, Purpose::PublicKv)
        && info.protocol == redis::ProtocolVersion::RESP2
        && info.password.is_none()
        && info.db == 0;
    let ambiguous = !metadata_only && answered.load(Ordering::Relaxed);
    match result {
        Some(Ok((client, driver))) => Ok(Socket {
            client,
            driver: Box::pin(driver),
        }),
        Some(Err(e)) if e.kind() == redis::ErrorKind::IoError && !ambiguous => Err(
            Failure::Transport("Redis connection lost during setup".into()),
        ),
        Some(Err(e)) => Err(Failure::Stop(format!(
            "Redis setup rejected or incomplete ({:?})",
            e.kind()
        ))),
        None if ambiguous => Err(Failure::Stop(
            "Redis setup timed out with an incomplete reply".into(),
        )),
        None => Err(Failure::Timeout),
    }
}

async fn finish_connection(
    stream: TcpStream,
    tls: Option<&Tls>,
    info: &RedisConnectionInfo,
    end: Instant,
    purpose: Purpose,
) -> Result<Socket, Failure> {
    if let Some((connector, name)) = tls {
        // Pin only the TCP endpoint. SNI and verification always use the URL.
        let stream = until(end, connector.connect(name.clone(), stream))
            .await
            .ok_or(Failure::Timeout)?
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::InvalidData {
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
        setup(stream, info, end, purpose).await
    } else {
        setup(stream, info, end, purpose).await
    }
}

pub(crate) struct Session {
    socket: Option<Socket>,
    command_timeout: Option<Duration>,
}

impl Session {
    pub(crate) async fn connect(url: &str, limit: Duration) -> Result<Self, String> {
        Self::connect_for(url, limit, Purpose::Auth).await
    }

    async fn connect_for(url: &str, limit: Duration, purpose: Purpose) -> Result<Self, String> {
        let info = redis_tls::connection_info(url)?;
        let (host, port, secure) = match info.addr {
            ConnectionAddr::Tcp(host, port) => (host, port, false),
            ConnectionAddr::TcpTls { host, port, .. } => (host, port, true),
            _ => return Err("Expected a Redis or Valkey TCP URL".into()),
        };
        Self::open(limit, prepare(host, port, secure), &info.redis, purpose).await
    }

    async fn open(
        limit: Duration,
        prepare: impl Future<Output = Result<(Vec<SocketAddr>, Option<Tls>), String>>,
        info: &RedisConnectionInfo,
        purpose: Purpose,
    ) -> Result<Self, String> {
        Self::open_with(limit, prepare, info, purpose, TcpStream::connect).await
    }

    async fn open_with<F: Future<Output = std::io::Result<TcpStream>>>(
        limit: Duration,
        prepare: impl Future<Output = Result<(Vec<SocketAddr>, Option<Tls>), String>>,
        info: &RedisConnectionInfo,
        purpose: Purpose,
        mut dial: impl FnMut(SocketAddr) -> F,
    ) -> Result<Self, String> {
        let first = Instant::now() + limit;
        let timeout = || {
            format!(
                "connection timed out: no answer within {limit:?} during Redis connection setup"
            )
        };
        let (addresses, tls) = until(first, prepare).await.ok_or_else(timeout)??;
        // Match the live connector. It can pin ordinary plaintext addresses
        // independently. For TLS (and scoped IPv6) it shares the budget and
        // commits to the first TCP peer. Skipping that peer after a handshake
        // stall would certify a store the live client cannot reach.
        let independent = tls.is_none() && redis_tls::pinnable(&addresses);
        let mut last = "Redis host has no addresses".to_string();
        for (index, addr) in addresses.into_iter().enumerate() {
            let end = if independent && index > 0 {
                Instant::now() + limit
            } else {
                first
            };
            let stream = match until(end, dial(addr)).await {
                Some(Ok(stream)) => stream,
                Some(Err(e)) => {
                    last = format!("Redis TCP connect to {addr} failed ({:?})", e.kind());
                    continue;
                }
                None => {
                    last = format!("{} at {addr}", timeout());
                    if !independent {
                        break;
                    }
                    continue;
                }
            };
            match finish_connection(stream, tls.as_ref(), info, end, purpose).await {
                Ok(socket) => {
                    return Ok(Self {
                        socket: Some(socket),
                        // Setup is bounded for both callers. A public KV command
                        // does not inherit that limit: a slow reply can otherwise
                        // turn a committed write into a retry of the entire job.
                        command_timeout: match purpose {
                            Purpose::Auth => Some(limit),
                            Purpose::PublicKv => None,
                        },
                    });
                }
                Err(Failure::Stop(reason)) => return Err(format!("{reason} at {addr}")),
                Err(Failure::Transport(reason)) => last = format!("{reason} at {addr}"),
                Err(Failure::Timeout) => last = format!("{} at {addr}", timeout()),
            }
            if !independent {
                break;
            }
        }
        Err(last)
    }

    pub(crate) async fn query<T: FromRedisValue>(&mut self, cmd: &redis::Cmd) -> Result<T, String> {
        let result = self
            .request(cmd)
            .await
            .and_then(redis::Value::extract_error)
            .and_then(redis::from_owned_redis_value);
        result.map_err(|error| {
            self.socket = None;
            match self.command_timeout {
                Some(limit) if error.is_timeout() => {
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
        let (reply, closed) = match self.command_timeout {
            None => exchange.await,
            Some(limit) => until(Instant::now() + limit, exchange)
                .await
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Redis command timed out; outcome unconfirmed",
                    )
                })?,
        };
        let reply = reply?;
        if !closed {
            self.socket = Some(socket);
        }
        Ok(reply)
    }
}
