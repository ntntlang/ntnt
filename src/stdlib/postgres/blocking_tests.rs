//! Auth-store connects against stand-ins that accept the socket, then stop at
//! one protocol step for good. Real time: the configured deadline is the only
//! way such a call can end, and HANG_GUARD fails a call that never ends.
use crate::system_fixture::HANG_GUARD;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;

const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];
const AUTH_OK: &[u8] = b"R\0\0\0\x08\0\0\0\0";
// ParameterStatus "a" = "b": valid, repeatable, never ReadyForQuery.
const PARAMETER: &[u8] = b"S\0\0\0\x08a\0b\0";

/// Connect on another thread, as the auth store does, under the hang guard.
fn open(url: String) -> Result<(), String> {
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || done.send(super::connect(&url).map(drop)));
    result
        .recv_timeout(HANG_GUARD)
        .expect("auth-store connect did not return")
}

/// A stand-in on its own thread. Its report arrives once `serve` returns.
fn stand_in<T: Send + 'static>(
    serve: impl FnOnce(&TcpListener) -> T + Send + 'static,
) -> (u16, mpsc::Receiver<T>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (report, reported) = mpsc::channel();
    std::thread::spawn(move || report.send(serve(&server)));
    (port, reported)
}

fn accept(server: &TcpListener) -> TcpStream {
    let stream = server.accept().unwrap().0;
    // Bounds the stand-in's own reads if the client never closes.
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream
}

fn startup(stream: &mut TcpStream) {
    let mut length = [0; 4];
    stream.read_exact(&mut length).unwrap();
    let length = u32::from_be_bytes(length) as usize;
    assert!((8..4096).contains(&length), "startup length {length}");
    let mut body = vec![0; length - 4];
    stream.read_exact(&mut body).unwrap();
    assert_eq!(body[..4], 196608u32.to_be_bytes(), "protocol 3.0");
}

/// Everything else the client sends on this socket before it closes it.
fn rest(stream: &mut TcpStream) -> Vec<u8> {
    let mut rest = Vec::new();
    match stream.read_to_end(&mut rest) {
        Ok(_) => rest,
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ) =>
        {
            rest
        }
        Err(e) => panic!("the client kept the stalled socket open: {e}"),
    }
}

fn report(reported: mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    reported
        .recv_timeout(HANG_GUARD)
        .expect("stand-in did not finish")
}

#[test]
fn a_silent_ssl_request_reply_fails_the_call_and_closes_the_socket() {
    let (port, reported) = stand_in(|server| {
        let mut stream = accept(server);
        let mut request = [0; 8];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(request, SSL_REQUEST);
        rest(&mut stream)
    });
    let error = open(format!(
        "host=127.0.0.1 port={port} user=ntnt dbname=ntnt sslmode=require connect_timeout=1"
    ))
    .unwrap_err();
    assert!(error.contains("within 1s"), "{error}");
    assert_eq!(report(reported), b"", "nothing follows the SSLRequest");
}

#[test]
fn repeated_silent_logins_each_fail_and_close_their_socket() {
    let (port, reported) = stand_in(|server| {
        let mut sent = Vec::new();
        for _ in 0..2 {
            let mut stream = accept(server);
            startup(&mut stream);
            sent.extend(rest(&mut stream));
        }
        sent
    });
    let url = format!("host=127.0.0.1 port={port} user=ntnt dbname=ntnt connect_timeout=1");
    for _ in 0..2 {
        let error = open(url.clone()).unwrap_err();
        assert!(error.contains("setup did not finish within 1s"), "{error}");
    }
    // No statement, retry or Terminate went to a timed-out login.
    assert_eq!(report(reported), b"");
}

#[test]
fn endless_login_progress_does_not_extend_the_deadline() {
    let (port, reported) = stand_in(|server| {
        let mut stream = accept(server);
        startup(&mut stream);
        stream.set_nodelay(true).unwrap();
        stream.write_all(AUTH_OK).unwrap();
        // A byte at a time, without end, until the client closes the socket.
        let error = 'trickle: loop {
            for byte in PARAMETER {
                if let Err(error) = stream.write_all(&[*byte]) {
                    break 'trickle error;
                }
            }
        };
        assert!(
            matches!(
                error.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ),
            "{error}"
        );
        rest(&mut stream)
    });
    let error = open(format!(
        "host=127.0.0.1 port={port} user=ntnt dbname=ntnt connect_timeout=1"
    ))
    .unwrap_err();
    assert!(error.contains("within 1s"), "{error}");
    report(reported);
}

#[test]
fn each_stalled_host_gets_its_own_attempt_and_budget() {
    let stall = || {
        stand_in(|server| {
            let mut stream = accept(server);
            startup(&mut stream);
            rest(&mut stream)
        })
    };
    let (first, first_report) = stall();
    let (second, second_report) = stall();
    let error = open(format!(
        "host=127.0.0.1,127.0.0.1 port={first},{second} user=ntnt dbname=ntnt connect_timeout=1"
    ))
    .unwrap_err();
    assert!(
        error.contains("within 1s") && error.contains("(host 2 of 2)"),
        "{error}"
    );
    assert_eq!(report(first_report), b"");
    assert_eq!(report(second_report), b"");
}

#[test]
fn a_stalled_tls_handshake_keeps_its_diagnostic() {
    let (port, reported) = stand_in(|server| {
        let mut stream = accept(server);
        let mut request = [0; 8];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(request, SSL_REQUEST);
        stream.write_all(b"S").unwrap();
        // The ClientHello arrives; the handshake never continues.
        rest(&mut stream)
    });
    let error = open(format!(
        "host=127.0.0.1 port={port} user=ntnt dbname=ntnt sslmode=require connect_timeout=1"
    ))
    .unwrap_err();
    assert!(
        error.contains("did not complete the TLS handshake within 1s")
            && error.contains("No plaintext fallback"),
        "{error}"
    );
    assert_eq!(report(reported).first(), Some(&0x16), "a TLS record");
}

#[test]
#[ignore = "requires NTNT_AUTH_TEST_POSTGRES_URL"]
fn a_dropped_session_ends_its_server_backend() {
    use super::GenericClient;
    use std::time::Instant;
    let url = std::env::var("NTNT_AUTH_TEST_POSTGRES_URL").expect("disposable PostgreSQL URL");
    let mut observer = super::connect(&url).unwrap();
    let mut session = super::connect(&url).unwrap();
    let pid: i32 = session
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    drop(session);
    // Terminate went out before the drop returned; the server may still be
    // removing the backend.
    let end = Instant::now() + HANG_GUARD;
    while observer
        .query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE pid = $1",
            &[&pid],
        )
        .unwrap()
        .get::<_, i64>(0)
        != 0
    {
        assert!(Instant::now() < end, "backend {pid} outlived its session");
    }
}
