//! A full server makes room by closing its most silent connection.

#[path = "support/system_fixture.rs"]
mod fixture;

use fixture::HANG_GUARD;
use futures_util::{SinkExt, StreamExt};
use ntnt::stdlib::http_bridge::{BridgeResponse, HandlerRequest, InterpreterHandle};
use ntnt::stdlib::http_server_async::{serve_on_listener, AsyncServerConfig, AsyncServerState};
use ntnt::stdlib::websocket::{OriginPolicy, WsSpec};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

/// A server whose handlers answer only when the test does.
struct Server {
    addr: SocketAddr,
    requests: flume::Receiver<HandlerRequest>,
}

impl Server {
    async fn start(max_connections: usize) -> Self {
        let (tx, requests) = flume::bounded(8);
        let routes = Arc::new(AsyncServerState::new());
        for method in ["GET", "POST"] {
            routes.register_route(method, "/", "handler").await;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_on_listener(
            listener,
            AsyncServerConfig {
                max_connections,
                // Not the subject, and no stalled runner may reach it.
                request_timeout_secs: 86_400,
                ..Default::default()
            },
            Arc::new(InterpreterHandle::new(tx)),
            routes,
        ));
        Self { addr, requests }
    }

    async fn send(&self, bytes: &str) -> TcpStream {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(bytes.as_bytes()).await.unwrap();
        stream
    }

    /// The next request to reach a handler.
    async fn handler(&self) -> HandlerRequest {
        within(self.requests.recv_async()).await.unwrap()
    }

    /// A new connection's request, answered. The connection stays open.
    async fn serve_one(&self) -> TcpStream {
        let mut stream = self.send(GET).await;
        answer(self.handler().await);
        expect_ok(&mut stream).await;
        stream
    }
}

const GET: &str = "GET / HTTP/1.1\r\nHost: test\r\n\r\n";

async fn within<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(HANG_GUARD, work)
        .await
        .expect("the server stopped answering")
}

fn answer(request: HandlerRequest) {
    let _ = request.reply_tx.send(response(None));
}

fn response(ws: Option<WsSpec>) -> BridgeResponse {
    BridgeResponse {
        status: 200,
        headers: Vec::new(),
        body: "ok".into(),
        sse: None,
        file: None,
        ws,
    }
}

async fn expect_ok(stream: &mut TcpStream) {
    let mut reply = Vec::new();
    // The body is one chunk and then the last, empty one.
    while !reply.ends_with(b"ok\r\n0\r\n\r\n") {
        assert_ne!(within(stream.read_buf(&mut reply)).await.unwrap(), 0);
    }
    assert!(reply.starts_with(b"HTTP/1.1 200"));
}

/// Closed without a reply, by an end of stream or a reset.
async fn expect_closed(mut stream: TcpStream) {
    let mut rest = Vec::new();
    let _ = within(stream.read_to_end(&mut rest)).await;
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
}

#[tokio::test]
async fn new_connections_replace_the_most_silent_and_never_one_being_handled() {
    let server = Server::start(3).await;
    // The first to arrive and the longest silent, but a handler has its request.
    let mut working = server.send(GET).await;
    let held = server.handler().await;

    let idle = server.serve_one().await;
    // The rest of these headers never comes. Its place counts from here.
    let unfinished = server.send("GET / HTTP/1.1\r\nHost: test\r\nX-A: ").await;

    // Two new visitors take those places, the most silent first.
    let first = server.serve_one().await;
    expect_closed(idle).await;
    let second = server.serve_one().await;
    expect_closed(unfinished).await;

    // Using a connection keeps it: the other one goes.
    let mut first = first;
    first.write_all(GET.as_bytes()).await.unwrap();
    answer(server.handler().await);
    expect_ok(&mut first).await;
    let _third = server.serve_one().await;
    expect_closed(second).await;

    answer(held);
    expect_ok(&mut working).await;
}

#[tokio::test]
async fn an_unfinished_upload_does_not_keep_its_place() {
    let server = Server::start(1).await;
    let mut upload = server
        .send("POST / HTTP/1.1\r\nHost: test\r\nExpect: 100-continue\r\nContent-Length: 10\r\n\r\n")
        .await;
    // The server is reading the body once it asks for it.
    let mut ready = [0; 25];
    within(upload.read_exact(&mut ready)).await.unwrap();
    assert!(ready.starts_with(b"HTTP/1.1 100"));
    upload.write_all(b"half").await.unwrap();

    server.serve_one().await;
    expect_closed(upload).await;
}

#[tokio::test]
async fn an_upgraded_connection_still_counts() {
    let server = Server::start(1).await;
    let url = format!("ws://{}/", server.addr);
    let connecting = tokio::spawn(tokio_tungstenite::connect_async(url));
    let upgrade = WsSpec::echo(OriginPolicy {
        allowed: vec![],
        allow_missing: true,
        allow_loopback: false,
    });
    let request = server.handler().await;
    assert!(request.reply_tx.send(response(Some(upgrade))).is_ok());
    let (mut socket, _) = within(connecting).await.unwrap().unwrap();
    socket.send(Message::Text("hello".into())).await.unwrap();
    assert_eq!(
        within(socket.next()).await.unwrap().unwrap(),
        Message::Text("hello".into())
    );

    server.serve_one().await;
    assert!(!matches!(within(socket.next()).await, Some(Ok(_))));
}

/// The whole server under a small open file limit, as in a container.
#[cfg(unix)]
#[test]
fn silent_connections_leave_room_for_visitors_and_files() {
    use std::io::{Read, Write};
    let mut server = fixture::Fixture::start_with_command(
        r#"
import { text } from "std/http/server"
import { read_file } from "std/fs"
get("/", fn(req) { return text("read " + str(len(unwrap(read_file("fixture.tnt"))) > 0)) })
listen(0, map { "fixture": true, "readiness": "json" })
"#,
        &[("NTNT_WORKERS", "1")],
        |file| {
            let mut command = std::process::Command::new("sh");
            command
                .args(["-c", "ulimit -n 128; exec \"$0\" run \"$1\""])
                .arg(env!("CARGO_BIN_EXE_ntnt"))
                .arg(file);
            command
        },
    );
    let addr = server.ready();
    let connect = || {
        let stream = std::net::TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        stream
    };
    let _silent: Vec<_> = (0..200)
        .map(|_| {
            let mut stream = connect();
            stream.write_all(b"GET / HTTP/1.1\r\nHost: ").unwrap();
            stream
        })
        .collect();
    for _ in 0..3 {
        let mut visitor = connect();
        visitor
            .write_all(b"GET / HTTP/1.0\r\nHost: test\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        visitor.read_to_string(&mut reply).expect("a reply");
        assert!(reply.ends_with("read true"), "{reply}");
    }
    let log = server.stderr();
    assert_eq!(
        log.matches("all 96 connections are in use").count(),
        1,
        "{log}"
    );
}
