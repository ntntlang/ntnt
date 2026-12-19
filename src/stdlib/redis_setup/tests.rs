use super::*;
use crate::stdlib::redis_test_server::{closed, commands, controlled, tls_identity, HANG_GUARD};
use futures_util::FutureExt;
use std::sync::mpsc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::advance;

const SECOND: Duration = Duration::from_secs(1);
const LIMIT: Duration = redis_tls::CONNECT_TIMEOUT;

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn stalled_native_work_keeps_its_permit_but_not_the_caller() {
    static SLOT: Semaphore = Semaphore::const_new(1);
    controlled(async {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, gate) = mpsc::channel();
        let first = Instant::now() + LIMIT;
        let lookup = tokio::spawn(until(
            first,
            native(&SLOT, move || {
                started.send(()).unwrap();
                gate.recv_timeout(HANG_GUARD).unwrap();
                Ok(())
            }),
        ));
        ready.await.unwrap();
        advance(LIMIT).await;
        assert!(lookup.await.unwrap().is_none());
        assert_eq!(SLOT.available_permits(), 0);
        let second = until(
            Instant::now() + LIMIT,
            native::<()>(&SLOT, || panic!("second OS call")),
        );
        tokio::pin!(second);
        assert!(second.as_mut().now_or_never().is_none());
        advance(LIMIT).await;
        assert!(second.await.is_none());
        release.send(()).unwrap();
        native(&SLOT, || Ok(())).await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_late_lookup_cannot_dial_even_the_second_address() {
    controlled(async {
        let server = listener().await;
        let addr = server.local_addr().unwrap();
        let prepare = async {
            advance(LIMIT).await;
            Ok((vec![addr, addr], None))
        };
        let info = RedisConnectionInfo::default();
        tokio::select! {
            _ = server.accept() => panic!("started a connection after lookup expired"),
            result = Session::open(LIMIT, prepare, &info) => {
                assert!(result.err().unwrap().contains("timed out"));
            }
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn lookup_tls_and_setup_share_a_deadline_then_fail_over_with_the_same_name() {
    controlled(async {
        let (config, ca) = tls_identity();
        let accept = tokio_rustls::TlsAcceptor::from(config);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca).unwrap();
        tls_trust::ensure_default_rustls_provider();
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let a = listener().await;
        let b = listener().await;
        let addresses = vec![a.local_addr().unwrap(), b.local_addr().unwrap()];
        let task = tokio::spawn(async move {
            let prepare = async {
                advance(3 * SECOND).await;
                let name = ServerName::try_from("redis.test").unwrap();
                Ok((addresses, Some((TlsConnector::from(Arc::new(tls)), name))))
            };
            Session::open(LIMIT, prepare, &RedisConnectionInfo::default()).await
        });
        let (first, _) = a.accept().await.unwrap();
        advance(4 * SECOND).await;
        let mut slow = accept.accept(first).await.unwrap();
        assert_eq!(slow.get_ref().1.server_name(), Some("redis.test"));
        commands(&mut slow, &["CLIENT", "CLIENT"]).await;
        slow.write_all(b"+OK\r\n+O").await.unwrap();
        advance(3 * SECOND).await;
        let (second, _) = b.accept().await.unwrap();
        closed(&mut slow).await;
        advance(LIMIT - SECOND).await;
        let mut healthy = accept.accept(second).await.unwrap();
        assert_eq!(healthy.get_ref().1.server_name(), Some("redis.test"));
        commands(&mut healthy, &["CLIENT", "CLIENT"]).await;
        healthy.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        let mut session = task.await.unwrap().unwrap();
        let client = async { session.query::<String>(&redis::cmd("PING")).await.unwrap() };
        let server = async {
            commands(&mut healthy, &["PING"]).await;
            advance(LIMIT - SECOND).await;
            healthy.write_all(b"+PONG\r\n").await.unwrap();
        };
        assert_eq!(tokio::join!(client, server).0, "PONG");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_rejected_database_does_not_try_another_address_or_echo_server_text() {
    controlled(async {
        let a = listener().await;
        let b = listener().await;
        let addresses = vec![a.local_addr().unwrap(), b.local_addr().unwrap()];
        let task = tokio::spawn(async move {
            let db = RedisConnectionInfo {
                db: 3,
                ..Default::default()
            };
            Session::open(LIMIT, async { Ok((addresses, None)) }, &db).await
        });
        let (mut peer, _) = a.accept().await.unwrap();
        commands(&mut peer, &["SELECT", "CLIENT", "CLIENT"]).await;
        peer.write_all(b"-ERR private-detail\r\n+OK\r\n+OK\r\n")
            .await
            .unwrap();
        tokio::select! {
            _ = b.accept() => panic!("retried a rejected SELECT"),
            result = task => {
                let message = result.unwrap().err().unwrap();
                assert!(message.contains("rejected") && !message.contains("private-detail"));
            }
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_login_rejection_is_final_even_when_the_peer_closes() {
    let (io, mut peer) = tokio::io::duplex(1024);
    let info = RedisConnectionInfo {
        password: Some("fixture".into()),
        ..Default::default()
    };
    let connect = setup(io, &info, Instant::now() + LIMIT);
    let respond = async move {
        commands(&mut peer, &["AUTH", "CLIENT", "CLIENT"]).await;
        peer.write_all(b"-WRONGPASS refused\r\n+OK\r\n+OK\r\n")
            .await
            .unwrap();
    };
    let (result, _) = tokio::join!(connect, respond);
    assert!(matches!(result, Err(Failure::Stop(_))));
}

#[tokio::test(start_paused = true)]
async fn preserve_a_complete_final_reply_when_the_driver_also_observes_eof() {
    // One poll can deliver the final reply and see EOF. A truncated reply
    // must still fail, and neither socket may be used again.
    for complete in [false, true] {
        let (io, mut peer) = tokio::io::duplex(1024);
        let client = async {
            let socket = setup(io, &RedisConnectionInfo::default(), Instant::now() + LIMIT)
                .await
                .unwrap();
            let mut session = Session {
                socket: Some(socket),
                limit: LIMIT,
            };
            let result = session.query::<usize>(redis::cmd("DEL").arg("old")).await;
            assert!(session.query::<String>(&redis::cmd("PING")).await.is_err());
            result
        };
        let server = async move {
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
            commands(&mut peer, &["DEL"]).await;
            peer.write_all(if complete { b":1\r\n" } else { b":1\r" })
                .await
                .unwrap();
        };
        let (reply, ()) = tokio::join!(client, server);
        if complete {
            assert_eq!(reply.unwrap(), 1);
        } else {
            assert!(reply.is_err());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn trickled_reply_and_blocked_write_retire_the_driver_at_the_original_deadline() {
    controlled(async {
        for blocked_write in [false, true] {
            // A one-byte channel means each successive write proves the driver
            // took the previous byte. A long request cannot fit if we stop reading.
            let (io, mut peer) = tokio::io::duplex(1);
            let op = tokio::spawn(async move {
                let socket = setup(io, &RedisConnectionInfo::default(), Instant::now() + LIMIT)
                    .await
                    .unwrap();
                let mut session = Session {
                    socket: Some(socket),
                    limit: LIMIT,
                };
                let mut cmd = redis::cmd("PING");
                if blocked_write {
                    cmd.arg(vec![0u8; 1024]);
                }
                let error = session.query::<String>(&cmd).await.unwrap_err();
                assert!(error.contains("timed out"));
                assert!(session.query::<String>(&cmd).await.is_err());
            });
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
            if blocked_write {
                assert_eq!(peer.read_u8().await.unwrap(), b'*');
                advance(LIMIT).await;
            } else {
                commands(&mut peer, &["PING"]).await;
                for byte in b"+PONG\r" {
                    advance(SECOND).await;
                    peer.write_all(&[*byte]).await.unwrap();
                }
                advance(LIMIT - 6 * SECOND).await;
            }
            op.await.unwrap();
            let mut remaining = Vec::new();
            peer.read_to_end(&mut remaining).await.unwrap();
            assert!(remaining.len() <= usize::from(blocked_write));
        }
    })
    .await;
}
