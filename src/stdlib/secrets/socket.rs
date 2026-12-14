//! Generic local secrets-agent protocol v1 over Unix domain sockets.
//!
//! Each lookup opens one Unix stream, writes exactly one newline-delimited JSON
//! request, half-closes the write side, reads one bounded newline-delimited JSON
//! response, performs an immediate nonblocking trailing-byte check, and closes
//! the stream. Requests contain only
//! `protocol`, a non-credential numeric `request_id`, `op = "get"`, and the
//! validated logical secret `name`. Responses echo `protocol` and `request_id`,
//! include the expected deployment authorization `scope`, and use one of:
//! `found`, `missing`, `access_denied`, `unavailable`, `invalid_request`, or
//! `invalid_configuration`. Only `found` includes `value`.
//!
//! Frames are limited to 64 KiB, values to 32 KiB, and the complete
//! connect/write/read attempt is bounded by one configured deadline. Unknown fields, extra frames,
//! version/request/scope mismatches, empty values, and malformed responses fail
//! closed without rendering response bytes.

use super::{
    validate_no_symlink_components, ProviderEndpointLabel, ProviderError, ProviderErrorKind,
    ProviderLookup, SecretProvider,
};
use serde::{Deserialize, Serialize};
use socket2::{Domain, SockAddr, Socket, Type};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::{FromRawFd, IntoRawFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const PROTOCOL_VERSION: u8 = 1;
const MAX_RESPONSE_SIZE: usize = 65_536;
const MAX_SECRET_SIZE: usize = 32_768;
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(not(test))]
fn attempt_now() -> Instant {
    Instant::now()
}
#[cfg(not(test))]
use libc::poll;
#[cfg(test)]
use tests::{now as attempt_now, poll};

fn remaining_until(deadline: Instant) -> std::io::Result<Duration> {
    deadline
        .checked_duration_since(attempt_now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "provider attempt deadline elapsed",
            )
        })
}

/// Wait until `stream` is ready for `events` or the attempt deadline passes.
///
/// The stream stays nonblocking and deadlines are enforced with `poll`, not
/// SO_RCVTIMEO/SO_SNDTIMEO: macOS rejects setting those options with EINVAL
/// once the peer has closed, even when its complete response is still
/// buffered. An agent that answers and closes immediately is valid.
fn wait_ready(
    stream: &UnixStream,
    events: libc::c_short,
    deadline: Instant,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(test)]
    let mut entering = events == libc::POLLIN;
    loop {
        let remaining = remaining_until(deadline)?;
        // Round up so a sub-millisecond remainder still waits.
        let timeout_ms = remaining
            .as_millis()
            .saturating_add(u128::from(remaining.subsec_nanos() % 1_000_000 != 0))
            .min(libc::c_int::MAX as u128) as libc::c_int;
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events,
            revents: 0,
        };
        // One agent handoff per WouldBlock, not per interrupted poll.
        #[cfg(test)]
        if std::mem::take(&mut entering) {
            tests::read_wait(timeout_ms);
        }
        // SAFETY: one valid pollfd for a descriptor owned by `stream`.
        match unsafe { poll(&mut descriptor, 1, timeout_ms) } {
            0 => continue, // re-checks the deadline
            n if n > 0 => return Ok(()),
            _ => {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

struct DeadlineWriter<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Write for DeadlineWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        loop {
            remaining_until(self.deadline)?;
            match self.stream.write(buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    wait_ready(self.stream, libc::POLLOUT, self.deadline)?
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // Unix streams are unbuffered; every byte was handed to `write`.
        Ok(())
    }
}

pub(super) struct SocketSecretProvider {
    path: PathBuf,
    endpoint: ProviderEndpointLabel,
    authorization_scope: String,
    timeout: Duration,
    trusted_root: Option<PathBuf>,
}

impl SocketSecretProvider {
    pub(super) fn new(
        path: PathBuf,
        endpoint: ProviderEndpointLabel,
        authorization_scope: String,
        timeout: Duration,
    ) -> Self {
        Self {
            path,
            endpoint,
            authorization_scope,
            timeout,
            trusted_root: None,
        }
    }

    pub(super) fn new_with_trusted_root(
        path: PathBuf,
        endpoint: ProviderEndpointLabel,
        authorization_scope: String,
        timeout: Duration,
        trusted_root: PathBuf,
    ) -> Self {
        Self {
            path,
            endpoint,
            authorization_scope,
            timeout,
            trusted_root: Some(trusted_root),
        }
    }

    fn error(&self, kind: ProviderErrorKind) -> ProviderError {
        ProviderError::new(kind, &self.endpoint)
    }

    fn connect(&self, deadline: Instant) -> std::result::Result<UnixStream, ProviderError> {
        if let Some(trusted_root) = &self.trusted_root {
            if self.path == *trusted_root
                || !self.path.starts_with(trusted_root)
                || validate_no_symlink_components(&self.path).is_err()
            {
                return Err(self.error(ProviderErrorKind::InvalidConfiguration));
            }
        }
        match std::fs::symlink_metadata(&self.path) {
            Ok(metadata)
                if metadata.file_type().is_symlink() || !metadata.file_type().is_socket() =>
            {
                return Err(self.error(ProviderErrorKind::InvalidConfiguration));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(self.error(ProviderErrorKind::Unavailable));
            }
            Err(_) => return Err(self.error(ProviderErrorKind::InvalidConfiguration)),
        }
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)
            .map_err(|_| self.error(ProviderErrorKind::Unavailable))?;
        let address = SockAddr::unix(&self.path)
            .map_err(|_| self.error(ProviderErrorKind::InvalidConfiguration))?;
        let connect_timeout =
            remaining_until(deadline).map_err(|_| self.error(ProviderErrorKind::Unavailable))?;
        socket
            .connect_timeout(&address, connect_timeout)
            .map_err(|_| self.error(ProviderErrorKind::Unavailable))?;

        // SAFETY: ownership of the live stream descriptor moves from socket2 to
        // UnixStream exactly once; `socket` cannot close it after `into_raw_fd`.
        let stream = unsafe { UnixStream::from_raw_fd(socket.into_raw_fd()) };
        // Stays nonblocking: every read and write waits with `wait_ready`.
        stream
            .set_nonblocking(true)
            .map_err(|_| self.error(ProviderErrorKind::Unavailable))?;
        #[cfg(test)]
        let _ = tests::CONNECT_COST.try_with(|cost| tests::advance(*cost));
        Ok(stream)
    }

    fn validate_response_header(
        &self,
        protocol: u8,
        response_request_id: u64,
        expected_request_id: u64,
        scope: &str,
    ) -> std::result::Result<(), ProviderError> {
        if protocol != PROTOCOL_VERSION || response_request_id != expected_request_id {
            return Err(self.error(ProviderErrorKind::InvalidConfiguration));
        }
        if scope != self.authorization_scope {
            return Err(self.error(ProviderErrorKind::AccessDenied));
        }
        Ok(())
    }

    fn write_request(
        &self,
        writer: &mut impl Write,
        name: &str,
    ) -> std::result::Result<u64, ProviderError> {
        let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        let request = SocketRequest {
            protocol: PROTOCOL_VERSION,
            request_id,
            op: "get",
            name,
            scope: &self.authorization_scope,
        };
        serde_json::to_writer(&mut *writer, &request)
            .map_err(|_| self.error(ProviderErrorKind::Unavailable))?;
        writer
            .write_all(b"\n")
            .and_then(|_| writer.flush())
            .map_err(|_| self.error(ProviderErrorKind::Unavailable))?;
        Ok(request_id)
    }

    fn read_response_frame(
        &self,
        stream: &mut UnixStream,
        deadline: Instant,
    ) -> std::result::Result<Zeroizing<Vec<u8>>, ProviderError> {
        let mut response = Zeroizing::new(Vec::with_capacity(1024));
        let mut chunk = Zeroizing::new([0_u8; 4096]);

        loop {
            remaining_until(deadline).map_err(|_| self.error(ProviderErrorKind::Unavailable))?;
            let remaining = MAX_RESPONSE_SIZE + 1 - response.len();
            let read_size = remaining.min(chunk.len());
            match stream.read(&mut chunk[..read_size]) {
                Ok(0) if response.len() >= MAX_RESPONSE_SIZE => {
                    return Err(self.error(ProviderErrorKind::InvalidConfiguration));
                }
                Ok(0) => return Err(self.error(ProviderErrorKind::Unavailable)),
                Ok(bytes_read) => {
                    let bytes = &chunk[..bytes_read];
                    if bytes.contains(&b'\r') {
                        return Err(self.error(ProviderErrorKind::InvalidConfiguration));
                    }
                    if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
                        response.extend_from_slice(&bytes[..=newline]);
                        if newline + 1 != bytes_read || response.len() > MAX_RESPONSE_SIZE {
                            return Err(self.error(ProviderErrorKind::InvalidConfiguration));
                        }

                        // The stream is nonblocking, so this is the immediate
                        // trailing-byte check.
                        let mut trailing = Zeroizing::new([0_u8; 1]);
                        match stream.read(&mut trailing[..]) {
                            Ok(0) => return Ok(response),
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::WouldBlock
                                        | std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::ConnectionAborted
                                ) =>
                            {
                                return Ok(response);
                            }
                            Ok(_) | Err(_) => {
                                return Err(self.error(ProviderErrorKind::InvalidConfiguration));
                            }
                        }
                    }

                    response.extend_from_slice(bytes);
                    if response.len() > MAX_RESPONSE_SIZE {
                        return Err(self.error(ProviderErrorKind::InvalidConfiguration));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    wait_ready(stream, libc::POLLIN, deadline)
                        .map_err(|_| self.error(ProviderErrorKind::Unavailable))?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error)
                    if response.len() >= MAX_RESPONSE_SIZE
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                {
                    return Err(self.error(ProviderErrorKind::InvalidConfiguration));
                }
                Err(_) => return Err(self.error(ProviderErrorKind::Unavailable)),
            }
        }
    }

    fn decode_response(
        &self,
        body: &[u8],
        request_id: u64,
    ) -> std::result::Result<ProviderLookup, ProviderError> {
        let parsed: SocketResponse = serde_json::from_slice(body)
            .map_err(|_| self.error(ProviderErrorKind::InvalidConfiguration))?;

        match parsed {
            SocketResponse::Found {
                protocol,
                request_id: response_request_id,
                scope,
                value,
            } => {
                self.validate_response_header(protocol, response_request_id, request_id, &scope)?;
                if value.is_empty() || value.len() > MAX_SECRET_SIZE {
                    return Err(self.error(ProviderErrorKind::InvalidConfiguration));
                }
                Ok(ProviderLookup::Found(value))
            }
            SocketResponse::Missing {
                protocol,
                request_id: response_request_id,
                scope,
            } => {
                self.validate_response_header(protocol, response_request_id, request_id, &scope)?;
                Ok(ProviderLookup::Missing)
            }
            SocketResponse::AccessDenied {
                protocol,
                request_id: response_request_id,
                scope,
            } => {
                self.validate_response_header(protocol, response_request_id, request_id, &scope)?;
                Err(self.error(ProviderErrorKind::AccessDenied))
            }
            SocketResponse::Unavailable {
                protocol,
                request_id: response_request_id,
                scope,
            } => {
                self.validate_response_header(protocol, response_request_id, request_id, &scope)?;
                Err(self.error(ProviderErrorKind::Unavailable))
            }
            SocketResponse::InvalidRequest {
                protocol,
                request_id: response_request_id,
                scope,
            } => {
                self.validate_response_header(protocol, response_request_id, request_id, &scope)?;
                Err(self.error(ProviderErrorKind::InvalidRequest))
            }
            SocketResponse::InvalidConfiguration {
                protocol,
                request_id: response_request_id,
                scope,
            } => {
                self.validate_response_header(protocol, response_request_id, request_id, &scope)?;
                Err(self.error(ProviderErrorKind::InvalidConfiguration))
            }
        }
    }
}

#[derive(Serialize)]
struct SocketRequest<'a> {
    protocol: u8,
    request_id: u64,
    op: &'static str,
    name: &'a str,
    scope: &'a str,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum SocketResponse {
    Found {
        protocol: u8,
        request_id: u64,
        scope: String,
        value: Zeroizing<String>,
    },
    Missing {
        protocol: u8,
        request_id: u64,
        scope: String,
    },
    AccessDenied {
        protocol: u8,
        request_id: u64,
        scope: String,
    },
    Unavailable {
        protocol: u8,
        request_id: u64,
        scope: String,
    },
    InvalidRequest {
        protocol: u8,
        request_id: u64,
        scope: String,
    },
    InvalidConfiguration {
        protocol: u8,
        request_id: u64,
        scope: String,
    },
}

impl SecretProvider for SocketSecretProvider {
    fn endpoint(&self) -> &ProviderEndpointLabel {
        &self.endpoint
    }

    fn authorization_scope(&self) -> &str {
        &self.authorization_scope
    }

    fn lookup(&self, name: &str) -> std::result::Result<ProviderLookup, ProviderError> {
        let deadline = attempt_now() + self.timeout;
        let mut stream = self.connect(deadline)?;
        let request_id = self.send_request(&mut stream, deadline, name)?;
        self.finish_lookup(&mut stream, deadline, request_id)
    }
}

impl SocketSecretProvider {
    fn send_request(
        &self,
        stream: &mut UnixStream,
        deadline: Instant,
        name: &str,
    ) -> std::result::Result<u64, ProviderError> {
        self.write_request(&mut DeadlineWriter { stream, deadline }, name)
    }

    /// Half-close, then read and decode the single response frame.
    fn finish_lookup(
        &self,
        stream: &mut UnixStream,
        deadline: Instant,
        request_id: u64,
    ) -> std::result::Result<ProviderLookup, ProviderError> {
        // A peer that already answered and closed leaves the socket
        // unconnected (ENOTCONN on macOS); its buffered response is still read.
        match stream.shutdown(Shutdown::Write) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {}
            Err(_) => return Err(self.error(ProviderErrorKind::Unavailable)),
        }

        let response = self.read_response_frame(stream, deadline)?;
        self.decode_response(&response[..response.len() - 1], request_id)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        configured_provider_group_from_values, ProviderEndpointLabel, ProviderErrorKind,
        ProviderLookup, SecretProvider,
    };
    use super::SocketSecretProvider;
    use crate::system_fixture::HANG_GUARD;
    use serde_json::Value as JsonValue;
    use std::cell::{Cell, RefCell};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const SECRET_CANARY: &str = "SOCKET_SECRET_CANARY_DO_NOT_DISCLOSE";
    const REQUEST_ID_PLACEHOLDER: &str = "__REQUEST_ID__";
    static SOCKET_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn socket_path(label: &str) -> PathBuf {
        let counter = SOCKET_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        PathBuf::from("/tmp")
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(format!(
                "ntnt-sp-{label}-{}-{counter}.sock",
                std::process::id()
            ))
    }

    fn serve_responses(
        label: &str,
        responses: Vec<Vec<u8>>,
    ) -> (PathBuf, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
        let path = socket_path(label);
        let listener = UnixListener::bind(&path).expect("bind fixture socket");
        let (request_tx, request_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            // If a retry goes missing, report that instead of hanging in accept.
            listener.set_nonblocking(true).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let listener =
                runtime.block_on(async { tokio::net::UnixListener::from_std(listener).unwrap() });
            for mut response in responses {
                let (stream, _) = runtime.block_on(async {
                    tokio::time::timeout(HANG_GUARD, listener.accept())
                        .await
                        .expect("provider never connected")
                        .expect("accept provider request")
                });
                let mut stream = stream.into_std().unwrap();
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
                stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
                let mut request = String::new();
                let mut reader = BufReader::new(&stream);
                reader
                    .read_line(&mut request)
                    .expect("read provider request");
                assert!(
                    reader.buffer().is_empty(),
                    "provider request must contain exactly one frame"
                );
                drop(reader);
                if let Ok(text) = String::from_utf8(response.clone()) {
                    if text.contains(REQUEST_ID_PLACEHOLDER) {
                        let parsed: JsonValue =
                            serde_json::from_str(&request).expect("valid provider request");
                        let request_id = parsed["request_id"].as_u64().expect("numeric request id");
                        response = text
                            .replace(
                                &format!("\"{REQUEST_ID_PLACEHOLDER}\""),
                                &request_id.to_string(),
                            )
                            .into_bytes();
                    }
                }
                request_tx.send(request).expect("capture request");
                stream
                    .write_all(&response)
                    .expect("write provider response");
                // The provider may consume the whole response and close before
                // this half-close; macOS then reports ENOTCONN. The response
                // was delivered, and there is no request EOF left to drain.
                match stream.shutdown(std::net::Shutdown::Write) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotConnected => continue,
                    Err(error) => panic!("close fixture response: {error:?}"),
                }

                // Drain the provider's request half-close only after sending the
                // response. On macOS, closing with that EOF unread can reset the
                // connection and truncate a response larger than the socket buffer.
                let mut trailing_request = [0_u8; 1];
                assert_eq!(
                    stream
                        .read(&mut trailing_request)
                        .expect("read request EOF"),
                    0,
                    "provider request must half-close after one frame"
                );
            }
        });
        (path, request_rx, server)
    }

    fn serve_response(
        label: &str,
        response: Vec<u8>,
    ) -> (PathBuf, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
        serve_responses(label, vec![response])
    }

    fn provider(path: PathBuf) -> SocketSecretProvider {
        SocketSecretProvider::new(
            path,
            ProviderEndpointLabel::socket(1),
            "deployment-a".to_string(),
            Duration::from_millis(250),
        )
    }

    fn lookup(path: &Path) -> std::result::Result<ProviderLookup, super::ProviderError> {
        frozen(|| provider(path.to_owned()).lookup("API_KEY"))
    }

    #[test]
    fn socket_provider_rechecks_trusted_root_parent_symlinks_at_connect_time() {
        let root = socket_path("trusted-root");
        std::fs::create_dir_all(&root).expect("create trusted root fixture");
        let actual = root.join("actual");
        std::fs::create_dir_all(&actual).expect("create actual socket directory");
        let actual_socket = actual.join("agent.sock");
        let _listener = UnixListener::bind(&actual_socket).expect("bind actual socket");
        let symlinked_parent = root.join("link");
        std::os::unix::fs::symlink(&actual, &symlinked_parent).expect("create parent symlink");

        let Err(error) = SocketSecretProvider::new_with_trusted_root(
            symlinked_parent.join("agent.sock"),
            ProviderEndpointLabel::socket(1),
            "deployment-a".to_string(),
            Duration::from_millis(50),
            root.clone(),
        )
        .lookup("API_KEY") else {
            panic!("symlinked parent must fail closed");
        };
        assert_eq!(error.kind, ProviderErrorKind::InvalidConfiguration);

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn socket_provider_rejects_regular_files_and_symlinks_at_connect_time() {
        let regular_path = socket_path("regular-file");
        std::fs::write(&regular_path, b"not a socket").expect("write regular fixture");
        let Err(regular_error) = provider(regular_path.clone()).lookup("API_KEY") else {
            panic!("regular files must not be used as provider sockets");
        };
        assert_eq!(regular_error.kind, ProviderErrorKind::InvalidConfiguration);
        std::fs::remove_file(regular_path).ok();

        let target_path = socket_path("symlink-target");
        let _listener = UnixListener::bind(&target_path).expect("bind target socket");
        let symlink_path = socket_path("symlink-path");
        std::os::unix::fs::symlink(&target_path, &symlink_path).expect("create socket symlink");
        let Err(symlink_error) = provider(symlink_path.clone()).lookup("API_KEY") else {
            panic!("symlink socket path must fail closed");
        };
        assert_eq!(symlink_error.kind, ProviderErrorKind::InvalidConfiguration);
        std::fs::remove_file(symlink_path).ok();
        std::fs::remove_file(target_path).ok();
    }

    #[test]
    fn configured_socket_provider_retries_transient_failures_then_fails_over() {
        let unavailable =
            b"{\"protocol\":1,\"request_id\":\"__REQUEST_ID__\",\"status\":\"unavailable\",\"scope\":\"deployment-a\"}\n".to_vec();
        let found = format!(
            "{}\n",
            serde_json::json!({
                "protocol": 1,
                "request_id": REQUEST_ID_PLACEHOLDER,
                "status": "found",
                "scope": "deployment-a",
                "value": SECRET_CANARY,
            })
        )
        .into_bytes();
        let (first_path, first_requests, first_server) =
            serve_responses("failover-first", vec![unavailable.clone(), unavailable]);
        let (second_path, second_requests, second_server) =
            serve_response("failover-second", found);
        let endpoints = format!("{},{}", first_path.display(), second_path.display());

        let group = configured_provider_group_from_values(
            "unix-socket",
            Some(&endpoints),
            Some("deployment-a"),
            Some("1000"),
            false,
        )
        .expect("valid socket provider group");
        let secret = frozen(|| group.lookup("API_KEY"))
            .expect("failover lookup")
            .expect("secret found");
        assert_eq!(secret.expose(), SECRET_CANARY);
        assert_eq!(first_requests.iter().count(), 2);
        assert_eq!(second_requests.iter().count(), 1);

        first_server.join().expect("first fixture server");
        second_server.join().expect("second fixture server");
        std::fs::remove_file(first_path).ok();
        std::fs::remove_file(second_path).ok();
    }

    #[test]
    fn socket_provider_classifies_incomplete_eof_as_unavailable() {
        for (label, response) in [
            ("empty-eof", b"".as_slice()),
            ("partial-eof", b"{\"protocol\":1".as_slice()),
        ] {
            let (path, _requests, server) = serve_response(label, response.to_vec());
            let Err(error) = lookup(&path) else {
                panic!("incomplete EOF must fail");
            };
            assert_eq!(error.kind, ProviderErrorKind::Unavailable);
            server.join().expect("incomplete EOF fixture");
            std::fs::remove_file(path).ok();
        }
    }

    // Only the provider's clock is frozen. The kernel still performs the real
    // connect, half-close, nonblocking reads and poll. Bound a stuck fixture
    // separately so a missing response cannot spin on the same virtual instant.
    struct Clock {
        at: Cell<Instant>,
        guard: Instant,
    }

    tokio::task_local! {
        static CLOCK: Clock;
        pub(super) static CONNECT_COST: Duration;
        static ON_READ_WAIT: RefCell<Box<dyn FnMut(libc::c_int)>>;
        static SILENT_PEER: Cell<bool>;
    }

    // Observe the argument actually passed at the call site, not just the
    // calculated budget. Only advance the silent peer's clock when the OS
    // reports a timeout; an interrupted call must retry with the same budget.
    pub(super) unsafe fn poll(
        fds: *mut libc::pollfd,
        count: libc::nfds_t,
        ms: libc::c_int,
    ) -> libc::c_int {
        // SAFETY: forward wait_ready's live pollfd and count unchanged.
        let ready = unsafe { libc::poll(fds, count, ms) };
        if ready == 0 {
            let _ = SILENT_PEER.try_with(|expired| {
                assert_eq!(ms, 30);
                assert!(!expired.replace(true), "polled again after timeout");
                advance(Duration::from_millis(ms as u64));
            });
        }
        ready
    }

    pub(super) fn now() -> Instant {
        CLOCK
            .try_with(|clock| {
                assert!(Instant::now() < clock.guard, "stalled socket fixture");
                clock.at.get()
            })
            .unwrap_or_else(|_| Instant::now())
    }

    fn frozen<T>(run: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        CLOCK.sync_scope(
            Clock {
                at: Cell::new(start),
                guard: start + HANG_GUARD,
            },
            run,
        )
    }

    pub(super) fn advance(by: Duration) {
        CLOCK.with(|clock| clock.at.set(clock.at.get() + by));
    }

    pub(super) fn read_wait(ms: libc::c_int) {
        let _ = ON_READ_WAIT.try_with(|callback| callback.borrow_mut()(ms));
    }

    fn on_read_wait<T>(callback: impl FnMut(libc::c_int) + 'static, run: impl FnOnce() -> T) -> T {
        ON_READ_WAIT.sync_scope(RefCell::new(Box::new(callback)), run)
    }

    // Run the agent synchronously at WouldBlock. By then the real lookup
    // must have connected, sent the entire request and half-closed its side.
    // Keep the accepted stream open until the lookup returns, even on expiry.
    fn lookup_with_agent(
        timeout_ms: u64,
        steps: Vec<(i32, Duration, usize)>,
    ) -> std::result::Result<ProviderLookup, super::ProviderError> {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("gated.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let provider = SocketSecretProvider {
            timeout: Duration::from_millis(timeout_ms),
            ..provider(path)
        };
        let mut agent = None;
        let mut reply = Vec::new();
        let mut steps = steps.into_iter();
        let complete = std::rc::Rc::new(Cell::new(false));
        let sent = complete.clone();
        let result = frozen(|| {
            on_read_wait(
                move |ms| {
                    let (budget, cost, count) =
                        steps.next().expect("unexpected read wait after reply");
                    assert_eq!(ms, budget, "poll must use the remaining attempt budget");
                    let stream = agent.get_or_insert_with(|| {
                        let (mut stream, _) = listener.accept().unwrap();
                        stream.set_nonblocking(true).unwrap();
                        let mut request = String::new();
                        stream
                            .read_to_string(&mut request)
                            .expect("request must be half-closed");
                        let request: JsonValue = serde_json::from_str(&request).unwrap();
                        assert_eq!(request["name"], "API_KEY");
                        reply = serde_json::to_vec(&serde_json::json!({
                            "protocol": 1, "request_id": request["request_id"],
                            "status": "found", "scope": "deployment-a", "value": SECRET_CANARY,
                        }))
                        .unwrap();
                        reply.push(b'\n');
                        stream
                    });
                    advance(cost);
                    let len = count.min(reply.len());
                    stream.write_all(&reply[..len]).unwrap();
                    reply.drain(..len);
                    sent.set(steps.len() == 0 && reply.is_empty());
                },
                || {
                    CONNECT_COST
                        .sync_scope(Duration::from_millis(10), || provider.lookup("API_KEY"))
                },
            )
        });
        assert!(
            complete.get(),
            "lookup returned before the complete reply was queued"
        );
        result
    }

    #[test]
    fn socket_provider_accepts_complete_frame_without_waiting_for_eof() {
        let result = lookup_with_agent(30, vec![(20, Duration::ZERO, usize::MAX)]).unwrap();
        assert!(matches!(result, ProviderLookup::Found(v) if v.as_str() == SECRET_CANARY));
    }

    #[test]
    fn socket_provider_bounds_connect_and_read_failures() {
        let missing = provider(socket_path("missing-endpoint"));
        let Err(error) = missing.lookup("API_KEY") else {
            panic!("missing endpoint must be unavailable");
        };
        assert_eq!(error.kind, ProviderErrorKind::Unavailable);

        // Keep the peer open until the actual poll times out. Neither an
        // early EOF nor a deadline reached before the syscall can pass.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("silent.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let provider = SocketSecretProvider {
            timeout: Duration::from_millis(30),
            ..provider(path)
        };
        let result = frozen(|| {
            SILENT_PEER.sync_scope(Cell::new(false), || {
                let result = provider.lookup("API_KEY");
                assert!(SILENT_PEER.with(Cell::get), "no socket timeout observed");
                result
            })
        });
        assert!(matches!(result, Err(error) if error.kind == ProviderErrorKind::Unavailable));
    }

    #[test]
    fn socket_provider_applies_one_deadline_to_slow_drip_responses() {
        // Release each fragment only after the previous one was consumed.
        // The last fraction of a millisecond must round up to a 1 ms poll.
        for last_us in [499, 500] {
            // Connecting already consumed 10 ms of the original 40 ms.
            let result = lookup_with_agent(
                40,
                vec![
                    (30, Duration::from_millis(15), 1),
                    (15, Duration::from_micros(14_500), 1),
                    (1, Duration::from_micros(last_us), usize::MAX),
                ],
            );
            if last_us == 499 {
                assert!(
                    matches!(result, Ok(ProviderLookup::Found(v)) if v.as_str() == SECRET_CANARY)
                );
            } else {
                assert!(
                    matches!(result, Err(error) if error.kind == ProviderErrorKind::Unavailable)
                );
            }
        }
    }

    struct PartialWriteFailure {
        wrote_once: bool,
    }

    impl Write for PartialWriteFailure {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            if self.wrote_once {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "fixture write failure",
                ))
            } else {
                self.wrote_once = true;
                Ok(buffer.len().min(1))
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn socket_provider_classifies_partial_write_failure_as_unavailable() {
        let mut writer = PartialWriteFailure { wrote_once: false };
        let error = provider(PathBuf::from("/unused"))
            .write_request(&mut writer, "API_KEY")
            .expect_err("partial write must fail");
        assert_eq!(error.kind, ProviderErrorKind::Unavailable);
        assert!(!format!("{error:?}").contains("fixture write failure"));
    }

    #[test]
    fn socket_provider_reads_response_from_agent_that_already_closed() {
        // A valid agent may write its whole response and close before the
        // client reads. macOS then rejects SO_RCVTIMEO with EINVAL, which
        // used to discard the buffered response as Unavailable.
        let (mut client, mut agent) = std::os::unix::net::UnixStream::pair().unwrap();
        agent.write_all(b"{\"ok\":1}\n").unwrap();
        drop(agent);
        client.set_nonblocking(true).unwrap();
        let provider = provider(socket_path("closed-agent"));
        let deadline = Instant::now() + HANG_GUARD;
        let frame = provider
            .read_response_frame(&mut client, deadline)
            .expect("buffered response from a closed agent must be read");
        assert_eq!(&frame[..], b"{\"ok\":1}\n");
        // A half-closed write side after the peer closed is not an error.
        let shutdown = client.shutdown(std::net::Shutdown::Write);
        assert!(
            shutdown.is_ok() || shutdown.unwrap_err().kind() == std::io::ErrorKind::NotConnected
        );
    }

    #[test]
    fn socket_provider_lookup_succeeds_when_agent_closed_before_half_close() {
        // Deterministic ordering for the lookup path: the agent reads the
        // request, answers, and closes before the provider half-closes.
        // macOS then reports ENOTCONN from shutdown(Write); the complete
        // buffered response must still be decoded.
        let (mut client, agent) = std::os::unix::net::UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let provider = provider(socket_path("closed-before-half-close"));
        let deadline = Instant::now() + HANG_GUARD;
        let request_id = provider
            .send_request(&mut client, deadline, "API_KEY")
            .expect("send request");

        let mut request = String::new();
        let mut reader = BufReader::new(&agent);
        reader.read_line(&mut request).expect("agent reads request");
        drop(reader);
        let parsed: JsonValue = serde_json::from_str(&request).unwrap();
        assert_eq!(parsed["request_id"].as_u64(), Some(request_id));
        let mut agent = agent;
        agent
            .write_all(
                format!(
                    "{{\"protocol\":1,\"request_id\":{request_id},\"status\":\"found\",\"scope\":\"deployment-a\",\"value\":\"{SECRET_CANARY}\"}}\n"
                )
                .as_bytes(),
            )
            .unwrap();
        drop(agent);

        let lookup = provider
            .finish_lookup(&mut client, deadline, request_id)
            .expect("buffered response from a closed agent must be decoded");
        assert!(matches!(lookup, ProviderLookup::Found(_)));
    }

    #[test]
    fn socket_provider_rejects_buffered_extra_frame_after_agent_closed() {
        let (mut client, mut agent) = std::os::unix::net::UnixStream::pair().unwrap();
        agent.write_all(b"{\"ok\":1}\n\n").unwrap();
        drop(agent);
        client.set_nonblocking(true).unwrap();
        let provider = provider(socket_path("closed-bad-agent"));
        let error = provider
            .read_response_frame(&mut client, Instant::now() + HANG_GUARD)
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidConfiguration);
    }

    #[test]
    fn socket_provider_read_and_write_do_not_ignore_expired_deadlines() {
        let (mut client, mut agent) = std::os::unix::net::UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        agent.write_all(b"{}\n").unwrap();
        let expired = std::time::Instant::now() - Duration::from_secs(1);
        let provider = provider(socket_path("expired-io"));
        assert_eq!(
            provider
                .read_response_frame(&mut client, expired)
                .unwrap_err()
                .kind,
            ProviderErrorKind::Unavailable
        );
        let mut writer = super::DeadlineWriter {
            stream: &mut client,
            deadline: expired,
        };
        assert_eq!(
            writer.write(b"request\n").unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn socket_provider_read_waits_for_a_slow_agent_within_the_deadline() {
        let (mut client, mut agent) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let provider = provider(socket_path("slow-agent"));
        frozen(|| {
            let deadline = now() + provider.timeout;
            let frame = on_read_wait(
                move |ms| {
                    assert_eq!(ms, 250);
                    advance(Duration::from_millis(249));
                    agent.write_all(b"{\"ok\":2}\n").unwrap();
                },
                || provider.read_response_frame(&mut client, deadline),
            )
            .unwrap();
            assert_eq!(&frame[..], b"{\"ok\":2}\n");
        });

        // Also exercise the unmodified OS timer. Hold the peer open and
        // silent until poll reports the deadline, never an early hangup.
        let (silent, _held) = UnixStream::pair().unwrap();
        silent.set_nonblocking(true).unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(100);
        let error = super::wait_ready(&silent, libc::POLLIN, deadline).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn socket_provider_rejects_malformed_or_ambiguous_frames() {
        let valid = format!(
            "{}",
            serde_json::json!({
                "protocol": 1,
                "request_id": REQUEST_ID_PLACEHOLDER,
                "status": "found",
                "scope": "deployment-a",
                "value": SECRET_CANARY,
            })
        );
        let frames = vec![
            ("invalid-json", b"not json\n".to_vec()),
            (
                "unknown-field",
                format!(
                    "{{\"protocol\":1,\"request_id\":\"__REQUEST_ID__\",\"status\":\"found\",\"scope\":\"deployment-a\",\"value\":\"{SECRET_CANARY}\",\"extra\":true}}\n"
                )
                .into_bytes(),
            ),
            (
                "wrong-protocol",
                format!(
                    "{{\"protocol\":2,\"request_id\":\"__REQUEST_ID__\",\"status\":\"found\",\"scope\":\"deployment-a\",\"value\":\"{SECRET_CANARY}\"}}\n"
                )
                .into_bytes(),
            ),
            ("no-newline", valid.clone().into_bytes()),
            ("carriage-return", format!("{valid}\r\n").into_bytes()),
            ("extra-newline", format!("{valid}\n\n").into_bytes()),
            (
                "multiple-messages",
                format!("{valid}\n{{\"status\":\"missing\"}}\n").into_bytes(),
            ),
            ("oversized", vec![b'x'; 65_537]),
        ];

        for (label, frame) in frames {
            let (path, _request_rx, server) = serve_response(label, frame);
            // Use the original budget: classification depends on consuming a
            // buffered closed-peer response, not on waiting longer for the agent.
            let provider = SocketSecretProvider::new(
                path.clone(),
                ProviderEndpointLabel::socket(1),
                "deployment-a".to_string(),
                Duration::from_secs(2),
            );
            let result = frozen(|| provider.lookup("API_KEY"));
            server.join().expect("fixture server");
            let Err(error) = result else {
                panic!("malformed frame '{label}' must fail closed");
            };
            match label {
                "no-newline" => assert_eq!(
                    error.kind,
                    ProviderErrorKind::Unavailable,
                    "frame fixture: {label}"
                ),
                "oversized" => assert!(
                    matches!(
                        error.kind,
                        ProviderErrorKind::InvalidConfiguration | ProviderErrorKind::Unavailable
                    ),
                    "frame fixture: {label}"
                ),
                _ => assert_eq!(
                    error.kind,
                    ProviderErrorKind::InvalidConfiguration,
                    "frame fixture: {label}"
                ),
            }
            let rendered = format!("{error:?}");
            assert!(!rendered.contains(SECRET_CANARY));
            assert!(!rendered.contains(label));

            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn socket_provider_classifies_agent_failures_without_backend_text() {
        for (status, expected) in [
            ("unavailable", ProviderErrorKind::Unavailable),
            ("invalid_request", ProviderErrorKind::InvalidRequest),
            (
                "invalid_configuration",
                ProviderErrorKind::InvalidConfiguration,
            ),
        ] {
            let response = format!(
                "{}\n",
                serde_json::json!({
                    "protocol": 1,
                    "request_id": REQUEST_ID_PLACEHOLDER,
                    "status": status,
                    "scope": "deployment-a",
                })
            );
            let (path, _request_rx, server) = serve_response(status, response.into_bytes());

            let Err(error) = lookup(&path) else {
                panic!("agent failure must remain an error");
            };
            assert_eq!(error.kind, expected);
            assert!(!format!("{error:?}").contains(SECRET_CANARY));

            server.join().expect("fixture server");
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn socket_provider_rejects_empty_or_oversized_values() {
        let provider = provider(PathBuf::from("/tmp/unused-secrets-agent.sock"));
        for (label, value) in [
            ("empty-value", String::new()),
            ("oversized-value", "x".repeat(32_769)),
        ] {
            let response = serde_json::to_vec(&serde_json::json!({
                "protocol": 1,
                "request_id": 7,
                "status": "found",
                "scope": "deployment-a",
                "value": value,
            }))
            .expect("encode fixture response");

            let Err(error) = provider.decode_response(&response, 7) else {
                panic!("invalid value size must fail closed");
            };
            assert_eq!(
                error.kind,
                ProviderErrorKind::InvalidConfiguration,
                "value fixture: {label}"
            );
            assert!(!format!("{error:?}").contains(SECRET_CANARY));
        }
    }

    #[test]
    fn socket_provider_rejects_mismatched_request_id() {
        let response = format!(
            "{}\n",
            serde_json::json!({
                "protocol": 1,
                "request_id": 0,
                "status": "found",
                "scope": "deployment-a",
                "value": SECRET_CANARY,
            })
        );
        let (path, _request_rx, server) = serve_response("wrong-request-id", response.into_bytes());

        let Err(error) = lookup(&path) else {
            panic!("mismatched request id must fail closed");
        };
        assert_eq!(error.kind, ProviderErrorKind::InvalidConfiguration);
        assert!(!format!("{error:?}").contains(SECRET_CANARY));

        server.join().expect("fixture server");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn socket_provider_rejects_wrong_authorization_scope_before_returning_value() {
        let response = format!(
            "{}\n",
            serde_json::json!({
                "protocol": 1,
                "request_id": REQUEST_ID_PLACEHOLDER,
                "status": "found",
                "scope": "deployment-b",
                "value": SECRET_CANARY,
            })
        );
        let (path, _request_rx, server) = serve_response("wrong-scope", response.into_bytes());

        let Err(error) = lookup(&path) else {
            panic!("wrong authorization scope must fail closed");
        };
        assert_eq!(error.kind, ProviderErrorKind::AccessDenied);
        let rendered = format!("{error:?}");
        assert!(!rendered.contains("deployment-b"));
        assert!(!rendered.contains(SECRET_CANARY));

        server.join().expect("fixture server");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn socket_provider_maps_access_denied_to_terminal_class() {
        let response =
            b"{\"protocol\":1,\"request_id\":\"__REQUEST_ID__\",\"status\":\"access_denied\",\"scope\":\"deployment-a\"}\n".to_vec();
        let (path, _request_rx, server) = serve_response("secret-denied", response);

        let Err(error) = lookup(&path) else {
            panic!("access denial must be terminal");
        };
        assert_eq!(error.kind, ProviderErrorKind::AccessDenied);
        assert!(!format!("{error:?}").contains(SECRET_CANARY));

        server.join().expect("fixture server");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn socket_provider_maps_missing_without_exposing_backend_details() {
        let response =
            b"{\"protocol\":1,\"request_id\":\"__REQUEST_ID__\",\"status\":\"missing\",\"scope\":\"deployment-a\"}\n".to_vec();
        let (path, _request_rx, server) = serve_response("secret-missing", response);

        let lookup = lookup(&path).expect("missing is a successful optional lookup");
        assert!(matches!(lookup, ProviderLookup::Missing));

        server.join().expect("fixture server");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn socket_provider_returns_matching_scope_secret() {
        let response = format!(
            "{}\n",
            serde_json::json!({
                "protocol": 1,
                "request_id": REQUEST_ID_PLACEHOLDER,
                "status": "found",
                "scope": "deployment-a",
                "value": SECRET_CANARY,
            })
        );
        let (path, request_rx, server) = serve_response("secret-found", response.into_bytes());

        let lookup = lookup(&path).expect("socket lookup");
        match lookup {
            ProviderLookup::Found(value) => assert_eq!(value.as_str(), SECRET_CANARY),
            ProviderLookup::Missing => panic!("expected found secret"),
        }

        let mut request: JsonValue = serde_json::from_str(
            request_rx
                .recv_timeout(HANG_GUARD)
                .expect("captured request")
                .trim_end(),
        )
        .expect("valid request JSON");
        assert!(request["request_id"].as_u64().is_some());
        request
            .as_object_mut()
            .expect("request object")
            .remove("request_id");
        assert_eq!(
            request,
            serde_json::json!({
                "protocol": 1,
                "op": "get",
                "name": "API_KEY",
                "scope": "deployment-a",
            })
        );

        server.join().expect("fixture server");
        std::fs::remove_file(path).ok();
    }
}
