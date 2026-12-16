//! A Redis/Valkey stand-in for unit tests of connection and command deadlines.
//! Each connection is served, stalled or answered a byte at a time at a chosen
//! point, and the server reports what happened in order, so a test waits for
//! events, never durations.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Only a hang reaches this; every exchange with the stand-in takes milliseconds.
pub(crate) const HANG_GUARD: Duration = Duration::from_secs(60);

/// What the stand-in does with one connection.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Plan {
    /// Answer commands: PING, GET (always nil), SCAN (always empty), QUIT
    /// (then close) and `+OK` for anything else.
    Serve,
    /// Read the client's first bytes (a TLS ClientHello) and never answer.
    StallHandshake,
    /// Complete TLS when the stand-in has a certificate, read the first command
    /// (a connection setup command) and never answer it.
    StallSetup,
    /// Answer the setup commands, then read the next command and never answer
    /// it ([`Event::Holding`]).
    StallCommand,
    /// Send a reply one byte per [`StandIn::gate`] release ([`Event::Trickling`]):
    /// to the setup commands, or with `after_setup` to the first command after
    /// them. `reply` is sent once and the connection is then served; `None`
    /// sends a simple string that never ends.
    Trickle {
        after_setup: bool,
        reply: Option<&'static [u8]>,
    },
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
    /// After its setup commands, connection `connection` sent `command` (upper
    /// case) and got no answer.
    Holding { connection: usize, command: String },
    /// Connection `connection` sent `command` and is being answered a byte at a
    /// time.
    Trickling { connection: usize, command: String },
    /// The trickle on connection `connection` stopped after `sent` bytes: its
    /// reply was complete, or the test dropped the gate. `closed_by_client`: the
    /// client then closed the connection before sending anything else.
    Trickled {
        connection: usize,
        sent: usize,
        closed_by_client: bool,
    },
    /// The client closed stalled connection `connection`: it gave up.
    ClosedByClient { connection: usize },
    /// The stand-in closed stalled connection `connection` on release.
    Released { connection: usize },
    /// Served connection `connection` ended after these commands (upper case).
    /// `server_name` is the TLS server name (SNI) the client sent.
    Served {
        connection: usize,
        commands: Vec<String>,
        server_name: Option<String>,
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

    /// Send the client one raw byte that does not complete an answer (the
    /// start of a reply or of a TLS record), waking a read waiting for one.
    pub(crate) fn send(&self, byte: u8) {
        let _ = (&self.stream).write_all(&[byte]);
    }
}

pub(crate) struct StandIn {
    pub(crate) port: u16,
    events: mpsc::Receiver<Event>,
    gate: Option<mpsc::Sender<()>>,
}

impl StandIn {
    /// The next event, in the order the stand-in saw them.
    pub(crate) fn next(&self) -> Event {
        self.events
            .recv_timeout(HANG_GUARD)
            .unwrap_or_else(|error| panic!("the Redis stand-in reported nothing: {error}"))
    }

    /// Releases one byte of a [`Plan::Trickle`] reply per send. Dropping it
    /// (and any clones) ends a trickle that has not finished its reply.
    pub(crate) fn gate(&mut self) -> mpsc::Sender<()> {
        self.gate
            .take()
            .expect("the trickle gate was already taken")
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
    let (gate, releases) = mpsc::channel();
    let releases = Arc::new(Mutex::new(releases));
    std::thread::spawn(move || {
        for (connection, stream) in listener.incoming().enumerate() {
            let Ok(stream) = stream else { continue };
            let plan = plans[connection.min(plans.len() - 1)];
            let (tls, report) = (tls.clone(), report.clone());
            let releases = Arc::clone(&releases);
            std::thread::spawn(move || run(connection, plan, stream, tls, report, releases));
        }
    });
    StandIn {
        port,
        events,
        gate: Some(gate),
    }
}

/// A server certificate for `127.0.0.1` from a throwaway CA: the server
/// configuration and the CA certificate a client must trust.
pub(crate) fn tls_identity() -> (
    Arc<rustls::ServerConfig>,
    rustls::pki_types::CertificateDer<'static>,
) {
    tls_identity_for("127.0.0.1")
}

/// A server certificate for `name` (a host name or an IP address) from a
/// throwaway CA, as [`tls_identity`].
pub(crate) fn tls_identity_for(
    name: &str,
) -> (
    Arc<rustls::ServerConfig>,
    rustls::pki_types::CertificateDer<'static>,
) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec![name.to_string()])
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

/// Commands a client sends while setting a connection up.
fn is_setup(command: &str) -> bool {
    matches!(command, "CLIENT" | "AUTH" | "SELECT" | "HELLO")
}

fn run(
    connection: usize,
    plan: Plan,
    stream: TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    report: mpsc::Sender<Event>,
    releases: Arc<Mutex<mpsc::Receiver<()>>>,
) {
    let released = Arc::new(AtomicBool::new(false));
    let release = Release {
        stream: stream.try_clone().unwrap(),
        released: Arc::clone(&released),
    };
    let (transport, server_name): (Box<dyn Transport>, _) = match (plan, tls) {
        (Plan::StallHandshake, _) | (_, None) => (Box::new(stream), None),
        (_, Some(config)) => {
            let mut tls =
                rustls::StreamOwned::new(rustls::ServerConnection::new(config).unwrap(), stream);
            // Finish the handshake first, so the client's server name is known.
            while tls.conn.is_handshaking() {
                if tls.conn.complete_io(&mut tls.sock).is_err() {
                    let _ = report.send(Event::ClosedByClient { connection });
                    return;
                }
            }
            let name = tls.conn.server_name().map(str::to_string);
            (Box::new(tls), name)
        }
    };
    let mut reader = BufReader::new(transport);
    match plan {
        Plan::Serve => {
            let mut commands = Vec::new();
            serve(&mut reader, &mut commands);
            // Closed before it is reported, so the report means the connection is gone.
            drop(reader);
            let _ = report.send(Event::Served {
                connection,
                commands,
                server_name,
            });
            return;
        }
        Plan::StallCommand => {
            let Some(command) = serve_setup(&mut reader) else {
                let _ = report.send(Event::ClosedByClient { connection });
                return;
            };
            let _ = report.send(Event::Holding {
                connection,
                command,
            });
        }
        Plan::Trickle { after_setup, reply } => {
            let command = if after_setup {
                serve_setup(&mut reader)
            } else {
                read_command(&mut reader)
            };
            let Some(command) = command else {
                let _ = report.send(Event::ClosedByClient { connection });
                return;
            };
            let _ = report.send(Event::Trickling {
                connection,
                command,
            });
            let releases = releases.lock().unwrap();
            let mut sent = 0;
            let mut bytes = reply.unwrap_or(b"+").iter().copied();
            // One byte per release: '+' then 'x' forever when the reply never ends.
            while releases.recv().is_ok() {
                let byte = match (bytes.next(), reply) {
                    (Some(byte), _) => byte,
                    (None, None) => b'x',
                    (None, Some(_)) => break,
                };
                let flushed =
                    reader.get_mut().write_all(&[byte]).is_ok() && reader.get_mut().flush().is_ok();
                if !flushed {
                    break;
                }
                sent += 1;
                if reply.is_some_and(|reply| sent == reply.len()) {
                    break;
                }
            }
            drop(releases);
            let mut commands = Vec::new();
            if reply.is_some_and(|reply| sent == reply.len()) {
                let _ = report.send(Event::Trickled {
                    connection,
                    sent,
                    closed_by_client: false,
                });
                serve(&mut reader, &mut commands);
                drop(reader);
                let _ = report.send(Event::Served {
                    connection,
                    commands,
                    server_name,
                });
            } else {
                // The gate was dropped: the client had given up and must have
                // closed the connection. Skip any commands it had already sent
                // (the rest of a setup pipeline) and wait for the close.
                let _ = release.stream.set_read_timeout(Some(HANG_GUARD));
                let mut rest = [0u8; 4096];
                let closed_by_client = loop {
                    match reader.read(&mut rest) {
                        Ok(0) => break true,
                        Ok(_) => continue,
                        Err(error) => {
                            break !matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            )
                        }
                    }
                };
                drop(reader);
                let _ = report.send(Event::Trickled {
                    connection,
                    sent,
                    closed_by_client,
                });
            }
            return;
        }
        Plan::StallHandshake | Plan::StallSetup => {
            // Over TLS the handshake is already complete.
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
        }
    }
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

/// Answer setup commands with `+OK`; the name of the first other command, or
/// `None` if the client closed first.
fn serve_setup(reader: &mut BufReader<Box<dyn Transport>>) -> Option<String> {
    loop {
        let name = read_command(reader)?;
        if !is_setup(&name) {
            return Some(name);
        }
        reader.get_mut().write_all(b"+OK\r\n").ok()?;
    }
}

/// Answer RESP commands until the client closes or sends QUIT.
fn serve(reader: &mut BufReader<Box<dyn Transport>>, commands: &mut Vec<String>) {
    while let Some(name) = read_command(reader) {
        let reply: &[u8] = match name.as_str() {
            "PING" => b"+PONG\r\n",
            "GET" => b"$-1\r\n",
            "SCAN" => b"*2\r\n$1\r\n0\r\n*0\r\n",
            _ => b"+OK\r\n",
        };
        let quit = name == "QUIT";
        commands.push(name);
        if reader.get_mut().write_all(reply).is_err() || quit {
            break;
        }
    }
}

/// The name of the next RESP command, upper case; `None` at the end of input.
fn read_command(reader: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    reader.read_line(&mut line).ok().filter(|n| *n > 0)?;
    let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
    let mut name = None;
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let length: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
        let mut word = vec![0u8; length + 2];
        reader.read_exact(&mut word).ok()?;
        word.truncate(length);
        name.get_or_insert_with(|| String::from_utf8_lossy(&word).to_ascii_uppercase());
    }
    name
}
