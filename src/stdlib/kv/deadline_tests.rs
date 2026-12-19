use super::*;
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("valkey://{}/0", listener.local_addr().unwrap());
    // Keep the handle alive across failure. No second operation is allowed
    // until the server has independently observed the first socket close.
    let (resume, gate) = std::sync::mpsc::channel();
    let (done, result) = tokio::sync::oneshot::channel();
    let client = tokio::task::spawn_blocking(move || {
        TEST_RUNTIME.set(Some(tokio::runtime::Handle::current()));
        let store = open_scoped_kv(&url).unwrap();
        let h = store.value();
        let (first, decision) = crate::stdlib::jobs::outcome::perform(|| match exchange {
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
    // A transport failure, not elapsed time, makes this reply incomplete.
    // The client must retire this socket before the next operation.
    peer.shutdown().await.unwrap();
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
