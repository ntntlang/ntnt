use super::*;
use crate::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
use crate::stdlib::jobs::outcome::perform;
use crate::stdlib::redis_setup::TEST_RUNTIME;
use crate::stdlib::redis_test_server::{closed, commands, controlled, HANG_GUARD};
use crate::stdlib::redis_tls::CONNECT_TIMEOUT as LIMIT;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::advance;

const PRIMARY: &str = "private-fixture-key";

async fn accept(server: &TcpListener) -> TcpStream {
    let (mut peer, _) = server.accept().await.unwrap();
    commands(&mut peer, &["CLIENT", "CLIENT"]).await;
    advance(LIMIT / 2).await;
    peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
    peer
}

#[derive(Clone, Copy, Debug)]
enum Exchange {
    Read,
    Write,
    Transaction,
    Hint,
    Cleanup,
    SetCleanup,
}

async fn check(exchange: Exchange) {
    check_stop(exchange, false).await;
}

async fn check_stop(exchange: Exchange, revoked: bool) {
    let now = tokio::time::Instant::now().into_std();
    let stop = Arc::new(CancelToken::with_parent_deadline(None, now + LIMIT * 2));
    let invocation = stop.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("valkey://{}/0", listener.local_addr().unwrap());
    // Keep the handle alive across failure. No second operation is allowed
    // until the server has independently observed the first socket close.
    let (resume, gate) = std::sync::mpsc::channel();
    let (done, result) = tokio::sync::oneshot::channel();
    let client = tokio::task::spawn_blocking(move || {
        TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
        let store = open_scoped_kv(&url, None).unwrap();
        let h = store.value();
        CURRENT_CANCEL_TOKEN.set(revoked.then_some(invocation));
        let (first, decision) = perform(|| match exchange {
            Exchange::Read | Exchange::Hint => kv_get(h, PRIMARY).map(|_| ()),
            Exchange::Write => kv_set_nx(h, "key", &Value::Int(1), None).map(|_| ()),
            Exchange::Transaction => kv_set(h, "jobs:pending:03:1:id", &Value::Int(1), None),
            Exchange::Cleanup => kv_del(h, PRIMARY).map(|_| ()),
            Exchange::SetCleanup => kv_set(h, PRIMARY, &Value::Int(1), None),
        });
        let expected = if matches!(exchange, Exchange::Cleanup | Exchange::SetCleanup) {
            "kv_cleanup_interrupted"
        } else {
            "kv_reply_lost"
        };
        CURRENT_CANCEL_TOKEN.take();
        assert_eq!(decision.reason, Some(expected));
        done.send(first.map_err(|e| e.to_string())).unwrap();
        if gate.recv_timeout(HANG_GUARD).is_ok() {
            if matches!(exchange, Exchange::Transaction) {
                assert!(kv_del(h, "jobs:pending:03:2:different").unwrap());
            } else {
                assert!(matches!(kv_get(h, "different").unwrap(), Value::Unit));
            }
        }
        TEST_RUNTIME.take();
    });
    let mut peer = accept(&listener).await;
    let partial: &[u8] = match exchange {
        Exchange::Read => {
            commands(&mut peer, &["GET"]).await;
            b"$-1\r"
        }
        Exchange::Write => {
            commands(&mut peer, &["SET"]).await;
            b"+OK\r"
        }
        Exchange::Transaction => {
            commands(&mut peer, &["TYPE"]).await;
            peer.write_all(b"+none\r\n").await.unwrap();
            commands(&mut peer, &["MULTI", "SET", "DEL", "ZADD", "EXEC"]).await;
            peer.write_all(b"+OK\r\n+QUEUED\r\n").await.unwrap();
            advance(LIMIT / 2).await;
            b"+QUEUED\r\n+QUEUED\r\n*3\r\n+OK\r\n:0\r\n:1\r"
        }
        Exchange::Hint => {
            commands(&mut peer, &["GET"]).await;
            peer.write_all(b"$1\r\n7\r\n").await.unwrap();
            commands(&mut peer, &["GET"]).await;
            b"$3\r\nint\r"
        }
        Exchange::Cleanup | Exchange::SetCleanup => {
            if matches!(exchange, Exchange::Cleanup) {
                commands(&mut peer, &["DEL"]).await;
                peer.write_all(b":1\r\n").await.unwrap();
            } else {
                commands(&mut peer, &["SET"]).await;
                peer.write_all(b"+OK\r\n").await.unwrap();
            }
            commands(&mut peer, &["DEL"]).await;
            b":0\r"
        }
    };
    peer.write_all(partial).await.unwrap();
    if revoked {
        // Leave the peer open and withhold the final byte until the caller
        // returns. A socket close from the server would mask the regression.
        if matches!(exchange, Exchange::Read) {
            // No cancel or clock notification: the lease timer must wake this read.
            advance(LIMIT * 2).await;
        } else {
            stop.cancel();
        }
    } else {
        peer.shutdown().await.unwrap();
    }
    let error = result.await.unwrap().unwrap_err();
    if matches!(
        exchange,
        Exchange::Hint | Exchange::Cleanup | Exchange::SetCleanup
    ) {
        use sha2::{Digest, Sha256};
        let tag = hex::encode(&Sha256::digest(PRIMARY.as_bytes())[..8]);
        assert!(error.contains(&format!("key_sha256={tag}")) && !error.contains(PRIMARY));
    }
    if matches!(exchange, Exchange::Cleanup | Exchange::SetCleanup) {
        assert!(error.contains("primary reply confirmed"), "{error}");
    }
    closed(&mut peer).await;
    resume.send(()).unwrap();
    let mut next = accept(&listener).await;
    // Reopening must not turn the setup budget into a command cutoff.
    let beyond_setup = LIMIT * 2;
    if matches!(exchange, Exchange::Transaction) {
        commands(&mut next, &["TYPE"]).await;
        advance(beyond_setup).await;
        next.write_all(b"+zset\r\n").await.unwrap();
        commands(&mut next, &["MULTI", "DEL", "DEL", "ZREM", "EXEC"]).await;
        advance(beyond_setup).await;
        next.write_all(b"+OK\r\n+QUEUED\r\n+QUEUED\r\n+QUEUED\r\n*3\r\n:1\r\n:0\r\n:1\r\n")
            .await
            .unwrap();
    } else {
        commands(&mut next, &["GET"]).await;
        advance(beyond_setup).await;
        next.write_all(b"$-1\r\n").await.unwrap();
    }
    client.await.unwrap();
    closed(&mut next).await;
}

#[tokio::test(start_paused = true)]
async fn queue_connection_setup_is_one_budget_with_a_private_worker_ceiling() {
    controlled(async {
        for (limit, ceiling) in [
            (LIMIT, None),
            (LIMIT, Some(LIMIT / 2)),
            (LIMIT / 2, Some(LIMIT)),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("redis://{}/7", listener.local_addr().unwrap());
            let client = tokio::task::spawn_blocking(move || {
                TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
                let policy = KvTimeouts {
                    connect: Some(limit),
                    ..Default::default()
                };
                let result = match ceiling {
                    Some(max) => open_private_queue(&url, max, policy),
                    None => open_queue_reader(&url, policy),
                };
                TEST_RUNTIME.take();
                result
                    .err()
                    .expect("setup succeeded with a partial reply")
                    .to_string()
            });
            let (mut peer, _) = listener.accept().await.unwrap();
            commands(&mut peer, &["SELECT", "CLIENT", "CLIENT"]).await;
            let budget = limit.min(ceiling.unwrap_or(limit));
            advance(budget / 2).await;
            peer.write_all(b"+OK\r\n+OK\r\n+OK\r").await.unwrap();
            advance(budget / 2).await;
            let err = client.await.unwrap();
            assert!(err.contains("timed out"), "{err}");
            closed(&mut peer).await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn queue_command_limits_survive_coordination_on_the_same_socket() {
    controlled(async {
        let short = conditional::job_socket_wait() / 4;
        for policy in [
            KvTimeouts {
                operation: Some(short),
                ..Default::default()
            },
            KvTimeouts {
                idle: Some(short),
                ..Default::default()
            },
        ] {
            for scan in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("valkey://{}/0", listener.local_addr().unwrap());
                let client = tokio::task::spawn_blocking(move || {
                    TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
                    let owner = open_queue_reader(&url, policy).unwrap();
                    let h = owner.value();
                    // The keeper uses a guarded call even on a caller's socket.
                    assert!(!job_leases::renew(h, "missing", "token", 30_000).unwrap());
                    let (result, decision) = perform(|| {
                        if scan {
                            kv_list(h, Some("jobs:data:")).map(drop)
                        } else {
                            kv_get(h, "jobs:data:test").map(drop)
                        }
                    });
                    TEST_RUNTIME.take();
                    assert!(result.is_err());
                    assert_eq!(decision.reason, Some("job_store_timeout"));
                });
                let mut peer = accept(&listener).await;
                commands(&mut peer, &["GET", "GET", "GET", "GET", "GET", "TIME"]).await;
                advance(short * 2).await;
                peer.write_all(b"$-1\r\n$-1\r\n$-1\r\n$-1\r\n$-1\r\n*2\r\n$1\r\n1\r\n$1\r\n0\r\n")
                    .await
                    .unwrap();
                commands(&mut peer, &[if scan { "SCAN" } else { "GET" }]).await;
                advance(short).await;
                closed(&mut peer).await;
                client.await.unwrap();
            }
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn queue_command_hint_timeout_blocks_retry_but_confirmed_cleanup_does_not() {
    controlled(async {
        for read in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("redis://{}/0", listener.local_addr().unwrap());
            let client = tokio::task::spawn_blocking(move || {
                TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
                let owner = open_queue_reader(
                    &url,
                    KvTimeouts {
                        operation: Some(LIMIT),
                        ..Default::default()
                    },
                )
                .unwrap();
                let h = owner.value();
                let (_, decision) = perform(|| {
                    let key = "jobs:paused:demo";
                    if read {
                        assert!(kv_get(h, key).is_err());
                    } else {
                        kv_set(h, key, &Value::String("1".into()), None).unwrap();
                    }
                    Err::<(), _>("translated")
                });
                TEST_RUNTIME.take();
                decision.reason
            });
            let mut peer = accept(&listener).await;
            if read {
                commands(&mut peer, &["GET"]).await;
                peer.write_all(b"$1\r\n1\r\n").await.unwrap();
                commands(&mut peer, &["GET"]).await;
            } else {
                commands(&mut peer, &["SET"]).await;
                peer.write_all(b"+OK\r\n").await.unwrap();
                commands(&mut peer, &["DEL"]).await;
            }
            advance(LIMIT).await;
            closed(&mut peer).await;
            assert_eq!(client.await.unwrap(), read.then_some("job_store_timeout"));
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn queue_command_guard_can_shorten_but_not_extend_internal_waits() {
    controlled(async {
        let guard = conditional::job_socket_wait();
        for (idle, total, cutoff) in [
            (guard * 3, guard * 4, guard),
            (guard / 2, guard * 2, guard / 2),
            (guard * 2, guard / 4, guard / 4),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("redis://{}/0", listener.local_addr().unwrap());
            let client = tokio::task::spawn_blocking(move || {
                TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
                let owner = open_private_queue(
                    &url,
                    LIMIT,
                    KvTimeouts {
                        connect: Some(LIMIT),
                        operation: Some(total),
                        idle: Some(idle),
                    },
                )
                .unwrap();
                let h = owner.value();
                // The same guarded read has different callers.
                assert!(conditional::read_for_settlement(h, "primary")
                    .unwrap()
                    .is_none());
                assert!(conditional::read(h, "primary").unwrap().is_none());
                let (result, decision) = perform(|| conditional::read(h, "primary"));
                TEST_RUNTIME.take();
                assert!(result.is_err());
                assert_eq!(decision.reason, Some("job_store_timeout"));
            });
            let mut peer = accept(&listener).await;
            commands(&mut peer, &["MGET"]).await;
            advance(guard * 3 / 4).await;
            peer.write_all(b"*2\r\n$-1\r\n$-1\r\n").await.unwrap();
            commands(&mut peer, &["MGET"]).await;
            advance(cutoff - Duration::from_millis(1)).await;
            peer.write_all(b"*2\r\n$-1\r\n$-1\r\n").await.unwrap();
            commands(&mut peer, &["MGET"]).await;
            advance(cutoff).await;
            closed(&mut peer).await;
            client.await.unwrap();
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn queue_connection_setup_does_not_limit_an_ordinary_command_after_guarded_io() {
    controlled(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("valkey://{}/0", listener.local_addr().unwrap());
        let client = tokio::task::spawn_blocking(move || {
            TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
            let owner = open_queue_reader(
                &url,
                KvTimeouts {
                    connect: Some(LIMIT),
                    ..Default::default()
                },
            )
            .unwrap();
            let handle = owner.value();
            job_leases::format::inspect(handle).unwrap();
            assert!(matches!(kv_get(handle, "missing").unwrap(), Value::Unit));
            assert!(conditional::read(handle, "missing").is_err());
            TEST_RUNTIME.take();
        });
        let mut peer = accept(&listener).await;
        commands(&mut peer, &["GET", "PTTL"]).await;
        peer.write_all(b"$12\r\nntnt-jobs-v1\r\n:-1\r\n")
            .await
            .unwrap();
        commands(&mut peer, &["GET"]).await;
        advance(LIMIT * 2).await;
        peer.write_all(b"$-1\r\n").await.unwrap();
        commands(&mut peer, &["MGET"]).await;
        advance(conditional::job_socket_wait()).await;
        closed(&mut peer).await;
        client.await.unwrap();
    })
    .await;
}

#[test]
fn revoked_job_can_leave_a_handle_held_by_an_unrelated_caller() {
    check_contended(|h| native_counter_delta(h, "effect", 1).map(|_| ()));
}

#[test]
fn revoked_job_can_leave_a_contended_set_nx() {
    check_contended(|h| kv_set_nx(h, "effect", &Value::Int(1), None).map(|_| ()));
}

fn check_contended(call: impl FnOnce(&Value) -> Result<()>) {
    use crate::stdlib::redis_test_server as peer;
    let server = peer::start(vec![peer::Plan::Serve], None);
    let store = open_scoped_kv(&format!("redis://127.0.0.1:{}", server.port), None).unwrap();
    let shared = get_redis_kv(store.value()).unwrap();
    let (held, locked) = std::sync::mpsc::channel();
    let (resume, gate) = std::sync::mpsc::channel();
    let owner = std::thread::spawn(move || {
        let mut owner = shared.lock().unwrap();
        held.send(()).unwrap();
        gate.recv_timeout(HANG_GUARD)
            .expect("cancelled waiter stuck");
        assert!(owner.get("owner").unwrap().is_none());
    });
    locked.recv_timeout(HANG_GUARD).unwrap();
    let token = Arc::new(CancelToken::new());
    CURRENT_CANCEL_TOKEN.set(Some(token.clone()));
    CANCEL_ON_CONTENTION.set(true);
    let (result, decision) = perform(|| call(store.value()));
    CURRENT_CANCEL_TOKEN.take();
    resume.send(()).unwrap();
    owner.join().unwrap();
    assert!(token.is_cancelled() && result.is_err());
    assert_eq!(decision.reason, None);
    drop(store);
    let peer::Event::Served { commands, .. } = server.next() else {
        panic!()
    };
    assert_eq!(commands, ["CLIENT", "CLIENT", "GET"]);
}

thread_local! {
    pub(super) static CANCEL_ON_CONTENTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[tokio::test(start_paused = true)]
async fn renewed_job_finishes_the_same_request_after_its_original_deadline() {
    controlled(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}/0", listener.local_addr().unwrap());
        let now = tokio::time::Instant::now().into_std();
        let stop = Arc::new(CancelToken::with_parent_deadline(None, now + LIMIT));
        let invocation = stop.clone();
        let client = tokio::task::spawn_blocking(move || {
            TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
            let mut kv = RedisKV::new(&url).unwrap();
            CURRENT_CANCEL_TOKEN.set(Some(invocation));
            let (result, decision) = perform(|| kv.incr("effect", 1));
            CURRENT_CANCEL_TOKEN.take();
            TEST_RUNTIME.take();
            assert_eq!(result.unwrap(), 1);
            assert_eq!(decision.reason, None);
        });
        let mut peer = accept(&listener).await;
        commands(&mut peer, &["EVALSHA"]).await;
        assert!(stop.renew_deadline(now + LIMIT * 2));
        advance(LIMIT).await;
        assert!(!stop.is_cancelled());
        peer.write_all(b":1\r\n").await.unwrap();
        client.await.unwrap();
        closed(&mut peer).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn job_expiry_releases_a_pending_read_without_an_explicit_stop() {
    controlled(check_stop(Exchange::Read, true)).await;
}

#[tokio::test(start_paused = true)]
async fn revoked_job_retires_its_own_silent_command() {
    controlled(check_stop(Exchange::Write, true)).await;
}

#[tokio::test(start_paused = true)]
async fn revoked_job_retires_its_own_silent_pipeline() {
    controlled(check_stop(Exchange::Transaction, true)).await;
}

#[tokio::test(start_paused = true)]
async fn revoked_job_keeps_confirmed_primary_evidence() {
    controlled(check_stop(Exchange::Cleanup, true)).await;
}

#[tokio::test(start_paused = true)]
async fn revoked_job_interrupts_scoped_setup_before_any_application_command() {
    controlled(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("valkey://{}/2", listener.local_addr().unwrap());
        let stop = Arc::new(CancelToken::new());
        let parent = stop.clone();
        let client = tokio::task::spawn_blocking(move || {
            TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
            let now = std::time::Instant::now();
            let token = Arc::new(CancelToken::with_parent_deadline(Some(parent), now + LIMIT));
            token.set_test_now(now);
            CURRENT_CANCEL_TOKEN.set(Some(token));
            let (result, decision) = perform(|| open_scoped_kv(&url, None));
            CURRENT_CANCEL_TOKEN.take();
            TEST_RUNTIME.take();
            assert!(result.is_err());
            assert_eq!(decision.reason, None);
        });
        let (mut peer, _) = listener.accept().await.unwrap();
        commands(&mut peer, &["SELECT", "CLIENT", "CLIENT"]).await;
        stop.cancel();
        closed(&mut peer).await;
        client.await.unwrap();
    })
    .await;
}

#[test]
fn revoked_before_dispatch_does_not_report_a_lost_reply() {
    use crate::stdlib::redis_test_server as peer;
    let server = peer::start(vec![peer::Plan::Serve], None);
    let mut kv = RedisKV::new(&format!("redis://127.0.0.1:{}", server.port)).unwrap();
    // Cancellation wins after handle acquisition, before polling a command.
    let stop = Arc::new(CancelToken::new());
    stop.cancel();
    CURRENT_CANCEL_TOKEN.set(Some(stop));
    let (set, command) = perform(|| kv.set_nx("key", &Value::Int(1), None));
    let (pipe, transaction) = perform(|| kv.conn.pipeline::<()>(redis::pipe().del("key")));
    let (cleanup, confirmed) = perform(|| kv.conn.cleanup_hint(PRIMARY, "del"));
    CURRENT_CANCEL_TOKEN.take();
    assert!(set.is_err() && pipe.is_err() && cleanup.is_err());
    assert!(kv.get("other").unwrap().is_none());
    drop(kv);
    let peer::Event::Served { commands, .. } = server.next() else {
        panic!()
    };
    assert_eq!(commands, ["CLIENT", "CLIENT", "GET"]);
    assert_eq!(command.reason, None);
    assert_eq!(transaction.reason, None);
    assert_eq!(confirmed.reason, Some("kv_cleanup_interrupted"));
}

#[test]
fn revoked_job_does_not_send_a_command_on_an_idle_shared_handle() {
    use crate::stdlib::redis_test_server as peer;
    let server = peer::start(vec![peer::Plan::Serve], None);
    let store = open_scoped_kv(&format!("redis://127.0.0.1:{}", server.port), None).unwrap();
    let stop = Arc::new(CancelToken::new());
    stop.cancel();
    CURRENT_CANCEL_TOKEN.set(Some(stop));
    let (result, decision) = perform(|| native_counter_delta(store.value(), "effect", 1));
    // Same thread, same live handle, no job invocation. The task token must
    // not leak into ordinary application operations.
    assert!(matches!(
        kv_get(store.value(), "other").unwrap(),
        Value::Unit
    ));
    CURRENT_CANCEL_TOKEN.take();
    assert!(result.is_err());
    assert_eq!(decision.reason, None);
    drop(store);
    let peer::Event::Served { commands, .. } = server.next() else {
        panic!()
    };
    assert!(!commands.iter().any(|s| s == "EVALSHA"), "{commands:?}");
    assert!(commands.iter().any(|s| s == "GET"));
}

#[tokio::test(start_paused = true)]
async fn only_setup_timeout_not_complete_rejection_blocks_worker_retry() {
    controlled(async {
        for timeout in [false, true] {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("redis://{}/2", server.local_addr().unwrap());
            let client = tokio::task::spawn_blocking(move || {
                TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
                let (result, decision) =
                    crate::stdlib::jobs::outcome::perform(|| RedisKV::new(&url));
                TEST_RUNTIME.take();
                assert!(result.is_err());
                decision.reason
            });
            let (mut peer, _) = server.accept().await.unwrap();
            commands(&mut peer, &["SELECT", "CLIENT", "CLIENT"]).await;
            if timeout {
                advance(LIMIT).await;
            } else {
                peer.write_all(b"-ERR database rejected\r\n+OK\r\n+OK\r\n")
                    .await
                    .unwrap();
            }
            assert_eq!(client.await.unwrap(), timeout.then_some("kv_setup_timeout"));
            closed(&mut peer).await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_read_is_not_a_miss() {
    controlled(check(Exchange::Read)).await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_write_is_not_replayed() {
    controlled(check(Exchange::Write)).await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_exec_is_not_replayed_and_a_later_slow_pipeline_succeeds() {
    controlled(check(Exchange::Transaction)).await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_legacy_hint_is_not_a_string() {
    controlled(check(Exchange::Hint)).await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_cleanup_preserves_the_confirmed_delete() {
    controlled(check(Exchange::Cleanup)).await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_cleanup_preserves_the_confirmed_set() {
    controlled(check(Exchange::SetCleanup)).await;
}

#[tokio::test(start_paused = true)]
async fn kv_options_apply_to_the_whole_pipeline_and_survive_reconnection() {
    controlled(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let client = tokio::task::spawn_blocking(move || {
            TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
            let module = create_kv_module();
            let Value::NativeFunction { func, .. } = module["open"] else {
                unreachable!()
            };
            let options = Value::Map(HashMap::from([
                ("operation_timeout_ms".into(), Value::Int(2000)),
                ("connect_timeout_ms".into(), Value::Int(1000)),
            ]));
            let Value::EnumValue { mut values, .. } = func(&[Value::String(url), options]).unwrap()
            else {
                unreachable!()
            };
            let mut h = values.remove(0);
            // Edits to a copied map must not change the registered budgets.
            if let Value::Map(m) = &mut h {
                m.insert("operation_timeout_ms".into(), Value::Int(1));
            }
            let (result, decision) =
                perform(|| kv_set(&h, "jobs:pending:03:1:id", &Value::Int(1), None));
            assert!(result.unwrap_err().to_string().contains("timed out"));
            assert_eq!(decision.reason, Some("kv_reply_lost"));
            let (result, decision) = perform(|| kv_get(&h, "other"));
            assert!(result.is_err());
            assert_eq!(decision.reason, Some("kv_setup_timeout"));
            assert!(matches!(kv_get(&h, "healthy").unwrap(), Value::Unit));
            let (result, decision) = perform(|| kv_del(&h, PRIMARY));
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("primary reply confirmed"));
            assert_eq!(decision.reason, Some("kv_cleanup_interrupted"));
            assert!(close_public_kv(&h).unwrap());
            TEST_RUNTIME.take();
        });
        let ms = Duration::from_millis;
        let (mut peer, _) = listener.accept().await.unwrap();
        commands(&mut peer, &["CLIENT", "CLIENT"]).await;
        advance(ms(999)).await;
        peer.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        commands(&mut peer, &["TYPE"]).await;
        advance(ms(1999)).await;
        peer.write_all(b"+none\r\n").await.unwrap();
        commands(&mut peer, &["MULTI", "SET", "DEL", "ZADD", "EXEC"]).await;
        // The duplex test separately drives partial EXEC progress byte by byte.
        advance(ms(2000)).await;
        closed(&mut peer).await;
        let (mut next, _) = listener.accept().await.unwrap();
        commands(&mut next, &["CLIENT", "CLIENT"]).await;
        advance(ms(1000)).await;
        closed(&mut next).await;
        let (mut healthy, _) = listener.accept().await.unwrap();
        commands(&mut healthy, &["CLIENT", "CLIENT"]).await;
        healthy.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        commands(&mut healthy, &["GET"]).await;
        advance(ms(1999)).await;
        healthy.write_all(b"$-1\r\n").await.unwrap();
        commands(&mut healthy, &["DEL"]).await;
        healthy.write_all(b":1\r\n").await.unwrap();
        commands(&mut healthy, &["DEL"]).await;
        advance(ms(2000)).await;
        closed(&mut healthy).await;
        client.await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn slow_script_and_follow_up_read_do_not_inherit_the_setup_deadline() {
    controlled(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}/0", listener.local_addr().unwrap());
        let client = tokio::task::spawn_blocking(move || {
            TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
            let mut kv = RedisKV::new(&url).unwrap();
            assert_eq!(kv.incr("effect", 1).unwrap(), 1);
            assert!(kv.get("check").unwrap().is_none());
            TEST_RUNTIME.take();
        });
        let mut peer = accept(&listener).await;
        commands(&mut peer, &["EVALSHA"]).await;
        // Once sent, a delayed acknowledgement must finish the same request.
        advance(LIMIT * 2).await;
        peer.write_all(b":1\r\n").await.unwrap();
        commands(&mut peer, &["GET"]).await;
        for byte in b"$-1\r\n" {
            advance(LIMIT / 2).await;
            peer.write_all(&[*byte]).await.unwrap();
        }
        client.await.unwrap();
        closed(&mut peer).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn complete_envelope_needs_no_follow_up() {
    controlled(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}/0", listener.local_addr().unwrap());
        let client = tokio::task::spawn_blocking(move || {
            TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
            let mut kv = RedisKV::new(&url).unwrap();
            assert!(matches!(kv.get("typed").unwrap(), Some(Value::Int(7))));
            TEST_RUNTIME.take();
        });
        let mut peer = accept(&listener).await;
        commands(&mut peer, &["GET"]).await;
        let data = r#"{"__ntnt_t":"int","v":7}"#;
        peer.write_all(format!("${}\r\n{data}\r\n", data.len()).as_bytes())
            .await
            .unwrap();
        closed(&mut peer).await;
        client.await.unwrap();
    })
    .await;
}
