//! Exercise real pooled connections. The server controls protocol progress;
//! the test advances only the clock that owns the connection deadline.
use super::super::build_pool;
use super::{runtime_tls, Manager, Pool};
use crate::system_fixture::HANG_GUARD;
use futures_util::FutureExt;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::advance;

const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];
const AUTH_OK: &[u8] = b"R\0\0\0\x08\0\0\0\0";
const READY: &[u8] = b"Z\0\0\0\x05I";

async fn controlled(test: impl std::future::Future<Output = ()>) {
    // Inhibit Tokio auto-advance while the kernel services real sockets.
    let (_done, wait) = std::sync::mpsc::channel::<()>();
    let watchdog = tokio::task::spawn_blocking(move || wait.recv_timeout(HANG_GUARD));
    tokio::select! {
        _ = watchdog => panic!("PostgreSQL fixture stalled"),
        _ = test => (),
    }
}

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

async fn pool(peers: &[&TcpListener], options: &str) -> Pool {
    let hosts = vec!["127.0.0.1"; peers.len()].join(",");
    let ports = peers
        .iter()
        .map(|l| l.local_addr().unwrap().port().to_string())
        .collect::<Vec<_>>()
        .join(",");
    let target = runtime_tls::resolve(&format!(
        "host={hosts} port={ports} user=ntnt dbname=ntnt {options}"
    ))
    .unwrap();
    let config = target.pool_config().unwrap();
    let tls = target
        .connector(runtime_tls::handshake_timeout(&config))
        .await
        .unwrap();
    build_pool(config, tls).unwrap()
}

async fn startup(stream: &mut (impl AsyncRead + Unpin)) {
    let length = stream.read_u32().await.unwrap();
    assert!((8..4096).contains(&length));
    assert_eq!(stream.read_u32().await.unwrap(), 196608);
    let mut body = vec![0; length as usize - 8];
    stream.read_exact(&mut body).await.unwrap();
    assert!(body.windows(10).any(|w| w == b"user\0ntnt\0"));
}

async fn closed(stream: &mut TcpStream) {
    use std::io::ErrorKind;
    loop {
        match stream.read(&mut [0]).await {
            Ok(0) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                ) =>
            {
                break
            }
            other => panic!("expected a closed socket, got {other:?}"),
        }
    }
}

// Poll the connection alongside the peer, never letting it finish early.
async fn during<T>(
    attempt: impl std::future::Future,
    server: impl std::future::Future<Output = T>,
) -> T {
    tokio::select! {
        _ = attempt => panic!("connection ended before server checkpoint"),
        result = server => result,
    }
}

async fn accept(server: &TcpListener) -> TcpStream {
    let mut stream = server.accept().await.unwrap().0;
    startup(&mut stream).await;
    stream
}

async fn ssl_request(server: &TcpListener) -> TcpStream {
    let mut stream = server.accept().await.unwrap().0;
    let mut first = [0; 8];
    stream.read_exact(&mut first).await.unwrap();
    assert_eq!(first, SSL_REQUEST);
    stream
}

#[tokio::test(start_paused = true)]
async fn silent_ssl_request_closes_and_releases_the_slot() {
    controlled(async {
        let server = listener().await;
        let pool = pool(&[&server], "sslmode=require connect_timeout=2").await;
        pool.resize(1);
        for _ in 0..2 {
            let attempt = pool.get();
            tokio::pin!(attempt);
            let mut stream = during(&mut attempt, ssl_request(&server)).await;
            advance(Duration::from_secs(1)).await;
            assert!(attempt.as_mut().now_or_never().is_none());
            advance(Duration::from_secs(1)).await;
            let error = attempt
                .now_or_never()
                .expect("still waiting for SSLRequest reply")
                .err()
                .unwrap();
            assert!(error.to_string().contains("within 2s"), "{error}");
            closed(&mut stream).await;
            assert_eq!(pool.status().size, 0);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn startup_progress_does_not_renew_the_default_deadline() {
    controlled(async {
        let server = listener().await;
        let pool = pool(&[&server], "sslmode=disable").await;
        let attempt = pool.get();
        tokio::pin!(attempt);
        let mut stream = during(&mut attempt, accept(&server)).await;
        for byte in AUTH_OK {
            advance(Duration::from_secs(1)).await;
            stream.write_all(&[*byte]).await.unwrap();
            assert!(attempt.as_mut().now_or_never().is_none());
        }
        advance(Duration::from_secs(1)).await;
        let error = attempt
            .now_or_never()
            .expect("still waiting for ReadyForQuery")
            .err()
            .unwrap();
        assert!(error.to_string().contains("within 10s"), "{error}");
        closed(&mut stream).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stalled_host_does_not_spend_the_next_hosts_budget() {
    controlled(async {
        let first = listener().await;
        let second = listener().await;
        let pool = pool(&[&first, &second], "sslmode=disable connect_timeout=3").await;
        let attempt = pool.get();
        tokio::pin!(attempt);
        let mut stalled = during(&mut attempt, accept(&first)).await;
        advance(Duration::from_secs(3)).await;
        assert!(
            attempt.as_mut().now_or_never().is_none(),
            "pool exhausted all hosts at once"
        );
        closed(&mut stalled).await;
        let mut peer = during(&mut attempt, accept(&second)).await;
        advance(Duration::from_secs(2)).await;
        peer.write_all(AUTH_OK).await.unwrap();
        peer.write_all(READY).await.unwrap();
        let client = attempt.await.expect("second host should connect");
        assert!(!client.is_closed());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn tls_startup_uses_the_time_left_after_ssl_request() {
    controlled(async {
        let server = listener().await;
        let pool = pool(&[&server], "sslmode=require connect_timeout=4").await;
        let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der());
        let tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], key.into())
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(tls));
        let attempt = pool.get();
        tokio::pin!(attempt);
        let mut stream = during(&mut attempt, ssl_request(&server)).await;
        advance(Duration::from_secs(3)).await;
        stream.write_all(b"S").await.unwrap();
        let mut transport = during(&mut attempt, async {
            let mut transport = acceptor.accept(stream).await.unwrap();
            startup(&mut transport).await;
            transport
        })
        .await;
        advance(Duration::from_secs(1)).await;
        let error = attempt
            .now_or_never()
            .expect("TLS reset the startup budget")
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("setup did not finish within 4s"),
            "{error}"
        );
        closed(transport.get_mut().0).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn lookup_is_bounded_and_charged_to_the_first_address_only() {
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let target = runtime_tls::resolve(&format!(
            "host=db.test port={port} user=ntnt dbname=ntnt sslmode=disable connect_timeout=3"
        ))
        .unwrap();
        let manager = Manager::new(target.pool_config().unwrap(), None).unwrap();
        let lookup = manager.connect_host(0, |_, _| std::future::pending());
        tokio::pin!(lookup);
        assert!(lookup.as_mut().now_or_never().is_none());
        advance(Duration::from_secs(3)).await;
        let error = lookup.now_or_never().expect("DNS hung").err().unwrap();
        assert!(error.contains("lookup") && error.contains("3s"), "{error}");

        let (release, ready) = tokio::sync::oneshot::channel();
        let attempt = manager.connect_host(0, move |name, _| async move {
            assert_eq!(name, "db.test");
            ready.await.unwrap();
            Ok(vec!["127.0.0.1".parse().unwrap(); 2])
        });
        tokio::pin!(attempt);
        assert!(attempt.as_mut().now_or_never().is_none());
        advance(Duration::from_secs(2)).await;
        release.send(()).unwrap();
        let mut first = during(&mut attempt, accept(&server)).await;
        advance(Duration::from_secs(1)).await;
        assert!(attempt.as_mut().now_or_never().is_none());
        closed(&mut first).await;
        let mut next = during(&mut attempt, accept(&server)).await;
        advance(Duration::from_secs(2)).await;
        next.write_all(AUTH_OK).await.unwrap();
        next.write_all(READY).await.unwrap();
        assert!(!attempt.await.unwrap().0.is_closed());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stalled_handshake_keeps_the_tls_diagnostic_and_original_budget() {
    controlled(async {
        let server = listener().await;
        let pool = pool(&[&server], "sslmode=require connect_timeout=3").await;
        let attempt = pool.get();
        tokio::pin!(attempt);
        let mut stream = during(&mut attempt, ssl_request(&server)).await;
        advance(Duration::from_secs(2)).await;
        stream.write_all(b"S").await.unwrap();
        let hello = during(&mut attempt, stream.read_u8()).await.unwrap();
        assert_eq!(hello, 0x16);
        advance(Duration::from_secs(1)).await;
        let error = attempt
            .now_or_never()
            .expect("handshake got a new budget")
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("did not complete the TLS handshake within 3s"),
            "{error}"
        );
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_late_dns_result_cannot_start_a_fresh_address_attempt() {
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let target = runtime_tls::resolve(&format!(
            "host=db.test port={port} user=ntnt dbname=ntnt sslmode=disable connect_timeout=3"
        ))
        .unwrap();
        let manager = Manager::new(target.pool_config().unwrap(), None).unwrap();
        let (send, recv) = tokio::sync::oneshot::channel();
        let attempt = manager.connect_host(0, |_, _| async { recv.await.unwrap() });
        tokio::pin!(attempt);
        assert!(attempt.as_mut().now_or_never().is_none());
        advance(Duration::from_secs(3)).await;
        // The timer and the result are both ready on this poll. Neither
        // address should be tried for a name that failed to resolve in time.
        send.send(Ok(vec!["127.0.0.1".parse().unwrap(); 2]))
            .unwrap();
        let error = attempt
            .now_or_never()
            .expect("late DNS result started a connection")
            .err()
            .unwrap();
        assert!(error.contains("lookup"), "{error}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn session_check_shares_the_startup_deadline() {
    controlled(async {
        let server = listener().await;
        let pool = pool(
            &[&server],
            "sslmode=disable target_session_attrs=read-write connect_timeout=3",
        )
        .await;
        pool.resize(1);
        let attempt = pool.get();
        tokio::pin!(attempt);
        let mut peer = during(&mut attempt, accept(&server)).await;
        advance(Duration::from_secs(2)).await;
        peer.write_all(AUTH_OK).await.unwrap();
        peer.write_all(READY).await.unwrap();
        let query = during(&mut attempt, async {
            assert_eq!(peer.read_u8().await.unwrap(), b'Q');
            let len = peer.read_u32().await.unwrap();
            assert!((4..128).contains(&len));
            let mut query = vec![0; len as usize - 4];
            peer.read_exact(&mut query).await.unwrap();
            query
        })
        .await;
        assert_eq!(query, b"SHOW transaction_read_only\0");
        advance(Duration::from_secs(1)).await;
        let error = attempt
            .now_or_never()
            .expect("session check got a fresh deadline")
            .err()
            .unwrap();
        assert!(error.to_string().contains("within 3s"), "{error}");
        closed(&mut peer).await;
        assert_eq!(pool.status().size, 0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn cancelled_lookups_keep_their_slots_but_leave_room_for_other_pools() {
    use super::{lookup_budget, resolve, Host};
    controlled(async {
        let hosts = [
            Host::Tcp("held.test".into()),
            Host::Tcp("failover.test".into()),
        ];
        let mut gates = Vec::new();
        for _ in 0..8 {
            let (release, wait) = std::sync::mpsc::channel();
            let (started, ready) = tokio::sync::oneshot::channel();
            let (finished, done) = tokio::sync::oneshot::channel();
            let lookup = resolve(lookup_budget(&hosts), move || {
                started.send(()).unwrap();
                wait.recv_timeout(HANG_GUARD).unwrap();
                finished.send(()).unwrap();
                Ok(vec![])
            });
            during(lookup, ready).await.unwrap(); // Drops the caller, not the blocking job.
            gates.push((release, done));
        }
        let retry = lookup_budget(&hosts);
        assert_eq!(retry.available_permits(), 0);
        let unrelated = lookup_budget(&[Host::Tcp("healthy.test".into())]);
        // Keep enough retries queued to exhaust the global cap if they took
        // their global permits before waiting on their own target.
        let mut queued = Vec::new();
        for _ in 0..32 {
            let mut lookup = Box::pin(resolve(retry.clone(), || panic!("target cap lost")));
            assert!(lookup.as_mut().now_or_never().is_none());
            queued.push(lookup);
        }
        assert!(resolve(unrelated, || Ok(vec![])).await.is_ok());
        drop(queued);
        for (release, done) in gates {
            release.send(()).unwrap();
            done.await.unwrap();
        }
        let _all = retry.acquire_many(8).await.unwrap();
    })
    .await;
}

#[test]
fn oversized_connect_timeout_is_rejected_before_arming_driver_timers() {
    let config = "host=db.test user=ntnt dbname=ntnt sslmode=disable connect_timeout=2147483648"
        .parse()
        .unwrap();
    let error = Manager::new(config, None)
        .err()
        .expect("unsupported timeout was accepted");
    assert_eq!(error, "PostgreSQL connect_timeout is too large");
}

#[tokio::test(start_paused = true)]
async fn failover_errors_name_the_configured_position_not_the_target() {
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let target = runtime_tls::resolve(&format!(
            "host=first.test,second.test hostaddr=127.0.0.1,127.0.0.1 port={port} \
             user=ntnt dbname=ntnt sslmode=disable connect_timeout=2"
        ))
        .unwrap();
        let pool = build_pool(target.pool_config().unwrap(), None).unwrap();
        let attempt = pool.get();
        tokio::pin!(attempt);
        let mut first = during(&mut attempt, accept(&server)).await;
        advance(Duration::from_secs(2)).await;
        let mut second = during(&mut attempt, accept(&server)).await;
        closed(&mut first).await;
        advance(Duration::from_secs(2)).await;
        let error = attempt.now_or_never().unwrap().err().unwrap().to_string();
        closed(&mut second).await;
        assert!(
            error.contains("host 2 of 2") && error.contains("within 2s"),
            "{error}"
        );
        assert!(!error.contains(".test") && !error.contains("127.0.0.1"));
    })
    .await;
}

#[test]
fn pinning_preserves_driver_settings_and_rejects_mismatched_lists() {
    let mut source: tokio_postgres::Config =
        "host=db.test hostaddr=127.0.0.1 port=6010 user=u dbname=d \
        options='-c timezone=UTC' application_name=ntnt sslmode=require sslnegotiation=direct \
        channel_binding=require target_session_attrs=read-only keepalives=0 keepalives_idle=31 \
        keepalives_interval=12 keepalives_retries=3 tcp_user_timeout=9 connect_timeout=7"
            .parse()
            .unwrap();
    source.password(b"fixture-only");
    let pinned = super::single_endpoint(
        &source,
        &source.get_hosts()[0],
        Some(source.get_hostaddrs()[0]),
        6010,
    );
    assert!(
        pinned == source,
        "a driver option or the TLS identity was lost"
    );
    source.host("other.test");
    assert!(Manager::new(source, None).is_err());
    let bad_ports = "host=a,b port=1,2,3 user=u dbname=d".parse().unwrap();
    assert!(Manager::new(bad_ports, None).is_err());
}

// The auth store's blocking sessions open through `blocking::prepared`.

/// Accept a login from any user (the real-server test logs in as its own).
async fn login(server: &TcpListener) -> TcpStream {
    let mut stream = server.accept().await.unwrap().0;
    let length = stream.read_u32().await.unwrap();
    assert!((8..4096).contains(&length));
    let mut body = vec![0; length as usize - 4];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(body[..4], 196608u32.to_be_bytes());
    stream
}

#[tokio::test(start_paused = true)]
async fn auth_logins_have_the_default_budget_and_progress_does_not_renew_it() {
    use super::super::blocking::prepared;
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let auth = prepared(&format!("host=127.0.0.1 port={port} user=ntnt dbname=ntnt")).unwrap();
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut stream = during(&mut attempt, accept(&server)).await;
        for byte in AUTH_OK {
            advance(Duration::from_secs(1)).await;
            stream.write_all(&[*byte]).await.unwrap();
            assert!(attempt.as_mut().now_or_never().is_none());
        }
        advance(Duration::from_secs(1)).await;
        let error = attempt
            .now_or_never()
            .expect("still waiting for ReadyForQuery")
            .err()
            .unwrap();
        assert!(error.contains("within 10s"), "{error}");
        closed(&mut stream).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_later_auth_session_connects_after_a_stalled_login() {
    use super::super::blocking::prepared;
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let auth = prepared(&format!(
            "host=127.0.0.1 port={port} user=ntnt dbname=ntnt connect_timeout=2"
        ))
        .unwrap();
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut stalled = during(&mut attempt, accept(&server)).await;
        advance(Duration::from_secs(2)).await;
        let error = attempt
            .now_or_never()
            .expect("stalled login was not bounded")
            .err()
            .unwrap();
        assert!(error.contains("within 2s"), "{error}");
        // Only the startup message reached the stalled server.
        closed(&mut stalled).await;
        // The caller's next call has a budget of its own.
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut peer = during(&mut attempt, accept(&server)).await;
        advance(Duration::from_secs(1)).await;
        peer.write_all(AUTH_OK).await.unwrap();
        peer.write_all(READY).await.unwrap();
        let (client, _connection) = attempt.await.expect("later call should connect");
        assert!(!client.is_closed());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_login_that_completes_at_the_deadline_is_closed_not_returned() {
    use super::super::blocking::prepared;
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let auth = prepared(&format!(
            "host=127.0.0.1 port={port} user=ntnt dbname=ntnt connect_timeout=2"
        ))
        .unwrap();
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut stream = during(&mut attempt, accept(&server)).await;
        // The whole reply is queued, but the attempt is next polled at its deadline.
        stream.write_all(AUTH_OK).await.unwrap();
        stream.write_all(READY).await.unwrap();
        advance(Duration::from_secs(2)).await;
        let error = attempt
            .now_or_never()
            .expect("the deadline has passed")
            .err()
            .unwrap();
        assert!(error.contains("within 2s"), "{error}");
        // No session task survived to send Terminate.
        closed(&mut stream).await;
    })
    .await;
}

/// One frontend message: its type and body.
async fn message(peer: &mut TcpStream) -> (u8, Vec<u8>) {
    let kind = peer.read_u8().await.unwrap();
    let length = peer.read_u32().await.unwrap();
    assert!((4..4096).contains(&length));
    let mut body = vec![0; length as usize - 4];
    peer.read_exact(&mut body).await.unwrap();
    (kind, body)
}

const ROW_DESCRIPTION: &[u8] =
    b"T\0\0\0\x2e\0\x01transaction_read_only\0\0\0\0\0\0\0\0\0\0\x19\xff\xff\xff\xff\xff\xff\0\0";
const SHOW_COMPLETE: &[u8] = b"C\0\0\0\x09SHOW\0";

fn read_only_row(value: &str) -> Vec<u8> {
    let mut row = b"D".to_vec();
    row.extend((10 + value.len() as u32).to_be_bytes());
    row.extend(1u16.to_be_bytes());
    row.extend((value.len() as u32).to_be_bytes());
    row.extend(value.as_bytes());
    row
}

/// Log in and take the target_session_attrs check.
async fn session_check(attempt: impl std::future::Future, server: &TcpListener) -> TcpStream {
    tokio::pin!(attempt);
    let mut peer = during(&mut attempt, accept(server)).await;
    peer.write_all(AUTH_OK).await.unwrap();
    peer.write_all(READY).await.unwrap();
    let check = during(&mut attempt, message(&mut peer)).await;
    assert_eq!(check, (b'Q', b"SHOW transaction_read_only\0".to_vec()));
    peer
}

#[tokio::test(start_paused = true)]
async fn the_session_check_is_read_through_ready_for_query_within_the_budget() {
    use super::super::blocking::prepared;
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let auth = prepared(&format!(
            "host=127.0.0.1 port={port} user=ntnt dbname=ntnt \
             target_session_attrs=read-write connect_timeout=3"
        ))
        .unwrap();
        let reply = |value: &str, tail: &[&[u8]]| {
            let mut reply = [ROW_DESCRIPTION, &read_only_row(value), SHOW_COMPLETE].concat();
            reply.extend(tail.concat());
            reply
        };

        // A read-only server is refused.
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut peer = session_check(&mut attempt, &server).await;
        peer.write_all(&reply("on", &[READY])).await.unwrap();
        let error = attempt.await.err().unwrap();
        assert!(error.contains("does not allow writes"), "{error}");
        closed(&mut peer).await;

        // The whole reply counts, not just its row: an error after an
        // acceptable row still fails the check.
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut peer = session_check(&mut attempt, &server).await;
        let failure = b"E\0\0\0\x17SERROR\0CXX000\0MXX\0\0";
        peer.write_all(&reply("off", &[failure, READY]))
            .await
            .unwrap();
        let error = attempt.await.err().unwrap();
        assert!(error.contains("db error"), "{error}");
        closed(&mut peer).await;

        // A check that ends late in the budget needs no further request.
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let peer = session_check(&mut attempt, &server).await;
        advance(Duration::from_secs(2)).await;
        let mut peer = peer;
        peer.write_all(&reply("off", &[READY])).await.unwrap();
        let (client, _connection) = attempt.await.expect("the check finished in time");
        assert!(!client.is_closed());

        // A reply that never reaches ReadyForQuery is bounded.
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut peer = session_check(&mut attempt, &server).await;
        peer.write_all(&reply("off", &[])).await.unwrap();
        advance(Duration::from_secs(3)).await;
        let error = attempt
            .now_or_never()
            .expect("the deadline has passed")
            .err()
            .unwrap();
        assert!(error.contains("within 3s"), "{error}");
        closed(&mut peer).await;
    })
    .await;
}

/// Answer one unparameterized `execute`: tokio-postgres prepares it as a named
/// statement, runs it, then closes the statement.
async fn serve_execute(peer: &mut TcpStream) {
    for kind in *b"PDS" {
        assert_eq!(message(peer).await.0, kind);
    }
    peer.write_all(b"1\0\0\0\x04t\0\0\0\x06\0\0n\0\0\0\x04Z\0\0\0\x05I")
        .await
        .unwrap();
    for kind in *b"BES" {
        assert_eq!(message(peer).await.0, kind);
    }
    peer.write_all(b"2\0\0\0\x04C\0\0\0\x0dSELECT 1\0Z\0\0\0\x05I")
        .await
        .unwrap();
    for kind in *b"CS" {
        assert_eq!(message(peer).await.0, kind);
    }
}

#[tokio::test(start_paused = true)]
async fn an_ended_auth_session_closes_cleanly_or_within_its_budget() {
    use super::super::blocking::{close_within, prepared};
    controlled(async {
        let server = listener().await;
        let port = server.local_addr().unwrap().port();
        let auth = prepared(&format!(
            "host=127.0.0.1 port={port} user=ntnt dbname=ntnt connect_timeout=2"
        ))
        .unwrap();
        let session = || async {
            let attempt = auth.connect();
            tokio::pin!(attempt);
            let mut peer = during(&mut attempt, accept(&server)).await;
            peer.write_all(AUTH_OK).await.unwrap();
            peer.write_all(READY).await.unwrap();
            let (client, connection) = attempt.await.unwrap();
            let (rows, ()) =
                tokio::join!(client.execute("SELECT 1", &[]), serve_execute(&mut peer));
            assert_eq!(rows.unwrap(), 1);
            drop(client);
            (peer, connection)
        };

        // The server answers the statement cleanup: Terminate, then EOF.
        let (mut peer, connection) = session().await;
        let ((), ()) = tokio::join!(close_within(auth.limit(), connection), async {
            peer.write_all(b"3\0\0\0\x04").await.unwrap();
            peer.write_all(READY).await.unwrap();
            assert_eq!(message(&mut peer).await, (b'X', vec![]));
            closed(&mut peer).await;
        });

        // The server never answers it: the budget, then the socket closes.
        let (mut peer, connection) = session().await;
        let close = close_within(auth.limit(), connection);
        tokio::pin!(close);
        assert!(close.as_mut().now_or_never().is_none());
        advance(Duration::from_secs(1)).await;
        assert!(close.as_mut().now_or_never().is_none());
        advance(Duration::from_secs(1)).await;
        close.await;
        closed(&mut peer).await;
    })
    .await;
}

/// A disposable plaintext server from NTNT_AUTH_TEST_POSTGRES_URL: its host,
/// port and the remaining login settings.
fn real_postgres() -> (String, u16, String) {
    use tokio_postgres::config::Host;
    let url = std::env::var("NTNT_AUTH_TEST_POSTGRES_URL").expect("disposable PostgreSQL URL");
    let config: tokio_postgres::Config = url.parse().unwrap();
    let Some(Host::Tcp(host)) = config.get_hosts().first() else {
        panic!("a TCP host is required");
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let quote = |value: &[u8]| {
        let value = std::str::from_utf8(value).unwrap();
        format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
    };
    let mut login = format!("user={}", quote(config.get_user().unwrap().as_bytes()));
    if let Some(password) = config.get_password() {
        login += &format!(" password={}", quote(password));
    }
    if let Some(dbname) = config.get_dbname() {
        login += &format!(" dbname={}", quote(dbname.as_bytes()));
    }
    (host.clone(), port, login)
}

#[tokio::test(start_paused = true)]
#[ignore = "requires NTNT_AUTH_TEST_POSTGRES_URL"]
async fn auth_sessions_fail_over_to_real_postgres_and_retry_the_stalled_host_later() {
    use super::super::blocking::prepared;
    controlled(async {
        let (host, port, login_settings) = real_postgres();
        // Host 1 stalls its first login, then relays later ones to the server.
        let relay = listener().await;
        let relay_port = relay.local_addr().unwrap().port();
        let auth = prepared(&format!(
            "host=127.0.0.1,{host} port={relay_port},{port} {login_settings} \
             connect_timeout=3 application_name=ntnt_410_auth target_session_attrs=read-write"
        ))
        .unwrap();
        let attempt = auth.connect();
        tokio::pin!(attempt);
        let mut stalled = during(&mut attempt, login(&relay)).await;
        advance(Duration::from_secs(3)).await;
        // Host 2 answers while the paused clock stands still.
        let (client, _connection) = attempt.await.expect("failover to the real server");
        closed(&mut stalled).await;
        let row = client
            .query_one("SELECT 42::int4, current_setting('application_name')", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 42);
        assert_eq!(row.get::<_, String>(1), "ntnt_410_auth");
        drop(client);

        let forward = tokio::spawn(async move {
            let mut inbound = relay.accept().await.unwrap().0;
            let mut server = TcpStream::connect((host.as_str(), port)).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut server).await;
        });
        let (client, _connection) = auth.connect().await.expect("later call through host 1");
        let row = client.query_one("SELECT 42::int4", &[]).await.unwrap();
        assert_eq!(row.get::<_, i32>(0), 42);
        drop(client);
        forward.await.unwrap();
    })
    .await;
}
