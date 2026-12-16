//! Redis/Valkey connections whose every wait ends at a deadline.
//!
//! The redis crate's synchronous connection bounds each socket read and write
//! on its own, so a server that answers a byte at a time, each byte inside the
//! timeout, holds a call for as long as it likes; and after a timeout it keeps
//! the connection, skipping the late reply. Here one deadline is checked before
//! every socket read and write instead: the whole connection setup, or a whole
//! command and its complete reply, must finish in time. A connection whose
//! exchange failed or timed out is closed at once and never used again: the
//! command may have run and its reply may still arrive, so nothing is retried
//! on it. Commands are encoded and replies parsed by the redis crate (this is a
//! [`redis::ConnectionLike`]), so `redis::cmd`, pipelines and scripts work as
//! with the crate's own connection.
use redis::{ConnectionLike, ProtocolVersion, RedisConnectionInfo, RedisResult, Value};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long one command may take, from sending it to reading the last byte of
/// its reply, unless the owner sets another budget. Like the connect deadline,
/// it fails only a server that has stopped answering (or a command, such as
/// `FLUSHDB` on a very large database, that runs this long).
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// The client name and version reported with CLIENT SETINFO while connecting.
const LIB_NAME: &str = "ntnt";
const LIB_VER: &str = env!("CARGO_PKG_VERSION");

/// The waits a connection attempt or a command makes, named for test clocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Waiting for the host CA store to be read.
    Trust,
    /// Waiting for a host name lookup.
    Lookup,
    /// A TCP connect.
    Connect,
    /// A socket read (TLS handshake, setup reply or command reply).
    Read,
    /// A socket write.
    Write,
}

/// The time by which a wait must end, and the budget it came from (named in
/// error messages).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadline {
    at: Instant,
    budget: Duration,
}

impl Deadline {
    /// `budget` from now.
    pub(crate) fn after(budget: Duration) -> Self {
        let now = clock::now();
        // Internal budgets are seconds; saturate rather than overflow anyway.
        let at = now
            .checked_add(budget)
            .unwrap_or_else(|| now + Duration::from_secs(u32::MAX.into()));
        Self { at, budget }
    }

    pub(crate) fn budget(&self) -> Duration {
        self.budget
    }

    /// The time left before a `wait`, or a timeout error once none is left.
    pub(crate) fn remaining(&self, wait: Wait) -> io::Result<Duration> {
        clock::checkpoint(wait);
        match self.at.checked_duration_since(clock::now()) {
            Some(left) if !left.is_zero() => Ok(left),
            _ => Err(self.expired()),
        }
    }

    /// The error for a wait that reached the deadline.
    pub(crate) fn expired(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no complete answer within {:?}", self.budget),
        )
    }

    /// The error for an OS wait (given [`clock::os_wait`]) that timed out.
    fn os_timed_out(&self) -> io::Error {
        clock::os_timeout().unwrap_or_else(|| self.expired())
    }
}

/// Whether `error` is a socket or connect timeout (`WouldBlock` on Unix).
fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// The clock deadlines are measured on: the monotonic clock, or in unit tests
/// a clock that a test moves at each wait.
pub(crate) mod clock {
    use super::Wait;
    use std::time::{Duration, Instant};

    pub(crate) fn now() -> Instant {
        #[cfg(test)]
        if let Some(now) = CONTROLLED.with(|c| c.borrow().as_ref().map(|c| c.start + c.elapsed)) {
            return now;
        }
        Instant::now()
    }

    /// How long a blocking call may wait when `remaining` is left: all of it,
    /// or under a test clock the hang guard, so that only the test clock can
    /// end a wait at its deadline.
    pub(crate) fn os_wait(remaining: Duration) -> Duration {
        #[cfg(test)]
        if CONTROLLED.with(|c| c.borrow().is_some()) {
            return crate::stdlib::redis_test_server::HANG_GUARD;
        }
        remaining
    }

    /// Under a test clock, the error for an OS wait that reached the hang
    /// guard: the test never ended the wait, which is a failure, not a timeout.
    pub(crate) fn os_timeout() -> Option<std::io::Error> {
        #[cfg(test)]
        if CONTROLLED.with(|c| c.borrow().is_some()) {
            return Some(std::io::Error::other(
                "hang guard: a wait under the test clock was never ended",
            ));
        }
        None
    }

    /// Called before every wait, just before its deadline is checked.
    pub(crate) fn checkpoint(_wait: Wait) {
        #[cfg(test)]
        {
            let hook = CONTROLLED.with(|c| c.borrow_mut().as_mut().and_then(|c| c.hook.take()));
            if let Some(mut hook) = hook {
                let step = hook(_wait);
                CONTROLLED.with(|c| {
                    if let Some(c) = c.borrow_mut().as_mut() {
                        c.elapsed += step;
                        c.hook = Some(hook);
                    }
                });
            }
        }
    }

    #[cfg(test)]
    type Hook = Box<dyn FnMut(Wait) -> Duration>;

    #[cfg(test)]
    struct Controlled {
        start: Instant,
        elapsed: Duration,
        hook: Option<Hook>,
    }

    #[cfg(test)]
    thread_local! {
        static CONTROLLED: std::cell::RefCell<Option<Controlled>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Run `f` with this thread's waits on a test clock. It starts now and
    /// moves only at waits: before each one, `on_wait` returns how far to move
    /// it (the deadline check follows). OS waits last up to the hang guard.
    #[cfg(test)]
    pub(crate) fn controlled<T>(
        on_wait: impl FnMut(Wait) -> Duration + 'static,
        f: impl FnOnce() -> T,
    ) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CONTROLLED.with(|c| *c.borrow_mut() = None);
            }
        }
        CONTROLLED.with(|c| {
            *c.borrow_mut() = Some(Controlled {
                start: Instant::now(),
                elapsed: Duration::ZERO,
                hook: Some(Box::new(on_wait)),
            })
        });
        let _reset = Reset;
        f()
    }

    /// Waits for [`controlled`] that keep the clock still until `started` is
    /// signalled, then move it `step` at each read. A test signals once the
    /// stand-in has seen the client's first bytes, so no runner pause before
    /// that can reach the deadline; a byte that is not an answer then wakes a
    /// read already waiting, which reaches the clock.
    #[cfg(test)]
    pub(crate) fn still_until(
        started: std::sync::mpsc::Receiver<()>,
        step: Duration,
    ) -> impl FnMut(Wait) -> Duration + 'static {
        let mut moving = false;
        move |wait| {
            if wait != Wait::Read {
                return Duration::ZERO;
            }
            moving = moving || started.try_recv().is_ok();
            if moving {
                step
            } else {
                Duration::ZERO
            }
        }
    }
}

/// A TCP stream whose reads and writes must each start before its deadline and
/// may wait only until it.
struct Timed {
    socket: TcpStream,
    deadline: Deadline,
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let left = self.deadline.remaining(Wait::Read)?;
            self.socket.set_read_timeout(Some(clock::os_wait(left)))?;
            match self.socket.read(buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if is_timeout(&error) => return Err(self.deadline.os_timed_out()),
                result => return result,
            }
        }
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let left = self.deadline.remaining(Wait::Write)?;
            self.socket.set_write_timeout(Some(clock::os_wait(left)))?;
            match self.socket.write(buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if is_timeout(&error) => return Err(self.deadline.os_timed_out()),
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How a `rediss://` or `valkeys://` connection is verified: the trust anchors
/// and the URL's host name, which the certificate must match on every address.
#[derive(Clone)]
pub(crate) struct Tls {
    pub(crate) config: Arc<rustls::ClientConfig>,
    pub(crate) name: rustls::pki_types::ServerName<'static>,
}

enum Stream {
    Plain(Timed),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Timed>>),
}

impl Stream {
    fn timed(&mut self) -> &mut Timed {
        match self {
            Stream::Plain(timed) => timed,
            Stream::Tls(tls) => &mut tls.sock,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(timed) => timed.read(buf),
            Stream::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(timed) => timed.write(buf),
            Stream::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(timed) => timed.flush(),
            Stream::Tls(tls) => tls.flush(),
        }
    }
}

/// One Redis/Valkey connection (see the module documentation).
pub(crate) struct Connection {
    stream: Stream,
    parser: redis::Parser,
    db: i64,
    budget: Duration,
    broken: bool,
}

/// What a setup exchange asks of the next one.
#[derive(PartialEq)]
enum Setup {
    Done,
    /// The server is older than ACLs (Redis < 6): authenticate without the
    /// user name, as the redis crate does.
    RetryWithoutUsername,
}

impl Connection {
    /// Connect to `address` and set the connection up, all before `deadline`:
    /// the TCP connect, then with `tls` the handshake, verified for `tls.name`
    /// whatever the address, then the setup commands the URL asks for (HELLO or
    /// AUTH, SELECT) and CLIENT SETINFO, pipelined as the redis crate sends them.
    /// Later commands get [`COMMAND_TIMEOUT`] each.
    pub(crate) fn open(
        address: SocketAddr,
        tls: Option<&Tls>,
        redis: &RedisConnectionInfo,
        deadline: Deadline,
    ) -> RedisResult<Self> {
        let left = deadline.remaining(Wait::Connect)?;
        let socket =
            TcpStream::connect_timeout(&address, clock::os_wait(left)).map_err(|error| {
                if is_timeout(&error) {
                    deadline.os_timed_out()
                } else {
                    error
                }
            })?;
        let mut timed = Timed { socket, deadline };
        let stream = match tls {
            None => Stream::Plain(timed),
            Some(tls) => {
                let mut session =
                    rustls::ClientConnection::new(Arc::clone(&tls.config), tls.name.clone())
                        .map_err(io::Error::other)?;
                // Handshake now, so a certificate failure is reported as such.
                while session.is_handshaking() {
                    session.complete_io(&mut timed)?;
                }
                Stream::Tls(Box::new(rustls::StreamOwned::new(session, timed)))
            }
        };
        let mut connection = Self {
            stream,
            parser: redis::Parser::new(),
            db: redis.db,
            budget: COMMAND_TIMEOUT,
            broken: false,
        };
        if connection.setup(redis, true, deadline)? == Setup::RetryWithoutUsername {
            connection.setup(redis, false, deadline)?;
        }
        Ok(connection)
    }

    /// Send the setup pipeline and check its replies as the redis crate does.
    fn setup(
        &mut self,
        redis: &RedisConnectionInfo,
        with_username: bool,
        deadline: Deadline,
    ) -> RedisResult<Setup> {
        let mut pipeline = redis::pipe();
        let mut hello = false;
        let mut auth = false;
        if redis.protocol != ProtocolVersion::RESP2 {
            let mut command = redis::cmd("HELLO");
            command.arg("3");
            if let Some(password) = &redis.password {
                let username = redis.username.as_deref().unwrap_or("default");
                command.arg("AUTH").arg(username).arg(password);
            }
            pipeline.add_command(command);
            hello = true;
        } else if let Some(password) = &redis.password {
            let mut command = redis::cmd("AUTH");
            if let (true, Some(username)) = (with_username, &redis.username) {
                command.arg(username);
            }
            command.arg(password);
            pipeline.add_command(command);
            auth = true;
        }
        let select = redis.db != 0;
        if select {
            pipeline.cmd("SELECT").arg(redis.db);
        }
        pipeline
            .cmd("CLIENT")
            .arg("SETINFO")
            .arg("LIB-NAME")
            .arg(LIB_NAME);
        pipeline
            .cmd("CLIENT")
            .arg("SETINFO")
            .arg("LIB-VER")
            .arg(LIB_VER);
        let replies =
            self.exchange(&pipeline.get_packed_pipeline(), 0, pipeline.len(), deadline)?;
        let mut replies = replies.into_iter();
        if hello {
            if let Some(Value::ServerError(error)) = replies.next() {
                let unknown = error
                    .details()
                    .is_some_and(|detail| detail.starts_with("unknown command `HELLO`"));
                return Err(if unknown {
                    (
                        redis::ErrorKind::RESP3NotSupported,
                        "Redis Server doesn't support HELLO command therefore resp3 cannot be used",
                    )
                        .into()
                } else {
                    error.into()
                });
            }
        } else if auth {
            match replies.next() {
                Some(Value::Okay) => {}
                Some(Value::ServerError(error)) => {
                    let old_server = error.details().is_some_and(|detail| {
                        detail.contains("wrong number of arguments for 'auth' command")
                    });
                    if old_server && with_username {
                        return Ok(Setup::RetryWithoutUsername);
                    }
                    return Err((
                        redis::ErrorKind::AuthenticationFailed,
                        "Password authentication failed",
                    )
                        .into());
                }
                _ => {
                    return Err((
                        redis::ErrorKind::ResponseError,
                        "Redis server refused to authenticate, returns Ok() != Value::Okay",
                    )
                        .into())
                }
            }
        }
        if select {
            if let Some(Value::ServerError(error)) = replies.next() {
                return Err(match error.details() {
                    Some(detail) => (
                        redis::ErrorKind::ResponseError,
                        "Redis server refused to switch database",
                        detail.to_string(),
                    )
                        .into(),
                    None => (
                        redis::ErrorKind::ResponseError,
                        "Redis server refused to switch database",
                    )
                        .into(),
                });
            }
        }
        // CLIENT SETINFO replies are ignored: servers before 7.2 reject it.
        Ok(Setup::Done)
    }

    /// The budget each later command gets.
    pub(crate) fn command_timeout(&self) -> Duration {
        self.budget
    }

    /// Give each later command `budget`, from sending it to its last reply byte.
    pub(crate) fn set_command_timeout(&mut self, budget: Duration) {
        self.budget = budget;
    }

    /// Whether an exchange failed, so the connection is closed for good.
    pub(crate) fn is_broken(&self) -> bool {
        self.broken
    }

    /// Send `bytes` and read `offset + count` replies, returning the last
    /// `count`, all before `deadline`. A server error in the first `offset`
    /// replies (a transaction's queueing) fails the call once every reply is
    /// read, as in the redis crate. Any failure to write or read, including the
    /// deadline, leaves the connection's state unknown: it is closed and every
    /// later call fails without touching the socket.
    fn exchange(
        &mut self,
        bytes: &[u8],
        offset: usize,
        count: usize,
        deadline: Deadline,
    ) -> RedisResult<Vec<Value>> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the connection was closed after an earlier failure",
            )
            .into());
        }
        self.stream.timed().deadline = deadline;
        let mut first_error = None;
        let exchanged = (|| -> RedisResult<Vec<Value>> {
            self.stream.write_all(bytes)?;
            self.stream.flush()?;
            let mut values = Vec::with_capacity(count);
            let mut index = 0;
            while index < offset + count {
                match self.parser.parse_value(&mut self.stream)? {
                    // RESP3 pushes can arrive between replies.
                    Value::Push { .. } => continue,
                    Value::ServerError(error) if index < offset => {
                        first_error.get_or_insert(error.into());
                    }
                    value if index >= offset => values.push(value),
                    _ => {}
                }
                index += 1;
            }
            Ok(values)
        })();
        match exchanged {
            Err(error) => {
                self.broken = true;
                let _ = self.stream.timed().socket.shutdown(Shutdown::Both);
                Err(error)
            }
            Ok(values) => first_error.map_or(Ok(values), Err),
        }
    }
}

impl ConnectionLike for Connection {
    fn req_packed_command(&mut self, cmd: &[u8]) -> RedisResult<Value> {
        let deadline = Deadline::after(self.budget);
        let mut replies = self.exchange(cmd, 0, 1, deadline)?;
        Ok(replies.pop().unwrap_or(Value::Nil))
    }

    fn req_packed_commands(
        &mut self,
        cmd: &[u8],
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<Value>> {
        let deadline = Deadline::after(self.budget);
        self.exchange(cmd, offset, count, deadline)
    }

    fn get_db(&self) -> i64 {
        self.db
    }

    fn check_connection(&mut self) -> bool {
        redis::cmd("PING").query::<String>(self).is_ok()
    }

    fn is_open(&self) -> bool {
        !self.broken
    }
}
