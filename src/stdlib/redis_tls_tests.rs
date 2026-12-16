//! Connection and command deadlines against the Redis stand-in. Tests that
//! must hit a deadline either use a stand-in that never answers, so a real
//! timer can only end the wait one way, or run on the test clock
//! ([`clock::controlled`]), which moves only at the waits a test chooses while
//! every OS wait lasts up to the hang guard.
use super::*;
use crate::stdlib::redis_io::COMMAND_TIMEOUT;
use crate::stdlib::redis_test_server::{self as stand_in, Event, Plan, HANG_GUARD};
use redis::ConnectionLike;
use rustls::pki_types::CertificateDer;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

/// A stand-in that never answers is hit by a deadline of any length; this one
/// leaves the steps before the stall at least 10x the time they normally take.
const DEADLINE: Duration = Duration::from_secs(1);
/// A budget on the test clock, which moves [`STEP`] at each chosen wait.
const BUDGET: Duration = Duration::from_secs(10);
const STEP: Duration = Duration::from_secs(1);

fn lookups(
    resolve: impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
) -> &'static Lookups {
    Box::leak(Box::new(Lookups::new(Box::new(resolve))))
}

fn no_lookups() -> &'static Lookups {
    lookups(|host, _| panic!("{host} was looked up"))
}

/// Trust exactly `roots`.
fn trust(roots: Vec<CertificateDer<'static>>) -> &'static Trust {
    Box::leak(Box::new(Trust::new(Box::new(move || {
        let mut store = rustls::RootCertStore::empty();
        for root in &roots {
            store.add(root.clone()).map_err(|error| error.to_string())?;
        }
        Ok(Arc::new(store))
    }))))
}

/// [`trust`], already read: a test of a later step cannot be decided by the
/// loader thread's start.
fn loaded(trust: &'static Trust) -> &'static Trust {
    frozen(|| trust.config(&Deadline::after(BUDGET)))
        .unwrap()
        .unwrap();
    trust
}

fn no_trust() -> &'static Trust {
    Box::leak(Box::new(Trust::new(Box::new(|| {
        panic!("a plaintext URL loads no trust")
    }))))
}

fn open_url(
    url: &str,
    timeout: Duration,
    lookups: &'static Lookups,
    trust: &'static Trust,
) -> Result<Connection, String> {
    open_with(
        &parse(url).unwrap(),
        timeout,
        lookups,
        trust,
        Connection::open,
    )
}

/// Run `f` on another thread, so a missing deadline fails the test at the hang
/// guard instead of hanging it.
fn in_background<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(f());
    });
    result
}

fn finished<T>(result: mpsc::Receiver<T>) -> T {
    result
        .recv_timeout(HANG_GUARD)
        .unwrap_or_else(|_| panic!("still waiting at the hang guard: no deadline ended the wait"))
}

/// A test clock that never moves: no deadline can pass while it is in use.
fn frozen<T>(f: impl FnOnce() -> T) -> T {
    clock::controlled(|_| Duration::ZERO, f)
}

/// A test clock that moves [`STEP`] before every socket read and releases one
/// byte of a trickled reply there, so the reply arrives a byte per read.
fn trickling<T>(gate: mpsc::Sender<()>, f: impl FnOnce() -> T) -> T {
    clock::controlled(
        move |wait| {
            if wait != Wait::Read {
                return Duration::ZERO;
            }
            let _ = gate.send(());
            STEP
        },
        f,
    )
}

/// Run `attempt` in the background on a test clock that stands still until
/// `started` is signalled, then reaches [`DEADLINE`] at the next read. No
/// runner pause before that signal can end the attempt; a read already waiting
/// reaches the clock once the stand-in sends it a byte that is not an answer.
fn frozen_until<T: Send + 'static>(
    started: mpsc::Receiver<()>,
    attempt: impl FnOnce() -> T + Send + 'static,
) -> mpsc::Receiver<T> {
    in_background(move || {
        let mut moving = false;
        clock::controlled(
            move |wait| {
                if wait != Wait::Read {
                    return Duration::ZERO;
                }
                moving = moving || started.try_recv().is_ok();
                if moving {
                    DEADLINE
                } else {
                    Duration::ZERO
                }
            },
            attempt,
        )
    })
}

fn ping(connection: &mut Connection) -> redis::RedisResult<String> {
    redis::cmd("PING").query::<String>(connection)
}

fn assert_closed_by_client(server: &stand_in::StandIn) {
    let event = server.next();
    assert!(matches!(event, Event::ClosedByClient { .. }), "{event:?}");
}

/// The deadline covers a TLS handshake the server never answers. The test
/// clock stands still until the ClientHello has arrived, so no runner pause
/// before it can end the attempt in the TCP connect instead.
#[test]
fn the_connect_deadline_covers_a_stalled_tls_handshake() {
    let server = stand_in::start(vec![Plan::StallHandshake], None);
    let url = format!("rediss://127.0.0.1:{}/0", server.port);
    let roots = loaded(trust(vec![]));
    let (start, started) = mpsc::channel();
    let attempt = frozen_until(started, move || {
        open_url(&url, DEADLINE, no_lookups(), roots).map(|_| ())
    });
    // A TLS record (the ClientHello) arrived: TCP is done, TLS is stalled.
    let release = match server.next() {
        Event::Stalled {
            first: 0x16,
            release,
            ..
        } => release,
        event => panic!("{event:?}"),
    };
    start.send(()).unwrap();
    // The first byte of a handshake record header wakes the waiting read.
    release.send(0x16);
    let error = finished(attempt).unwrap_err();
    assert!(error.contains("did not finish within 1s"), "{error}");
    // The abandoned attempt is closed, not left open.
    assert_closed_by_client(&server);
    drop(release);
}

/// The deadline still covers the setup commands once the TLS handshake is done.
/// The test clock stands still through the TCP connect and the handshake, so
/// no runner pause can end the attempt there, and starts moving only once the
/// stand-in has a setup command inside TLS: the next read then reaches the
/// deadline, in the setup reply.
#[test]
fn the_connect_deadline_covers_setup_commands_after_the_tls_handshake() {
    let (config, ca) = stand_in::tls_identity();
    let mut server = stand_in::start(
        vec![Plan::Trickle {
            after_setup: false,
            reply: None,
        }],
        Some(config),
    );
    let url = format!("rediss://127.0.0.1:{}/0", server.port);
    let roots = loaded(trust(vec![ca]));
    // The trickle gate writes inside TLS; a raw byte would corrupt the session.
    let wake = server.gate();
    let (start, started) = mpsc::channel();
    let attempt = frozen_until(started, move || {
        open_url(&url, DEADLINE, no_lookups(), roots).map(|_| ())
    });
    // A setup command arrived inside TLS: the handshake completed.
    let event = server.next();
    assert!(
        matches!(event, Event::Trickling { connection: 0, ref command } if command == "CLIENT"),
        "{event:?}"
    );
    start.send(()).unwrap();
    // One reply byte wakes the waiting read.
    wake.send(()).unwrap();
    let error = finished(attempt).unwrap_err();
    assert!(error.contains("did not finish within 1s"), "{error}");
    // The abandoned attempt is closed, not left open.
    drop(wake);
    let event = server.next();
    assert!(
        matches!(
            event,
            Event::Trickled {
                connection: 0,
                closed_by_client: true,
                ..
            }
        ),
        "{event:?}"
    );
}

/// The same for plaintext setup commands the server never answers: the clock
/// stands still until the stand-in has the first one.
#[test]
fn the_connect_deadline_covers_plaintext_setup_commands() {
    let server = stand_in::start(vec![Plan::StallSetup], None);
    let url = format!("redis://127.0.0.1:{}/0", server.port);
    let (start, started) = mpsc::channel();
    let attempt = frozen_until(started, move || {
        open_url(&url, DEADLINE, no_lookups(), no_trust()).map(|_| ())
    });
    let release = match server.next() {
        Event::Stalled {
            first: b'*',
            release,
            ..
        } => release,
        event => panic!("{event:?}"),
    };
    start.send(()).unwrap();
    // The first byte of a reply wakes the waiting read.
    release.send(b'+');
    let error = finished(attempt).unwrap_err();
    assert!(error.contains("did not finish within 1s"), "{error}");
    assert_closed_by_client(&server);
    drop(release);
}

/// An address that never answers: a listener with a backlog of 0 whose one
/// accept slot is taken. Linux drops the next connection's handshake (or, if
/// that handshake completes first, nothing ever reads its commands).
#[cfg(target_os = "linux")]
fn unanswered_address() -> (socket2::Socket, std::net::TcpStream, SocketAddr) {
    use socket2::{Domain, Socket, Type};
    let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    listener.bind(&any.into()).unwrap();
    listener.listen(0).unwrap();
    let address = listener.local_addr().unwrap().as_socket().unwrap();
    let queued = std::net::TcpStream::connect(address).unwrap();
    (listener, queued, address)
}

#[cfg(target_os = "linux")]
#[test]
fn the_connect_deadline_covers_an_address_that_never_answers() {
    let (listener, queued, dead) = unanswered_address();
    let url = format!("redis://{dead}/0");
    let error = finished(in_background(move || {
        open_url(&url, DEADLINE, no_lookups(), no_trust()).map(|_| ())
    }))
    .unwrap_err();
    assert!(error.contains("did not finish within 1s"), "{error}");
    drop((listener, queued));
}

/// A peer that accepts the connection but never reads it: a setup pipeline
/// larger than the socket buffers (an AUTH with a huge password) blocks in the
/// write, which the connect deadline ends just as it ends a read. Whichever
/// wait the deadline ends (the write, or the reply if the buffers took the
/// whole pipeline), the attempt fails at it, since the peer never answers.
#[test]
fn the_connect_deadline_covers_a_write_the_server_never_reads() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release, released) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        // Accept and hold the connection, never reading it, until released.
        let (stream, _) = listener.accept().unwrap();
        let _ = released.recv();
        drop(stream);
    });
    // More than the socket buffers hold (Linux allows at most 4 + 6 MiB).
    let password = "p".repeat(16 << 20);
    let url = format!("redis://:{password}@127.0.0.1:{port}/0");
    let attempt =
        in_background(move || open_url(&url, DEADLINE, no_lookups(), no_trust()).map(|_| ()));
    let error = finished(attempt).unwrap_err();
    assert!(error.contains("did not finish within 1s"), "{error}");
    assert!(!error.contains("ppp"), "the error echoed the password");
    drop(release);
}

/// A setup reply that keeps coming a byte at a time, each byte well inside any
/// per-read timeout, still ends the attempt at its deadline.
#[test]
fn a_setup_reply_trickled_a_byte_at_a_time_fails_at_the_whole_deadline() {
    let mut server = stand_in::start(
        vec![Plan::Trickle {
            after_setup: false,
            reply: None,
        }],
        None,
    );
    let url = format!("redis://127.0.0.1:{}/0", server.port);
    let gate = server.gate();
    let attempt = in_background(move || {
        trickling(gate, || {
            open_url(&url, BUDGET, no_lookups(), no_trust()).map(|_| ())
        })
    });
    let event = server.next();
    assert!(
        matches!(event, Event::Trickling { ref command, .. } if command == "CLIENT"),
        "{event:?}"
    );
    let error = finished(attempt).unwrap_err();
    assert!(error.contains("did not finish within 10s"), "{error}");
    // Reads 1..=9 each took a byte; the clock reached the deadline at the
    // 10th, which released a byte the client never read. The finished call
    // dropped the gate, ending the trickle.
    let event = server.next();
    assert!(
        matches!(
            event,
            Event::Trickled {
                sent: 10,
                closed_by_client: true,
                ..
            }
        ),
        "{event:?}"
    );
}

/// The same trickle, ending inside the budget, completes the setup: the
/// deadline is on the attempt, not on slow progress as such.
#[test]
fn a_setup_reply_trickled_inside_the_budget_completes() {
    let mut server = stand_in::start(
        vec![Plan::Trickle {
            after_setup: false,
            reply: Some(b"+OK\r\n"),
        }],
        None,
    );
    let url = format!("redis://127.0.0.1:{}/0", server.port);
    let gate = server.gate();
    let reply = finished(in_background(move || {
        trickling(gate, || {
            let mut connection = open_url(&url, BUDGET, no_lookups(), no_trust())?;
            ping(&mut connection).map_err(|error| error.to_string())
        })
    }));
    assert_eq!(reply.as_deref(), Ok("PONG"));
    assert!(matches!(server.next(), Event::Trickling { .. }));
    let event = server.next();
    assert!(
        matches!(
            event,
            Event::Trickled {
                sent: 5,
                closed_by_client: false,
                ..
            }
        ),
        "{event:?}"
    );
    let event = server.next();
    assert!(
        matches!(event, Event::Served { ref commands, .. } if commands == &["CLIENT", "PING"]),
        "{event:?}"
    );
}

#[test]
fn a_command_reply_trickled_a_byte_at_a_time_fails_at_the_command_deadline() {
    let mut server = stand_in::start(
        vec![
            Plan::Trickle {
                after_setup: true,
                reply: None,
            },
            Plan::Serve,
        ],
        None,
    );
    let url = format!("redis://127.0.0.1:{}/0", server.port);
    let gate = server.gate();
    let first = url.clone();
    let outcome = finished(in_background(move || {
        let mut connection = frozen(|| open_url(&first, BUDGET, no_lookups(), no_trust()))?;
        assert_eq!(connection.command_timeout(), COMMAND_TIMEOUT);
        let error = trickling(gate, || ping(&mut connection)).unwrap_err();
        assert!(error.is_timeout(), "{error}");
        assert!(connection.is_broken());
        // The connection is never used again: no command is sent or replayed.
        let again = frozen(|| ping(&mut connection)).unwrap_err();
        assert_eq!(again.kind(), redis::ErrorKind::IoError);
        assert!(!connection.is_open());
        Ok::<_, String>(error.to_string())
    }));
    let error = outcome.unwrap();
    assert!(error.contains("no complete answer within 10s"), "{error}");
    let event = server.next();
    assert!(
        matches!(event, Event::Trickling { ref command, .. } if command == "PING"),
        "{event:?}"
    );
    // The call ended the trickle when it returned; nothing more was sent.
    let event = server.next();
    assert!(
        matches!(
            event,
            Event::Trickled {
                connection: 0,
                sent: 10,
                closed_by_client: true
            }
        ),
        "{event:?}"
    );
    // A later connection works.
    let reply = finished(in_background(move || {
        let mut fresh = frozen(|| open_url(&url, BUDGET, no_lookups(), no_trust()))?;
        frozen(|| ping(&mut fresh)).map_err(|error| error.to_string())
    }));
    assert_eq!(reply.as_deref(), Ok("PONG"));
    let event = server.next();
    assert!(
        matches!(event, Event::Served { connection: 1, ref commands, .. } if commands.last().map(String::as_str) == Some("PING")),
        "{event:?}"
    );
}

#[test]
fn a_command_reply_trickled_inside_its_budget_completes() {
    let mut server = stand_in::start(
        vec![Plan::Trickle {
            after_setup: true,
            reply: Some(b"+PONG\r\n"),
        }],
        None,
    );
    let url = format!("redis://127.0.0.1:{}/0", server.port);
    let gate = server.gate();
    let replies = finished(in_background(move || {
        let mut connection = frozen(|| open_url(&url, BUDGET, no_lookups(), no_trust()))?;
        let slow = trickling(gate, || ping(&mut connection));
        let next = frozen(|| ping(&mut connection));
        Ok::<_, String>((slow, next))
    }))
    .unwrap();
    assert_eq!(replies.0.unwrap(), "PONG");
    assert_eq!(replies.1.unwrap(), "PONG");
    assert!(matches!(server.next(), Event::Trickling { .. }));
    let event = server.next();
    assert!(
        matches!(
            event,
            Event::Trickled {
                sent: 7,
                closed_by_client: false,
                ..
            }
        ),
        "{event:?}"
    );
    let event = server.next();
    assert!(
        matches!(event, Event::Served { ref commands, .. } if commands == &["PING"]),
        "{event:?}"
    );
}

/// A command the server never answers fails at its deadline, and its socket
/// is closed then, while the connection is still held.
#[test]
fn a_stalled_command_fails_at_its_deadline_and_closes_the_socket() {
    let server = stand_in::start(vec![Plan::StallCommand], None);
    let url = format!("redis://127.0.0.1:{}/0", server.port);
    let (held, hold) = mpsc::channel::<()>();
    let outcome = in_background(move || {
        let mut connection = frozen(|| open_url(&url, BUDGET, no_lookups(), no_trust()))?;
        // The reply never comes: end the wait at the first read.
        let error = clock::controlled(
            |wait| {
                if wait == Wait::Read {
                    COMMAND_TIMEOUT
                } else {
                    Duration::ZERO
                }
            },
            || ping(&mut connection),
        )
        .unwrap_err();
        let _ = hold.recv();
        drop(connection);
        Ok::<_, String>(error.to_string())
    });
    let event = server.next();
    assert!(
        matches!(event, Event::Holding { connection: 0, ref command } if command == "PING"),
        "{event:?}"
    );
    // Closed by the failed call itself: the connection is still held here.
    assert_closed_by_client(&server);
    drop(held);
    let error = finished(outcome).unwrap();
    assert!(error.contains("no complete answer within 10s"), "{error}");
}

#[test]
fn a_stalled_host_name_lookup_fails_at_the_deadline() {
    let server = stand_in::start(vec![Plan::Serve], None);
    let address = SocketAddr::from(([127, 0, 0, 1], server.port));
    let (started, lookup_started) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    let names = lookups(move |host, port| {
        assert_eq!((host, port), ("stalled.redis.test", 6379));
        let _ = started.send(());
        let _ = released.lock().unwrap().recv();
        Ok(vec![address])
    });
    let attempt = in_background(move || {
        open_url(
            "redis://stalled.redis.test:6379/0",
            DEADLINE,
            names,
            no_trust(),
        )
        .map(|_| ())
    });
    lookup_started.recv_timeout(HANG_GUARD).unwrap();
    let error = finished(attempt).unwrap_err();
    assert!(
        error.contains("the host name lookup did not finish within 1s"),
        "{error}"
    );
    // Let the abandoned lookup finish. Its late answer starts no connection:
    // the next attempt's connection is the stand-in's first.
    drop(release);
    let reply = finished(in_background(move || {
        let mut connection = frozen(|| {
            open_url(
                "redis://stalled.redis.test:6379/0",
                BUDGET,
                names,
                no_trust(),
            )
        })?;
        frozen(|| ping(&mut connection)).map_err(|error| error.to_string())
    }));
    assert_eq!(reply.as_deref(), Ok("PONG"));
    let event = server.next();
    assert!(
        matches!(event, Event::Served { connection: 0, .. }),
        "{event:?}"
    );
}

#[test]
fn concurrent_lookups_of_one_name_share_one_resolver_call() {
    let server = stand_in::start(vec![Plan::Serve], None);
    let address = SocketAddr::from(([127, 0, 0, 1], server.port));
    let calls = Arc::new(AtomicUsize::new(0));
    let (started, lookup_started) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    let counted = Arc::clone(&calls);
    let names = lookups(move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        let _ = started.send(());
        let _ = released.lock().unwrap().recv();
        Ok(vec![address])
    });
    let url = "redis://shared.redis.test:6379/0";
    let first =
        in_background(move || frozen(|| open_url(url, BUDGET, names, no_trust()).map(drop)));
    lookup_started.recv_timeout(HANG_GUARD).unwrap();
    // The second attempt reports its lookup wait once it has joined a lookup.
    let (joined, second_joined) = mpsc::channel();
    let second = in_background(move || {
        clock::controlled(
            move |wait| {
                if wait == Wait::Lookup {
                    let _ = joined.send(());
                }
                Duration::ZERO
            },
            || open_url(url, BUDGET, names, no_trust()).map(drop),
        )
    });
    second_joined.recv_timeout(HANG_GUARD).unwrap();
    drop(release);
    finished(first).unwrap();
    finished(second).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for _ in 0..2 {
        assert!(matches!(server.next(), Event::Served { .. }));
    }
}

#[test]
fn a_stalled_ca_store_read_fails_at_the_deadline_and_is_read_once() {
    let (config, ca) = stand_in::tls_identity();
    let server = stand_in::start(vec![Plan::Serve], Some(config));
    let url = format!("rediss://127.0.0.1:{}/0", server.port);
    let reads = Arc::new(AtomicUsize::new(0));
    let (started, read_started) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    let counted = Arc::clone(&reads);
    let store: &'static Trust = Box::leak(Box::new(Trust::new(Box::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        let _ = started.send(());
        let _ = released.lock().unwrap().recv();
        let mut store = rustls::RootCertStore::empty();
        store.add(ca.clone()).map_err(|error| error.to_string())?;
        Ok(Arc::new(store))
    }))));
    let first = url.clone();
    let attempt =
        in_background(move || open_url(&first, DEADLINE, no_lookups(), store).map(|_| ()));
    read_started.recv_timeout(HANG_GUARD).unwrap();
    let error = finished(attempt).unwrap_err();
    assert!(
        error.contains("reading the host CA store did not finish within 1s"),
        "{error}"
    );
    // The read finishes; later connections use it without reading again, and
    // the timed-out attempt never connected.
    drop(release);
    let reply = finished(in_background(move || {
        let mut connection = frozen(|| open_url(&url, BUDGET, no_lookups(), store))?;
        frozen(|| ping(&mut connection)).map_err(|error| error.to_string())
    }));
    assert_eq!(reply.as_deref(), Ok("PONG"));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let event = server.next();
    assert!(
        matches!(event, Event::Served { connection: 0, .. }),
        "{event:?}"
    );
}

/// The first address of a `rediss://` host name stalls in the TLS handshake
/// until its deadline; the second gets a whole deadline of its own and is
/// verified as the URL's host name, which it is also sent (SNI).
#[test]
fn each_address_of_a_tls_host_name_is_verified_as_the_url_host() {
    let stalled = stand_in::start(vec![Plan::StallHandshake], None);
    let (config, ca) = stand_in::tls_identity_for("redis.test");
    let server = stand_in::start(vec![Plan::Serve], Some(config));
    let addresses = vec![
        SocketAddr::from(([127, 0, 0, 1], stalled.port)),
        SocketAddr::from(([127, 0, 0, 1], server.port)),
    ];
    let names = lookups(move |host, port| {
        assert_eq!((host, port), ("redis.test", 6380));
        Ok(addresses.clone())
    });
    let roots = trust(vec![ca]);
    let reply = finished(in_background(move || {
        let mut reads = 0;
        // The first address's handshake gets no answer before its deadline.
        let mut connection = clock::controlled(
            move |wait| {
                if wait != Wait::Read {
                    return Duration::ZERO;
                }
                reads += 1;
                if reads == 1 {
                    BUDGET
                } else {
                    Duration::ZERO
                }
            },
            || open_url("rediss://redis.test:6380/0", BUDGET, names, roots),
        )?;
        frozen(|| ping(&mut connection)).map_err(|error| error.to_string())
    }));
    assert_eq!(reply.as_deref(), Ok("PONG"));
    let event = stalled.next();
    assert!(
        matches!(event, Event::Stalled { first: 0x16, .. }),
        "{event:?}"
    );
    assert_closed_by_client(&stalled);
    let event = server.next();
    assert!(
        matches!(
            event,
            Event::Served { ref server_name, ref commands, .. }
                if server_name.as_deref() == Some("redis.test")
                    && commands.last().map(String::as_str) == Some("PING")
        ),
        "{event:?}"
    );
}

#[test]
fn a_certificate_for_another_name_is_rejected_on_every_address() {
    let (config, ca) = stand_in::tls_identity_for("other.test");
    let server = stand_in::start(vec![Plan::Serve], Some(config));
    let address = SocketAddr::from(([127, 0, 0, 1], server.port));
    let names = lookups(move |_, _| Ok(vec![address, address]));
    let roots = trust(vec![ca]);
    let error = finished(in_background(move || {
        frozen(|| open_url("rediss://redis.test:6380/0", BUDGET, names, roots)).map(|_| ())
    }))
    .unwrap_err();
    assert_eq!(
        error,
        "TLS: the server certificate is not valid for the host name in the URL."
    );
    for _ in 0..2 {
        assert_closed_by_client(&server);
    }
}

#[test]
fn every_address_is_tried_with_its_own_deadline_and_the_url_identity() {
    let target = parse("rediss://:pw@redis.test:6380/3").unwrap();
    let first = SocketAddr::from(([10, 0, 0, 1], 6380));
    let second: SocketAddr = "[2001:db8::2]:6380".parse().unwrap();
    let names = lookups(move |_, _| Ok(vec![first, second]));
    let roots = trust(vec![]);
    let unreachable =
        || -> redis::RedisError { io::Error::new(io::ErrorKind::TimedOut, "no answer").into() };
    type Attempt = (SocketAddr, Option<String>, i64, Option<String>, Duration);
    let mut attempts: Vec<Attempt> = Vec::new();
    let connected = frozen(|| {
        open_with(
            &target,
            BUDGET,
            names,
            roots,
            |address, tls, redis, deadline| {
                let name = tls.map(|tls| tls.name.to_str().into_owned());
                attempts.push((
                    address,
                    name,
                    redis.db,
                    redis.password.clone(),
                    deadline.budget(),
                ));
                if attempts.len() == 1 {
                    Err(unreachable())
                } else {
                    Ok("connected")
                }
            },
        )
    });
    assert_eq!(connected.unwrap(), "connected");
    let identity = |address| {
        (
            address,
            Some("redis.test".to_string()),
            3,
            Some("pw".to_string()),
            BUDGET,
        )
    };
    assert_eq!(attempts, [identity(first), identity(second)]);

    // An answer from the server, such as a rejected password, is final.
    let mut tried = 0;
    let rejected = frozen(|| {
        open_with(
            &target,
            BUDGET,
            names,
            roots,
            |_, _, _, _| -> redis::RedisResult<()> {
                tried += 1;
                Err((redis::ErrorKind::AuthenticationFailed, "WRONGPASS").into())
            },
        )
    });
    assert!(rejected.unwrap_err().contains("WRONGPASS"));
    assert_eq!(tried, 1);

    // When no address can be reached, the last failure is reported.
    let none = frozen(|| {
        open_with(
            &target,
            BUDGET,
            names,
            roots,
            |_, _, _, _| -> redis::RedisResult<()> { Err(unreachable()) },
        )
    });
    assert!(none.unwrap_err().contains("did not finish within 10s"));
}

#[test]
fn ip_literals_are_not_looked_up() {
    for (url, address) in [
        ("redis://127.0.0.1:6379/0", "127.0.0.1:6379"),
        ("rediss://[::1]:6380/0", "[::1]:6380"),
    ] {
        let target = parse(url).unwrap();
        let mut tried = Vec::new();
        frozen(|| {
            open_with(
                &target,
                BUDGET,
                no_lookups(),
                trust(vec![]),
                |address, _, _, _| {
                    tried.push(address);
                    Ok(())
                },
            )
        })
        .unwrap();
        assert_eq!(tried, [address.parse::<SocketAddr>().unwrap()], "{url}");
    }
}

#[test]
fn a_failed_lookup_is_reported_without_a_second_one() {
    let lookups_made = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&lookups_made);
    let names = lookups(move |host, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        assert_eq!(host, "failing.redis.test");
        Err(io::Error::other("lookup failed (test marker 7c1)"))
    });
    let error = frozen(|| {
        open_url(
            "redis://failing.redis.test:6379/0",
            BUDGET,
            names,
            no_trust(),
        )
        .map(|_| ())
    })
    .unwrap_err();
    // Only this lookup's error: looking the name up again would report its
    // own resolver's answer instead.
    assert!(error.contains("test marker 7c1"), "{error}");
    assert_eq!(lookups_made.load(Ordering::SeqCst), 1);
}

#[test]
fn a_connection_keeps_working_and_reports_its_database() {
    let server = stand_in::start(vec![Plan::Serve], None);
    let url = format!("redis://127.0.0.1:{}/4", server.port);
    let checked = finished(in_background(move || {
        frozen(|| {
            let mut connection = open_url(&url, BUDGET, no_lookups(), no_trust()).unwrap();
            assert_eq!(connection.get_db(), 4);
            assert!(connection.check_connection());
            let piped: (String, Option<String>) = redis::pipe()
                .cmd("PING")
                .cmd("GET")
                .arg("missing")
                .query(&mut connection)
                .unwrap();
            assert!(connection.is_open());
            piped
        })
    }));
    assert_eq!(checked, ("PONG".to_string(), None));
    let event = server.next();
    assert!(
        matches!(event, Event::Served { ref commands, .. } if commands == &["SELECT", "CLIENT", "CLIENT", "PING", "PING", "GET"]),
        "{event:?}"
    );
}
