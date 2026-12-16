//! Loopback HTTP peers for client tests. Only acceptance is asynchronous, so a
//! test can stop a peer at any time; each accepted stream uses blocking I/O.
use crate::system_fixture::HANG_GUARD;
use std::io::Read;
use std::net::{TcpListener, TcpStream};

// Use the same blocking reader for raw, redirect and TLS fixtures, including
// platforms that inherit O_NONBLOCK.
pub fn blocking_stream(stream: TcpStream) -> TcpStream {
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
    stream
}

pub fn read_fixture_request(stream: &mut impl Read) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]);
            let len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + len {
                break;
            }
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

/// Serves each connection on `listener` until `done` resolves, then every
/// connection already queued in the kernel. Resolve `done` only after every
/// client has finished: a peer that then served nothing was never contacted.
pub fn serve_connections(
    listener: TcpListener,
    mut done: tokio::sync::oneshot::Receiver<()>,
    mut serve: impl FnMut(TcpStream),
) {
    // The drain must stop at WouldBlock instead of waiting for a client.
    listener.set_nonblocking(true).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        loop {
            let (stream, _) = tokio::select! {
                connection = listener.accept() => connection.unwrap(),
                _ = &mut done => break,
            };
            serve(blocking_stream(stream.into_std().unwrap()));
        }
        // Shutdown may be ready before the reactor reports a connection
        // already in the kernel queue. Check the nonblocking socket itself
        // before a test can conclude that a peer was untouched.
        let listener = listener.into_std().unwrap();
        loop {
            match listener.accept() {
                Ok((stream, _)) => serve(blocking_stream(stream)),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("drain queued HTTP requests: {e}"),
            }
        }
    });
}
