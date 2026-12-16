//! Redis/Valkey connections for `std/kv`, `std/jobs` and the auth store.
//!
//! `redis://` and `valkey://` are plaintext, as written. `rediss://` and
//! `valkeys://` are TLS: the certificate chain must lead to the host CA store
//! (the trust NTNT's other TLS clients use, including `SSL_CERT_FILE` and
//! `SSL_CERT_DIR`) and the certificate must be valid for the URL's host name.
//! There is no unverified mode, and a TLS URL never falls back to plaintext.
//! A connection attempt has one deadline, covering everything it waits for
//! (see [`open`]); commands then have deadlines of their own (see
//! [`redis_io`]). Errors never echo the URL, which may hold a password.
use crate::stdlib::redis_io::{self, clock, Connection, Deadline, Wait};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Accepted schemes and the redis crate's name for each.
const SCHEMES: [(&str, &str); 4] = [
    ("redis://", "redis://"),
    ("valkey://", "redis://"),
    ("rediss://", "rediss://"),
    ("valkeys://", "rediss://"),
];

/// Whether `url` names a Redis/Valkey server, in plaintext or over TLS.
pub(crate) fn is_redis_url(url: &str) -> bool {
    SCHEMES.iter().any(|(scheme, _)| url.starts_with(scheme))
}

/// The backend label: `valkey` for `valkey://` and `valkeys://`, else `redis`.
pub(crate) fn backend_name(url: &str) -> &'static str {
    if url.starts_with("valkey://") || url.starts_with("valkeys://") {
        "valkey"
    } else {
        "redis"
    }
}

/// The URL with Valkey's schemes mapped to the redis crate's: `valkey://` to
/// `redis://` and `valkeys://` to `rediss://`. Other URLs are unchanged.
pub(crate) fn normalize(url: &str) -> String {
    for (scheme, redis) in SCHEMES {
        if let Some(rest) = url.strip_prefix(scheme) {
            return format!("{redis}{rest}");
        }
    }
    url.to_string()
}

/// A parsed Redis/Valkey URL: where to connect and how to set up the session.
pub(crate) struct Target {
    host: String,
    port: u16,
    /// For TLS URLs, the name every address's certificate must be valid for:
    /// the URL's host as written.
    tls: Option<rustls::pki_types::ServerName<'static>>,
    redis: redis::RedisConnectionInfo,
}

/// `url`, parsed. The last URL is kept, so a store that connects per operation
/// does not parse it each time.
pub(crate) fn target(url: &str) -> Result<Arc<Target>, String> {
    static LAST: Mutex<Option<([u8; 32], Arc<Target>)>> = Mutex::new(None);
    let key: [u8; 32] = Sha256::digest(url.as_bytes()).into();
    if let Some((cached, target)) = &*lock(&LAST) {
        if *cached == key {
            return Ok(Arc::clone(target));
        }
    }
    let target = Arc::new(parse(url)?);
    *lock(&LAST) = Some((key, Arc::clone(&target)));
    Ok(target)
}

fn parse(url: &str) -> Result<Target, String> {
    let info = redis::IntoConnectionInfo::into_connection_info(normalize(url).as_str())
        .map_err(|error| format!("Invalid Redis URL: {error}"))?;
    let (host, port, tls) = match info.addr {
        redis::ConnectionAddr::TcpTls { insecure: true, .. } => return Err(
            "TLS certificate verification cannot be disabled: remove #insecure from the rediss:// or valkeys:// URL, or use redis:// for plaintext.".to_string(),
        ),
        redis::ConnectionAddr::TcpTls { host, port, .. } => {
            let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|_| {
                "Invalid Redis TLS configuration: the URL's host is not a valid TLS server name"
                    .to_string()
            })?;
            (host, port, Some(name))
        }
        redis::ConnectionAddr::Tcp(host, port) => (host, port, None),
        redis::ConnectionAddr::Unix(_) => {
            return Err("Invalid Redis URL: Unix socket paths are not supported".to_string())
        }
    };
    Ok(Target {
        host,
        port,
        tls,
        redis: info.redis,
    })
}

/// Parse `url` and [`open`] a connection to it within `timeout`.
pub(crate) fn connect(url: &str, timeout: Duration) -> Result<Connection, String> {
    open(&*target(url)?, timeout)
}

/// Connect to `target`, with `timeout` as the deadline for the whole attempt:
/// reading the host CA store (TLS URLs; only the first connection reads it),
/// looking up the host name, and the first address's TCP connect, TLS
/// handshake and setup commands (CLIENT SETINFO, and HELLO or AUTH and SELECT
/// when the URL sets them). A server that stops answering, or answers a byte at
/// a time, fails the attempt at the deadline and its socket is closed.
///
/// Every address of a host name is tried in turn, each later one with the whole
/// `timeout` again, as each PostgreSQL address is. A TLS URL's certificate is
/// verified against the URL's host name on every address, so failing over to
/// another address never changes the server's expected identity. The commands
/// the connection then runs have their own deadlines (see [`redis_io`]).
pub(crate) fn open(target: &Target, timeout: Duration) -> Result<Connection, String> {
    open_with(target, timeout, &LOOKUPS, &TRUST, Connection::open)
}

/// [`open`], with the lookups, trust and per-address connect supplied.
fn open_with<C>(
    target: &Target,
    timeout: Duration,
    lookups: &'static Lookups,
    trust: &'static Trust,
    mut connect: impl FnMut(
        SocketAddr,
        Option<&redis_io::Tls>,
        &redis::RedisConnectionInfo,
        Deadline,
    ) -> redis::RedisResult<C>,
) -> Result<C, String> {
    let deadline = Deadline::after(timeout);
    let late = |error: io::Error, step: &str| {
        if error.kind() == io::ErrorKind::TimedOut {
            format!("connection timed out: {step} did not finish within {timeout:?}")
        } else {
            error.to_string()
        }
    };
    let tls = match &target.tls {
        None => None,
        Some(name) => Some(redis_io::Tls {
            config: trust
                .config(&deadline)
                .map_err(|error| late(error, "reading the host CA store"))??,
            name: name.clone(),
        }),
    };
    let addresses = match target.host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, target.port)],
        Err(_) => lookups
            .lookup(&target.host, target.port, &deadline)
            .map_err(|error| late(error, "the host name lookup"))?
            .map_err(|error| describe(&error.into()))?,
    };
    connect_each(&addresses, deadline, |address, deadline| {
        connect(address, tls.as_ref(), &target.redis, deadline)
    })
    .map_err(|error| {
        if error.is_timeout() {
            format!("connection timed out: the TCP connect, TLS handshake and setup commands did not finish within {timeout:?}")
        } else {
            describe(&error)
        }
    })
}

/// Try `addresses` in turn until one connects. The first gets `first`, which
/// also paid for reading trust and the lookup; each later one gets a fresh
/// deadline with the same budget. Only a failure to reach or set up an address
/// (an I/O error: a refused or timed-out connect, a TLS failure, a server that
/// stopped answering) moves on to the next one. An answer such as a rejected
/// password is returned at once, as libpq stops at an authentication failure,
/// so a later address cannot hide it.
fn connect_each<C>(
    addresses: &[SocketAddr],
    first: Deadline,
    mut connect: impl FnMut(SocketAddr, Deadline) -> redis::RedisResult<C>,
) -> redis::RedisResult<C> {
    let mut last_error = None;
    for (index, address) in addresses.iter().enumerate() {
        let deadline = if index == 0 {
            first
        } else {
            Deadline::after(first.budget())
        };
        match connect(*address, deadline) {
            Ok(connection) => return Ok(connection),
            Err(error) if error.is_io_error() => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "the host name has no addresses").into()
    }))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A result computed once on a helper thread and shared by every caller that
/// waits for it, each until its own deadline. A caller that gives up leaves the
/// helper running; it cannot be interrupted, but it holds only its own thread.
struct Flight<T> {
    result: Mutex<Option<T>>,
    done: Condvar,
}

impl<T: Clone> Flight<T> {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            done: Condvar::new(),
        }
    }

    fn finish(&self, value: T) {
        *lock(&self.result) = Some(value);
        self.done.notify_all();
    }

    /// The result, or a timeout error if `deadline` comes first.
    fn wait(&self, deadline: &Deadline, wait: Wait) -> io::Result<T> {
        let mut result = lock(&self.result);
        loop {
            if let Some(value) = &*result {
                return Ok(value.clone());
            }
            let left = deadline.remaining(wait)?;
            let (next, waited) = self
                .done
                .wait_timeout(result, clock::os_wait(left))
                .unwrap_or_else(PoisonError::into_inner);
            result = next;
            if waited.timed_out() && result.is_none() {
                if let Some(error) = clock::os_timeout() {
                    return Err(error);
                }
            }
        }
    }
}

type Resolve = Box<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync>;
type Resolved = Result<Vec<SocketAddr>, (io::ErrorKind, String)>;
/// The lookup running for each host name and port.
type Flights = HashMap<(String, u16), Arc<Flight<Resolved>>>;

/// Host name lookups. The system resolver cannot be interrupted, so a lookup
/// runs on a helper thread and callers wait for it until their deadlines.
/// Concurrent lookups of the same name share one helper: while a resolver is
/// stalled, retries wait for the lookup already running rather than starting
/// a thread each. A finished lookup is not cached.
struct Lookups {
    resolve: Resolve,
    flights: Mutex<Flights>,
}

static LOOKUPS: LazyLock<Lookups> = LazyLock::new(|| {
    Lookups::new(Box::new(|host, port| {
        (host, port).to_socket_addrs().map(Iterator::collect)
    }))
});

impl Lookups {
    fn new(resolve: Resolve) -> Self {
        Self {
            resolve,
            flights: Mutex::new(HashMap::new()),
        }
    }

    /// `host`'s addresses, or the resolver's error, if the lookup finishes
    /// before `deadline`; otherwise a timeout error.
    fn lookup(
        &'static self,
        host: &str,
        port: u16,
        deadline: &Deadline,
    ) -> io::Result<io::Result<Vec<SocketAddr>>> {
        let flight = {
            let mut flights = lock(&self.flights);
            let key = (host.to_string(), port);
            match flights.get(&key) {
                Some(flight) => Arc::clone(flight),
                None => {
                    let flight = Arc::new(Flight::new());
                    let shared = Arc::clone(&flight);
                    let (name, port) = key.clone();
                    std::thread::Builder::new()
                        .name("ntnt-redis-lookup".into())
                        .spawn(move || {
                            let resolved = (self.resolve)(&name, port)
                                .map_err(|error| (error.kind(), error.to_string()));
                            // Later callers start a fresh lookup.
                            let key = (name, port);
                            let mut flights = lock(&self.flights);
                            if flights.get(&key).is_some_and(|f| Arc::ptr_eq(f, &shared)) {
                                flights.remove(&key);
                            }
                            drop(flights);
                            shared.finish(resolved);
                        })?;
                    flights.insert(key, Arc::clone(&flight));
                    flight
                }
            }
        };
        let resolved = flight.wait(deadline, Wait::Lookup)?;
        Ok(resolved.map_err(|(kind, message)| io::Error::new(kind, message)))
    }
}

type LoadRoots = Box<dyn Fn() -> Result<Arc<rustls::RootCertStore>, String> + Send + Sync>;
type Config = Result<Arc<rustls::ClientConfig>, String>;

/// The TLS configuration for `rediss://` and `valkeys://`: exactly the host CA
/// store, read once per process by a single loader thread (restart after
/// changing it). Connections wait for the read until their deadlines, so a
/// slow or stalled read fails them instead of hanging them.
struct Trust {
    load: LoadRoots,
    loader: Mutex<Option<Arc<Flight<Config>>>>,
}

static TRUST: LazyLock<Trust> = LazyLock::new(|| {
    Trust::new(Box::new(|| {
        crate::stdlib::tls_trust::host_trust().map(|trust| Arc::clone(&trust.roots))
    }))
});

impl Trust {
    fn new(load: LoadRoots) -> Self {
        Self {
            load,
            loader: Mutex::new(None),
        }
    }

    /// The configuration, or a setup error such as an unusable CA store, if the
    /// store is read by `deadline`; otherwise a timeout error.
    fn config(&'static self, deadline: &Deadline) -> io::Result<Config> {
        let flight = {
            let mut loader = lock(&self.loader);
            match &*loader {
                Some(flight) => Arc::clone(flight),
                None => {
                    let flight = Arc::new(Flight::new());
                    let shared = Arc::clone(&flight);
                    std::thread::Builder::new()
                        .name("ntnt-redis-trust".into())
                        .spawn(move || shared.finish((self.load)().map(tls_config)))?;
                    *loader = Some(Arc::clone(&flight));
                    flight
                }
            }
        };
        flight.wait(deadline, Wait::Trust)
    }
}

/// Verification against exactly `roots`, with the host name checked.
fn tls_config(roots: Arc<rustls::RootCertStore>) -> Arc<rustls::ClientConfig> {
    crate::stdlib::tls_trust::ensure_default_rustls_provider();
    Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// The connect deadline (see [`open`]) for callers that set none of their own:
/// `std/kv` `open`, the job store and the auth session store. Each step of a
/// connection waits one round trip: a few milliseconds inside a region, a few
/// hundred milliseconds across continents. So 10 seconds fails only a server
/// that has stopped answering, while bounding how long a request that needs
/// the auth store waits for one.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The deadline for connections whose caller sets none: [`CONNECT_TIMEOUT`],
/// or in unit tests a shorter one set for the current thread.
pub(crate) fn default_connect_timeout() -> Duration {
    #[cfg(test)]
    if let Some(timeout) = TEST_CONNECT_TIMEOUT.with(std::cell::Cell::get) {
        return timeout;
    }
    CONNECT_TIMEOUT
}

#[cfg(test)]
thread_local! {
    static TEST_CONNECT_TIMEOUT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

/// Run `f` with `timeout` as this thread's [`default_connect_timeout`], so a
/// test that must hit the default deadline need not wait the full 10 seconds.
#[cfg(test)]
pub(crate) fn with_default_connect_timeout<T>(timeout: Duration, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_CONNECT_TIMEOUT.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(TEST_CONNECT_TIMEOUT.with(|cell| cell.replace(Some(timeout))));
    f()
}

/// A Redis error as a sentence; TLS certificate failures get specific advice.
pub(crate) fn describe(error: &redis::RedisError) -> String {
    // RedisError keeps the handshake's io::Error private (no `source`), so the
    // rustls certificate error is recognized by its display text: the io::Error
    // shows the wrapped `rustls::Error`, "invalid peer certificate: <reason>".
    let text = error.to_string();
    let Some(reason) = text.strip_prefix("invalid peer certificate: ") else {
        return text;
    };
    let is = |prefixes: &[&str]| prefixes.iter().any(|prefix| reason.starts_with(prefix));
    if is(&["NotValidForName", "certificate not valid for name"]) {
        "TLS: the server certificate is not valid for the host name in the URL."
    } else if is(&["UnknownIssuer", "BadSignature"]) {
        "TLS: the server certificate is not issued by a CA in the host CA store (set SSL_CERT_FILE or SSL_CERT_DIR for a private CA)."
    } else if is(&[
        "Expired",
        "certificate expired",
        "NotValidYet",
        "certificate not valid yet",
    ]) {
        "TLS: the server certificate is expired or not yet valid."
    } else {
        "TLS: the server certificate was rejected."
    }
    .to_string()
}

#[cfg(test)]
#[path = "redis_tls_tests.rs"]
mod connect_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemes_map_valkey_to_redis_names() {
        for (url, normalized, backend) in [
            ("redis://h:6379/0", "redis://h:6379/0", "redis"),
            ("rediss://h:6380/0", "rediss://h:6380/0", "redis"),
            ("valkey://h:6379/0", "redis://h:6379/0", "valkey"),
            ("valkeys://h:6380/0", "rediss://h:6380/0", "valkey"),
        ] {
            assert!(is_redis_url(url), "{url}");
            assert_eq!(normalize(url), normalized);
            assert_eq!(backend_name(url), backend);
        }
        for other in [
            "sqlite:./kv.db",
            "./kv.db",
            ":memory:",
            "redis:/h",
            "unix:///tmp/r.sock",
        ] {
            assert!(!is_redis_url(other), "{other}");
            assert_eq!(normalize(other), other);
        }
    }

    #[test]
    fn tls_schemes_verify_the_url_host_and_plain_schemes_do_not() {
        for (url, name) in [
            ("rediss://127.0.0.1:6380/0", "127.0.0.1"),
            ("valkeys://cache.example.test:6380/0", "cache.example.test"),
            ("rediss://[::1]:6380/0", "::1"),
        ] {
            let target = parse(url).unwrap();
            let expected = rustls::pki_types::ServerName::try_from(name).unwrap();
            assert_eq!(target.tls, Some(expected), "{url}");
        }
        for url in ["redis://127.0.0.1:6379/0", "valkey://cache.example.test/0"] {
            assert!(parse(url).unwrap().tls.is_none(), "{url}");
        }
    }

    #[test]
    fn insecure_tls_is_rejected_before_connecting() {
        for url in [
            "rediss://127.0.0.1:6380/#insecure",
            "valkeys://:secret@127.0.0.1:6380/0#insecure",
        ] {
            let Err(error) = parse(url) else {
                panic!("{url} was accepted")
            };
            assert!(error.contains("#insecure"), "{url}: {error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn invalid_urls_are_not_echoed() {
        for url in [
            "rediss://:hunter2@/0",
            "redis://:hunter2@h:notaport/0",
            "valkeys://:hunter2@h/notadb",
        ] {
            let Err(error) = parse(url) else {
                panic!("{url} was accepted")
            };
            assert!(!error.contains("hunter2"), "{url}: {error}");
        }
    }

    /// The error a rustls handshake failure becomes on a Redis connection.
    fn handshake_error(error: rustls::Error) -> redis::RedisError {
        redis::RedisError::from(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }

    #[test]
    fn certificate_failures_are_described() {
        use rustls::pki_types::{ServerName, UnixTime};
        use rustls::CertificateError as Certificate;
        let certificate =
            |error| describe(&handshake_error(rustls::Error::InvalidCertificate(error)));
        let name = ServerName::try_from("127.0.0.1").unwrap();
        for wrong_name in [
            Certificate::NotValidForName,
            Certificate::NotValidForNameContext {
                expected: name,
                presented: vec!["DnsName(\"redis.example.test\")".into()],
            },
        ] {
            assert!(certificate(wrong_name).contains("not valid for the host name"));
        }
        for untrusted in [Certificate::UnknownIssuer, Certificate::BadSignature] {
            assert!(certificate(untrusted).contains("not issued by a CA in the host CA store"));
        }
        let time = UnixTime::since_unix_epoch(std::time::Duration::from_secs(2_000_000_000));
        let earlier = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_000_000_000));
        for stale in [
            Certificate::Expired,
            Certificate::ExpiredContext {
                time,
                not_after: earlier,
            },
            Certificate::NotValidYet,
            Certificate::NotValidYetContext {
                time: earlier,
                not_before: time,
            },
        ] {
            assert!(certificate(stale).contains("expired or not yet valid"));
        }
        assert!(certificate(Certificate::Revoked).contains("was rejected"));
        // Anything else keeps the driver's own message.
        let alert = handshake_error(rustls::Error::AlertReceived(
            rustls::AlertDescription::HandshakeFailure,
        ));
        assert_eq!(describe(&alert), alert.to_string());
        let refused =
            redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert_eq!(describe(&refused), refused.to_string());
    }

    #[test]
    fn connections_without_their_own_deadline_get_ten_seconds() {
        assert_eq!(default_connect_timeout(), Duration::from_secs(10));
        let short = Duration::from_millis(5);
        assert_eq!(
            with_default_connect_timeout(short, default_connect_timeout),
            short
        );
        assert_eq!(default_connect_timeout(), Duration::from_secs(10));
    }
}
