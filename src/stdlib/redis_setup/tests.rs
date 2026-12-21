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

async fn setup(
    io: tokio::io::DuplexStream,
    info: &RedisConnectionInfo,
    end: Instant,
    purpose: Purpose,
) -> Result<Socket, Failure> {
    finish_connection(io, None, info, end, purpose).await
}

#[tokio::test(start_paused = true)]
async fn retiring_renewal_drops_the_driver_during_an_unanswered_pipeline() {
    controlled(async {
        let listener = listener().await;
        let url = format!("redis://{}/7", listener.local_addr().unwrap());
        let (owner, stop) = tokio::sync::watch::channel(());
        let clock = tokio::runtime::Handle::current();
        let helper = tokio::task::spawn_blocking(move || {
            TEST_RUNTIME.with_borrow_mut(|runtime| *runtime = Some(clock));
            let mut connection = Connection::connect_renewal(&url, LIMIT, SECOND, stop).unwrap();
            let result = connection.pipeline::<Vec<redis::Value>>(
                redis::pipe().cmd("GET").arg("lease").cmd("TIME"),
                None,
            );
            TEST_RUNTIME.with_borrow_mut(|runtime| *runtime = None);
            assert!(result.is_err());
        });
        let (mut peer, _) = listener.accept().await.unwrap();
        commands(&mut peer, &["SELECT", "CLIENT", "CLIENT"]).await;
        peer.write_all(b"+OK\r\n+OK\r\n+OK\r\n").await.unwrap();
        commands(&mut peer, &["GET", "TIME"]).await;
        drop(owner);
        // Frozen time: only dropping the owner can release the helper.
        closed(&mut peer).await;
        helper.await.unwrap();
    })
    .await;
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
async fn setup_io_timeout_stays_typed_but_refusal_does_not() {
    use std::io::ErrorKind;
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    for kind in [ErrorKind::TimedOut, ErrorKind::ConnectionRefused] {
        let result = Session::open_with(
            LIMIT,
            async { Ok((vec![addr], None)) },
            &RedisConnectionInfo::default(),
            Purpose::PublicKv(KvTimeouts::default()),
            |_| std::future::ready(Err(std::io::Error::from(kind))),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            matches!(result, Err(ConnectError::Timeout(_))),
            kind == ErrorKind::TimedOut
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_later_reset_cannot_hide_a_setup_timeout_when_no_address_succeeded() {
    use std::io::ErrorKind;
    let first = SocketAddr::from(([127, 0, 0, 1], 1));
    let second = SocketAddr::from(([127, 0, 0, 2], 1));
    let mut dialed = Vec::new();
    let error = Session::open_with(
        LIMIT,
        async { Ok((vec![first, second], None)) },
        &RedisConnectionInfo::default(),
        Purpose::PublicKv(KvTimeouts::default()),
        |addr| {
            dialed.push(addr);
            let kind = if addr == first {
                ErrorKind::TimedOut
            } else {
                ErrorKind::ConnectionReset
            };
            std::future::ready(Err(std::io::Error::from(kind)))
        },
    )
    .await
    .err()
    .unwrap();
    assert_eq!(dialed, [first, second]);
    assert!(error.to_string().contains("ConnectionReset"));
    assert!(matches!(error, ConnectError::Timeout(_)));
}

#[tokio::test(start_paused = true)]
async fn queue_command_only_setup_preserves_plaintext_lookup_time() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let policy = KvTimeouts {
        operation: Some(SECOND),
        ..Default::default()
    };
    for (purpose, should_dial) in [
        (Purpose::Queue(policy), true),
        (Purpose::PublicKv(policy), false),
        (
            Purpose::Queue(KvTimeouts {
                connect: Some(LIMIT),
                ..policy
            }),
            false,
        ),
    ] {
        let mut dialed = false;
        let result = Session::open_with(
            LIMIT,
            async {
                advance(2 * LIMIT).await;
                Ok((vec![addr], None))
            },
            &RedisConnectionInfo::default(),
            purpose,
            |_| {
                dialed = true;
                std::future::ready(Err(std::io::ErrorKind::ConnectionRefused.into()))
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(dialed, should_dial);
    }
}

#[tokio::test(start_paused = true)]
async fn queue_command_only_setup_allows_progress_across_socket_waits() {
    controlled(async {
        let (io, mut peer) = tokio::io::duplex(1);
        let info = RedisConnectionInfo::default();
        let policy = KvTimeouts {
            idle: Some(SECOND),
            ..Default::default()
        };
        let (result, ()) = tokio::join!(
            setup(io, &info, Instant::now() + LIMIT, Purpose::Queue(policy)),
            async {
                commands(&mut peer, &["CLIENT", "CLIENT"]).await;
                advance(LIMIT * 3 / 4).await;
                peer.write_all(b"+OK\r\n").await.unwrap();
                advance(LIMIT * 3 / 4).await;
                let _ = peer.write_all(b"+OK\r\n").await;
            }
        );
        assert!(
            result.is_ok(),
            "a progressing setup hit a whole-exchange cutoff"
        );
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
            result = Session::open(LIMIT, prepare, &info, Purpose::Auth) => {
                assert!(matches!(result, Err(ConnectError::Timeout(_))));
            }
        }
    })
    .await;
}

fn tls_pair() -> (tokio_rustls::TlsAcceptor, Tls) {
    let (config, ca) = tls_identity();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca).unwrap();
    tls_trust::ensure_default_rustls_provider();
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("redis.test").unwrap();
    (
        tokio_rustls::TlsAcceptor::from(config),
        (TlsConnector::from(Arc::new(tls)), name),
    )
}

#[tokio::test(start_paused = true)]
async fn queue_command_only_setup_counts_progress_inside_a_tls_record() {
    controlled(async {
        let (accept, tls) = tls_pair();
        let (io, wire) = tokio::io::duplex(4096);
        let policy = KvTimeouts {
            idle: Some(SECOND),
            ..Default::default()
        };
        let info = RedisConnectionInfo::default();
        let connect = finish_connection(
            io,
            Some(&tls),
            &info,
            Instant::now() + LIMIT,
            Purpose::Queue(policy),
        );
        tokio::pin!(connect);
        let server = async {
            let mut peer = accept.accept(wire).await.unwrap();
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            peer
        };
        let mut peer = tokio::select! {
            _ = &mut connect => panic!("setup returned before CLIENT replies"),
            peer = server => peer,
        };
        let (wire, tls) = peer.get_mut();
        std::io::Write::write_all(&mut tls.writer(), b"+OK\r\n+OK\r\n").unwrap();
        let mut record = Vec::new();
        tls.write_tls(&mut record).unwrap();
        advance(LIMIT * 3 / 4).await;
        wire.write_all(&record[..3]).await.unwrap();
        // Poll the client to consume the incomplete TLS header, not a Redis byte.
        assert!(connect.as_mut().now_or_never().is_none());
        advance(LIMIT * 3 / 4).await;
        wire.write_all(&record[3..]).await.unwrap();
        assert!(connect.await.is_ok());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn queue_command_only_tls_setup_uses_the_gap_left_after_lookup_and_dial() {
    controlled(async {
        let (accept, tls) = tls_pair();
        let server = listener().await;
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let prepare = async {
                advance(3 * SECOND).await;
                Ok((vec![addr], Some(tls)))
            };
            let policy = KvTimeouts {
                operation: Some(SECOND),
                ..Default::default()
            };
            Session::open(
                LIMIT,
                prepare,
                &RedisConnectionInfo::default(),
                Purpose::Queue(policy),
            )
            .await
        });
        let (first, _) = server.accept().await.unwrap();
        let mut hello = [0];
        assert_eq!(first.peek(&mut hello).await.unwrap(), 1);
        advance(4 * SECOND).await;
        let mut peer = accept.accept(first).await.unwrap();
        commands(&mut peer, &["CLIENT", "CLIENT"]).await;
        // The original deadline and the command limit have both passed,
        // but neither socket wait consumed the seven seconds left at TCP.
        advance(4 * SECOND).await;
        let _ = peer.write_all(b"+OK\r\n+OK\r\n").await;
        assert!(task.await.unwrap().is_ok());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn tls_startup_cannot_skip_a_tcp_peer_that_live_auth_will_choose() {
    controlled(async {
        for stall_handshake in [true, false] {
            let (accept, tls) = tls_pair();
            let a = listener().await;
            let b = listener().await;
            let addresses = vec![a.local_addr().unwrap(), b.local_addr().unwrap()];
            let task = tokio::spawn(async move {
                let prepare = async {
                    advance(3 * SECOND).await;
                    Ok((addresses, Some(tls)))
                };
                Session::open(
                    LIMIT,
                    prepare,
                    &RedisConnectionInfo::default(),
                    Purpose::Auth,
                )
                .await
            });
            let (mut first, _) = a.accept().await.unwrap();
            advance(4 * SECOND).await;
            if stall_handshake {
                assert_eq!(first.read_u8().await.unwrap(), 0x16);
                advance(3 * SECOND).await;
                let mut hello = Vec::new();
                first.read_to_end(&mut hello).await.unwrap();
                assert!(!hello.is_empty());
            } else {
                let mut slow = accept.accept(first).await.unwrap();
                assert_eq!(slow.get_ref().1.server_name(), Some("redis.test"));
                commands(&mut slow, &["CLIENT", "CLIENT"]).await;
                slow.write_all(b"+OK\r\n+O").await.unwrap();
                advance(3 * SECOND).await;
                closed(&mut slow).await;
            }
            tokio::select! {
                _ = b.accept() => panic!("startup tried an address live TLS auth cannot reach"),
                result = task => assert!(matches!(result.unwrap(), Err(ConnectError::Timeout(_)))),
            }
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn explicit_kv_connect_budget_is_not_restarted_on_another_address() {
    use std::io::ErrorKind;
    let a = SocketAddr::from(([127, 0, 0, 1], 1));
    let b = SocketAddr::from(([127, 0, 0, 2], 1));
    for explicit in [true, false] {
        let mut calls = Vec::new();
        let completed = &std::cell::Cell::new(0);
        let policy = KvTimeouts {
            connect: explicit.then_some(LIMIT),
            ..Default::default()
        };
        let result = Session::open_with(
            LIMIT,
            async { Ok((vec![a, b], None)) },
            &RedisConnectionInfo::default(),
            Purpose::PublicKv(policy),
            |addr| {
                calls.push(addr);
                async move {
                    tokio::time::sleep(LIMIT - SECOND).await;
                    completed.set(completed.get() + 1);
                    Err(std::io::Error::from(ErrorKind::ConnectionRefused))
                }
            },
        )
        .await;
        assert_eq!(calls, [a, b]);
        assert_eq!(matches!(result, Err(ConnectError::Timeout(_))), explicit);
        // With a shared budget the second attempt starts but cannot finish.
        assert_eq!(completed.get(), if explicit { 1 } else { 2 });
    }
}

#[tokio::test(start_paused = true)]
async fn exhausted_kv_setup_reports_the_address_that_stalled() {
    controlled(async {
        let a = listener().await;
        let b = listener().await;
        let first = a.local_addr().unwrap();
        let second = b.local_addr().unwrap();
        let task = tokio::spawn(async move {
            Session::open(
                LIMIT,
                async { Ok((vec![first, second], None)) },
                &RedisConnectionInfo::default(),
                Purpose::PublicKv(KvTimeouts {
                    connect: Some(LIMIT),
                    ..Default::default()
                }),
            )
            .await
        });
        let (mut peer, _) = a.accept().await.unwrap();
        commands(&mut peer, &["CLIENT", "CLIENT"]).await;
        advance(LIMIT).await;
        let error = task.await.unwrap().err().unwrap();
        assert!(matches!(error, ConnectError::Timeout(_)));
        assert!(error.to_string().contains(&first.to_string()), "{error}");
        closed(&mut peer).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn completed_kv_reply_is_not_discarded_by_a_post_poll_clock_check() {
    let (io, mut peer) = tokio::io::duplex(1024);
    let client = async {
        let socket = setup(
            io,
            &RedisConnectionInfo::default(),
            Instant::now() + LIMIT,
            Purpose::PublicKv(KvTimeouts::default()),
        )
        .await
        .unwrap();
        let mut session = Session {
            socket: Some(socket),
            command_wait: CommandWait::Public(KvTimeouts {
                operation: Some(LIMIT),
                ..Default::default()
            }),
        };
        let result = session
            .exchange(async |client| {
                let value: i64 = redis::cmd("DEL").arg("key").query_async(client).await?;
                // Model a deschedule after decoding, without yielding this poll.
                let _ = advance(LIMIT).now_or_never();
                Ok(value)
            })
            .await;
        assert_eq!(result.unwrap(), 1);
    };
    let server = async {
        commands(&mut peer, &["CLIENT", "CLIENT"]).await;
        peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        commands(&mut peer, &["DEL"]).await;
        peer.write_all(b":1\r\n").await.unwrap();
        closed(&mut peer).await;
    };
    tokio::join!(client, server);
}

async fn idle_pair(
    idle: Duration,
    operation: Option<Duration>,
) -> (Session, tokio::io::DuplexStream) {
    let (io, mut peer) = tokio::io::duplex(1);
    let info = RedisConnectionInfo::default();
    let policy = KvTimeouts {
        idle: Some(idle),
        operation,
        ..Default::default()
    };
    let (socket, ()) = tokio::join!(
        setup(io, &info, Instant::now() + LIMIT, Purpose::PublicKv(policy)),
        async {
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            // The idle limit belongs to commands, not connection setup.
            advance(3 * SECOND).await;
            peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        }
    );
    (
        Session {
            socket: Some(socket.unwrap()),
            command_wait: CommandWait::Public(policy),
        },
        peer,
    )
}

#[tokio::test(start_paused = true)]
async fn kv_idle_progress_can_outlive_multiple_windows() {
    controlled(async {
        let (mut session, mut peer) = idle_pair(2 * SECOND, None).await;
        for _ in 0..2 {
            advance(LIMIT).await; // No idle timer between commands.
            let cmd = redis::cmd("PING");
            let (reply, ()) = tokio::join!(session.request(&cmd), async {
                commands(&mut peer, &["PING"]).await;
                for part in [b"+P", b"ON", b"G\r"] {
                    advance(Duration::from_millis(1999)).await;
                    // One byte of capacity proves the client took the preceding byte.
                    peer.write_all(part).await.unwrap();
                }
                peer.write_all(b"\n").await.unwrap();
            });
            assert_eq!(reply.unwrap(), redis::Value::SimpleString("PONG".into()));
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn kv_idle_expires_on_silence_not_wakes_or_operation_age() {
    controlled(async {
        for blocked_write in [false, true] {
            let (mut session, mut peer) = idle_pair(2 * SECOND, None).await;
            let mut cmd = redis::cmd("PING");
            if blocked_write {
                cmd.arg(vec![0u8; 1024]);
            }
            {
                let mut op = std::pin::pin!(session.request(&cmd));
                // Drive to a known byte boundary; later polls without bytes
                // must not move the idle deadline.
                if blocked_write {
                    for _ in 0..4 {
                        tokio::select! {
                            biased;
                            byte = peer.read_u8() => { byte.unwrap(); }
                            reply = &mut op => panic!("unexpected early reply {reply:?}"),
                        }
                        advance(SECOND).await;
                    }
                } else {
                    tokio::select! {
                        reply = &mut op => panic!("unexpected early reply {reply:?}"),
                        () = commands(&mut peer, &["PING"]) => (),
                    }
                    advance(SECOND).await;
                    peer.write_all(b"+").await.unwrap();
                }
                assert!(op.as_mut().now_or_never().is_none());
                advance(SECOND).await;
                assert!(op.as_mut().now_or_never().is_none());
                advance(SECOND).await;
                let error = op
                    .as_mut()
                    .now_or_never()
                    .expect("idle cutoff")
                    .unwrap_err();
                assert!(error.is_timeout(), "{error}");
            }
            assert!(session.socket.is_none());
            if blocked_write {
                peer.read_u8().await.unwrap();
            }
            closed(&mut peer).await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn kv_idle_late_progress_in_a_pending_poll_cannot_revive_the_exchange() {
    let (session, _peer) = idle_pair(2 * SECOND, None).await;
    let idle = session.socket.as_ref().unwrap().idle.as_deref().unwrap();
    for delay in [2 * SECOND, 3 * SECOND] {
        let work = async {
            // The driver was descheduled after the pre-poll check. A partial
            // write on resumption isn't a completed reply.
            let _ = advance(delay).now_or_never();
            idle.record();
            std::future::pending::<()>().await
        };
        let mut op = std::pin::pin!(session.command_wait.run(Some(idle), work));
        assert!(op.as_mut().now_or_never().is_none());
        assert_eq!(op.as_mut().now_or_never(), Some(None));
    }
}

#[tokio::test(start_paused = true)]
async fn kv_idle_timer_wakes_a_silent_tls_exchange_before_the_total_limit() {
    controlled(async {
        let (accept, tls) = tls_pair();
        let server = listener().await;
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut session = Session::open(
                LIMIT,
                async { Ok((vec![addr], Some(tls))) },
                &RedisConnectionInfo::default(),
                Purpose::PublicKv(KvTimeouts {
                    idle: Some(SECOND),
                    operation: Some(LIMIT),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
            let error = session.request(&redis::cmd("PING")).await.unwrap_err();
            assert!(error.is_timeout(), "{error}");
            assert!(session.socket.is_none());
        });
        let mut peer = accept
            .accept(server.accept().await.unwrap().0)
            .await
            .unwrap();
        commands(&mut peer, &["CLIENT", "CLIENT"]).await;
        peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        peer.flush().await.unwrap();
        commands(&mut peer, &["PING"]).await;
        advance(SECOND).await;
        closed(&mut peer).await;
        task.await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn public_pipeline_progress_does_not_restart_the_operation_budget() {
    controlled(async {
        let (mut session, mut peer) = idle_pair(6 * SECOND, Some(LIMIT)).await;
        let mut pipe = redis::pipe();
        pipe.atomic().cmd("DEL").arg("key");
        {
            let mut op = std::pin::pin!(
                session.exchange(async |client| { pipe.query_async::<(i64,)>(client).await })
            );
            tokio::select! {
                reply = &mut op => panic!("unexpected early reply {reply:?}"),
                () = async {
                    commands(&mut peer, &["MULTI", "DEL", "EXEC"]).await;
                    advance(LIMIT / 2).await;
                    // The one-byte pipe proves the driver read the partial reply.
                    peer.write_all(b"+OK\r\n+QUEUED\r\n*1\r\n:1\r").await.unwrap();
                } => (),
            }
            // The idle deadline is now later than the operation deadline.
            let tick = Duration::from_millis(1);
            advance(LIMIT / 2 - tick).await;
            assert!(
                op.as_mut().now_or_never().is_none(),
                "early pipeline timeout"
            );
            advance(tick).await;
            let reply = op
                .as_mut()
                .now_or_never()
                .expect("missing pipeline operation cutoff");
            assert!(reply.unwrap_err().is_timeout());
        }
        assert!(session.socket.is_none());
        closed(&mut peer).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn plaintext_failover_and_the_next_command_get_fresh_budgets() {
    controlled(async {
        let a = listener().await;
        let b = listener().await;
        let addresses = vec![a.local_addr().unwrap(), b.local_addr().unwrap()];
        let task = tokio::spawn(async move {
            Session::open(
                LIMIT,
                async { Ok((addresses, None)) },
                &RedisConnectionInfo::default(),
                Purpose::Auth,
            )
            .await
        });
        let (mut stalled, _) = a.accept().await.unwrap();
        commands(&mut stalled, &["CLIENT", "CLIENT"]).await;
        advance(LIMIT).await;
        let (mut healthy, _) = b.accept().await.unwrap();
        closed(&mut stalled).await;
        commands(&mut healthy, &["CLIENT", "CLIENT"]).await;
        advance(LIMIT - SECOND).await;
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
async fn kv_can_move_past_partial_client_metadata_but_not_a_database_reply() {
    controlled(async {
        for db in [0, 3] {
            let a = listener().await;
            let b = listener().await;
            let addresses = vec![a.local_addr().unwrap(), b.local_addr().unwrap()];
            let mut task = tokio::spawn(async move {
                let info = RedisConnectionInfo {
                    db,
                    ..Default::default()
                };
                Session::open(
                    LIMIT,
                    async { Ok((addresses, None)) },
                    &info,
                    Purpose::PublicKv(KvTimeouts::default()),
                )
                .await
            });
            let (mut peer, _) = a.accept().await.unwrap();
            // These setup commands share one pipeline and decoder.
            if db != 0 {
                commands(&mut peer, &["SELECT", "CLIENT", "CLIENT"]).await;
            } else {
                commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            }
            peer.write_all(b"+O").await.unwrap();
            peer.shutdown().await.unwrap();
            let (mut healthy, _) = tokio::select! {
                result = &mut task => {
                    let reason = result.unwrap().err().unwrap().to_string();
                    assert_ne!(db, 0, "stopped on optional metadata: {reason}");
                    assert!(reason.contains("incomplete"));
                    continue;
                }
                next = b.accept() => next.unwrap(),
            };
            assert_eq!(db, 0, "retried an ambiguous database choice");
            commands(&mut healthy, &["CLIENT", "CLIENT"]).await;
            advance(LIMIT - SECOND).await;
            healthy.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
            drop(task.await.unwrap().unwrap());
            closed(&mut healthy).await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn only_partial_client_metadata_can_time_out_as_a_transport_failure() {
    controlled(async {
        for (purpose, retry) in [
            (Purpose::PublicKv(KvTimeouts::default()), true),
            (Purpose::Auth, false),
        ] {
            let (io, mut peer) = tokio::io::duplex(1);
            let task = tokio::spawn(async move {
                setup(
                    io,
                    &RedisConnectionInfo::default(),
                    Instant::now() + LIMIT,
                    purpose,
                )
                .await
            });
            commands(&mut peer, &["CLIENT", "CLIENT"]).await;
            // A capacity of one proves the driver read part of a reply before expiry.
            peer.write_all(b"+OK\r\n+O").await.unwrap();
            advance(LIMIT).await;
            let failure = task.await.unwrap().err().unwrap();
            if retry {
                assert!(matches!(failure, Failure::Timeout));
            } else {
                assert!(matches!(failure, Failure::IncompleteTimeout));
            }
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn tcp_refusal_reports_the_peer_and_allows_tls_to_try_the_next_address() {
    controlled(async {
        // A bound non-listening port need not refuse a connection on all
        // kernels. Inject only the refusal, then use real TCP and verified TLS.
        let address = SocketAddr::from(([127, 0, 0, 1], 0));
        let label = "fixture-user";
        let info = redis_tls::connection_info(&format!("redis://{label}@{address}/3")).unwrap();
        let refused = || std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        let error = Session::open_with(
            LIMIT,
            async { Ok((vec![address], None)) },
            &info.redis,
            Purpose::Auth,
            |_| std::future::ready(Err(refused())),
        )
        .await
        .err()
        .unwrap()
        .to_string();
        assert!(
            error.contains(&address.to_string()) && error.contains("ConnectionRefused"),
            "{error}"
        );
        assert!(!error.contains(label) && !error.contains("redis://"));

        let (accept, tls) = tls_pair();
        let server = listener().await;
        let healthy = server.local_addr().unwrap();
        let mut task = tokio::spawn(async move {
            let mut attempts = Vec::new();
            let session = Session::open_with(
                LIMIT,
                async { Ok((vec![address, healthy], Some(tls))) },
                &RedisConnectionInfo::default(),
                Purpose::Auth,
                |addr| {
                    attempts.push(addr);
                    async move {
                        if addr == address {
                            Err(refused())
                        } else {
                            TcpStream::connect(addr).await
                        }
                    }
                },
            )
            .await;
            assert_eq!(attempts, [address, healthy]);
            session
        });
        let (stream, _) = tokio::select! {
            result = server.accept() => result.unwrap(),
            _ = &mut task => panic!("startup did not reach the second address"),
        };
        let mut peer = accept.accept(stream).await.unwrap();
        assert_eq!(peer.get_ref().1.server_name(), Some("redis.test"));
        commands(&mut peer, &["CLIENT", "CLIENT"]).await;
        peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        drop(task.await.unwrap().unwrap());
        closed(&mut peer).await;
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
            Session::open(LIMIT, async { Ok((addresses, None)) }, &db, Purpose::Auth).await
        });
        let (mut peer, _) = a.accept().await.unwrap();
        commands(&mut peer, &["SELECT", "CLIENT", "CLIENT"]).await;
        peer.write_all(b"-ERR private-detail\r\n+OK\r\n+OK\r\n")
            .await
            .unwrap();
        tokio::select! {
            _ = b.accept() => panic!("retried a rejected SELECT"),
            result = task => {
                let message = result.unwrap().err().unwrap().to_string();
                assert!(message.contains("rejected") && !message.contains("private-detail"));
            }
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_login_rejection_is_final_even_when_the_peer_closes() {
    for purpose in [Purpose::Auth, Purpose::PublicKv(KvTimeouts::default())] {
        let (io, mut peer) = tokio::io::duplex(1024);
        let info = RedisConnectionInfo {
            password: Some("fixture".into()),
            ..Default::default()
        };
        let connect = setup(io, &info, Instant::now() + LIMIT, purpose);
        let respond = async move {
            commands(&mut peer, &["AUTH", "CLIENT", "CLIENT"]).await;
            peer.write_all(b"-WRONGPASS refused\r\n+OK\r\n+OK\r\n")
                .await
                .unwrap();
        };
        let (result, _) = tokio::join!(connect, respond);
        assert!(matches!(result, Err(Failure::Stop(_))));
    }
}

#[tokio::test(start_paused = true)]
async fn preserve_a_complete_final_reply_when_the_driver_also_observes_eof() {
    // One poll can deliver the final reply and see EOF. A truncated reply
    // must still fail, and neither socket may be used again.
    for complete in [false, true] {
        let (io, mut peer) = tokio::io::duplex(1024);
        let client = async {
            let socket = setup(
                io,
                &RedisConnectionInfo::default(),
                Instant::now() + LIMIT,
                Purpose::Auth,
            )
            .await
            .unwrap();
            let mut session = Session {
                socket: Some(socket),
                command_wait: CommandWait::Internal(LIMIT),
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
                let socket = setup(
                    io,
                    &RedisConnectionInfo::default(),
                    Instant::now() + LIMIT,
                    Purpose::Auth,
                )
                .await
                .unwrap();
                let mut session = Session {
                    socket: Some(socket),
                    command_wait: CommandWait::Internal(LIMIT),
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
