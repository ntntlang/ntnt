//! A Redis/Valkey stand-in for unit tests of connection deadlines. Each
//! connection is either served or stalled at a chosen point, and the server
//! reports what happened in order, so a test waits for events, never durations.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// Only a hang reaches this; every exchange with the stand-in takes milliseconds.
pub(crate) const HANG_GUARD: Duration = Duration::from_secs(60);

// Prevent a paused Tokio clock from auto-advancing during real socket I/O.
pub(crate) async fn controlled(test: impl std::future::Future<Output = ()>) {
    let (_done, wait) = mpsc::channel::<()>();
    let guard = tokio::task::spawn_blocking(move || wait.recv_timeout(HANG_GUARD));
    tokio::select! {
        _ = guard => panic!("Redis fixture stalled"),
        _ = test => (),
    }
}

pub(crate) async fn commands(peer: &mut (impl tokio::io::AsyncRead + Unpin), expected: &[&str]) {
    let mut decoder = Default::default();
    for name in expected {
        let frame = redis::parse_redis_value_async(&mut decoder, peer)
            .await
            .unwrap();
        let args: Vec<String> = redis::from_redis_value(&frame).unwrap();
        assert_eq!(args[0], *name);
    }
}

// Dropping a stream with unread reply bytes can reset TCP. Rustls also
// reports an unannounced close as UnexpectedEof rather than Ok(0).
pub(crate) async fn closed(peer: &mut (impl tokio::io::AsyncRead + Unpin)) {
    use std::io::ErrorKind;
    use tokio::io::AsyncReadExt;
    match peer.read(&mut [0]).await {
        Ok(0) => (),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
            ) => {}
        result => panic!("expected close without another command, got {result:?}"),
    }
}

/// What the stand-in does with one connection.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Plan {
    /// Answer commands: PING, GET (always nil), SCAN (always empty), QUIT
    /// (then close) and `+OK` for anything else.
    Serve,
    /// A compatible, marked queue during configuration.
    Queue,
    /// Record the first SET but close instead of acknowledging it.
    LoseSetReply,
    /// A malformed frame is a transport failure; a complete error is not.
    MalformedGet,
    RejectGet,
    DenyFirstRead,
    /// Queueing error hides the subsequent loss of the EXEC reply in redis-rs.
    RejectSetLoseExec,
    LoseDelReply,
    RejectSet,
    InvalidControlReply,
    /// SCAN returns one job, whose GET either misses or loses its reply.
    ListKey {
        lose: bool,
    },
    /// Hold the first setup reply until the test allows setup to succeed.
    PauseSetup,
    /// Read the client's first bytes (a TLS ClientHello) and never answer.
    StallHandshake,
    /// Complete TLS when the stand-in has a certificate, read the first command
    /// (a connection setup command) and never answer it.
    StallSetup,
}

#[derive(Debug)]
pub(crate) enum Event {
    /// Connection `connection` sent `first` (0x16 starts a TLS record, `*` a
    /// RESP command) and got no answer. `release` closes it from the server.
    Stalled {
        connection: usize,
        first: u8,
        release: Release,
    },
    /// The client closed stalled connection `connection`: it gave up.
    ClosedByClient { connection: usize },
    /// The stand-in closed stalled connection `connection` on release.
    Released { connection: usize },
    Paused {
        connection: usize,
        resume: mpsc::Sender<()>,
    },
    /// Uppercase commands on the closed connection, including the database for SELECT.
    Served {
        connection: usize,
        commands: Vec<String>,
    },
}

/// Closes a stalled connection from the server side.
#[derive(Debug)]
pub(crate) struct Release {
    stream: TcpStream,
    released: Arc<AtomicBool>,
}

impl Release {
    pub(crate) fn close(self) {
        self.released.store(true, Ordering::SeqCst);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

pub(crate) struct StandIn {
    pub(crate) port: u16,
    events: mpsc::Receiver<Event>,
}

impl StandIn {
    /// The next event, in the order the stand-in saw them.
    pub(crate) fn next(&self) -> Event {
        self.events
            .recv_timeout(HANG_GUARD)
            .unwrap_or_else(|error| panic!("the Redis stand-in reported nothing: {error}"))
    }
}

/// Start a stand-in on a loopback port it picks itself. Connection `n` follows
/// `plans[n]`; later connections follow the last plan. With `tls`, every
/// connection is TLS (a [`Plan::StallHandshake`] connection never gets that far).
pub(crate) fn start(plans: Vec<Plan>, tls: Option<Arc<rustls::ServerConfig>>) -> StandIn {
    assert!(!plans.is_empty(), "the stand-in needs a plan");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (report, events) = mpsc::channel();
    std::thread::spawn(move || {
        for (connection, stream) in listener.incoming().enumerate() {
            let Ok(stream) = stream else { continue };
            let plan = plans[connection.min(plans.len() - 1)];
            let (tls, report) = (tls.clone(), report.clone());
            std::thread::spawn(move || run(connection, plan, stream, tls, report));
        }
    });
    StandIn { port, events }
}

/// A server certificate for `127.0.0.1` and `redis.test` from a throwaway CA: the server
/// configuration and the CA certificate a client must trust.
pub(crate) fn tls_identity() -> (
    Arc<rustls::ServerConfig>,
    rustls::pki_types::CertificateDer<'static>,
) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".to_string(), "redis.test".to_string()])
        .unwrap()
        .signed_by(&leaf_key, &ca, &ca_key)
        .unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
    )
    .unwrap();
    (Arc::new(config), ca.der().clone())
}

trait Transport: Read + Write + Send {}
impl<T: Read + Write + Send> Transport for T {}

fn run(
    connection: usize,
    plan: Plan,
    stream: TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    report: mpsc::Sender<Event>,
) {
    let released = Arc::new(AtomicBool::new(false));
    let release = Release {
        stream: stream.try_clone().unwrap(),
        released: Arc::clone(&released),
    };
    let transport: Box<dyn Transport> = match (plan, tls) {
        (Plan::StallHandshake, _) | (_, None) => Box::new(stream),
        (_, Some(config)) => Box::new(rustls::StreamOwned::new(
            rustls::ServerConnection::new(config).unwrap(),
            stream,
        )),
    };
    let mut reader = BufReader::new(transport);
    if !matches!(plan, Plan::StallHandshake | Plan::StallSetup) {
        if let Plan::PauseSetup = plan {
            let (resume, gate) = mpsc::channel();
            if !matches!(reader.fill_buf(), Ok(bytes) if !bytes.is_empty())
                || report.send(Event::Paused { connection, resume }).is_err()
                || gate.recv_timeout(HANG_GUARD).is_err()
            {
                return;
            }
        }
        drop(release); // No extra socket owner when reporting a completed connection.
        let commands = serve(&mut reader, plan);
        // Closed before it is reported, so the report means the connection is gone.
        drop(reader);
        let _ = report.send(Event::Served {
            connection,
            commands,
        });
        return;
    }
    // Over TLS this read completes the handshake first.
    let mut first = [0u8; 1];
    if reader.read_exact(&mut first).is_err() {
        let _ = report.send(Event::ClosedByClient { connection });
        return;
    }
    let _ = report.send(Event::Stalled {
        connection,
        first: first[0],
        release,
    });
    // Never answer: read until the client gives up or the test releases it.
    let mut sink = [0u8; 4096];
    while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
    drop(reader);
    let _ = report.send(if released.load(Ordering::SeqCst) {
        Event::Released { connection }
    } else {
        Event::ClosedByClient { connection }
    });
}

/// Answer RESP commands until disconnect, QUIT or the selected reply loss.
fn serve(reader: &mut BufReader<Box<dyn Transport>>, plan: Plan) -> Vec<String> {
    let mut commands = Vec::new();
    let mut deny = matches!(plan, Plan::DenyFirstRead);
    while let Some(name) = read_command(reader) {
        let reply: &[u8] = match name.as_str() {
            "PING" => b"+PONG\r\n",
            "TYPE" if matches!(plan, Plan::LoseSetReply | Plan::RejectSetLoseExec) => b"+none\r\n",
            "SET" if matches!(plan, Plan::RejectSetLoseExec) => b"-ERR queue rejected\r\n",
            "EVAL" if matches!(plan, Plan::Queue) => b":1\r\n",
            "GET" if matches!(plan, Plan::Queue) => b"$12\r\nntnt-jobs-v1\r\n",
            "PTTL" if matches!(plan, Plan::Queue) => b":-1\r\n",
            "GET" if std::mem::take(&mut deny) => b"-NOPERM denied\r\n",
            "TIME" if matches!(plan, Plan::DenyFirstRead) => b"*2\r\n$3\r\n100\r\n$1\r\n0\r\n",
            "GET" if matches!(plan, Plan::MalformedGet) => b"?invalid\r\n",
            "GET" if matches!(plan, Plan::RejectGet) => b"-WRONGTYPE expected a string\r\n",
            "SET" | "DEL" if matches!(plan, Plan::InvalidControlReply) => b"+unexpected\r\n",
            "SET" if matches!(plan, Plan::RejectSet) => b"-NOPERM denied\r\n",
            "SCAN" if matches!(plan, Plan::ListKey { .. }) => {
                b"*2\r\n$1\r\n0\r\n*1\r\n$11\r\njobs:data:x\r\n"
            }
            "GET" => b"$-1\r\n",
            "SCAN" => b"*2\r\n$1\r\n0\r\n*0\r\n",
            _ => b"+OK\r\n",
        };
        let quit = name == "QUIT";
        let lose_reply = matches!(
            (plan, name.as_str()),
            (Plan::LoseSetReply, "SET")
                | (Plan::RejectSetLoseExec, "EXEC")
                | (Plan::LoseDelReply, "DEL")
                | (Plan::ListKey { lose: true }, "GET")
        );
        commands.push(name);
        if lose_reply {
            break;
        }
        if reader.get_mut().write_all(reply).is_err() || quit {
            break;
        }
    }
    commands
}

/// Trace only the command name and, for SELECT, its numeric database.
/// Never record credentials, keys or values from other commands.
pub(crate) fn read_command(reader: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    reader.read_line(&mut line).ok().filter(|n| *n > 0)?;
    let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
    let mut name = None;
    for index in 0..count {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let length: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
        let mut word = vec![0u8; length + 2];
        reader.read_exact(&mut word).ok()?;
        word.truncate(length);
        if index == 0 {
            name = Some(String::from_utf8_lossy(&word).to_ascii_uppercase());
        } else if index == 1 && count == 2 && name.as_deref() == Some("SELECT") {
            let db = std::str::from_utf8(&word).ok()?.parse::<u32>().ok()?;
            name = Some(format!("SELECT {db}"));
        }
    }
    name
}
