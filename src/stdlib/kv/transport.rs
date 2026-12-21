//! The registry chooses the policy at open, never from a caller's handle.
use super::*;
use crate::stdlib::concurrent::CancelToken;
use crate::stdlib::jobs::outcome::{interrupted, invocation_cancel, Issue};
use crate::stdlib::{redis_setup, redis_tls};
use redis::{ConnectionLike, RedisResult};
use sha2::{Digest, Sha256};

// Keys may contain private identifiers. Tag the primary key consistently
// for both side operations without putting its contents in diagnostics.
fn key_tag(key: &str) -> String {
    hex::encode(&Sha256::digest(key.as_bytes())[..8])
}

// With no options, keep the original driver. A configured client owns
// its policy across the initial open and every replacement socket.
pub(super) enum JobClient {
    Default(redis::Client),
    Configured {
        url: String,
        policy: KvTimeouts,
        db: i64,
    },
}

impl JobClient {
    fn reconnect(&self, timeout: Duration, stop: Option<Arc<CancelToken>>) -> JobState {
        match self {
            Self::Default(client) => redis_tls::connection(client, timeout)
                .map(|socket| JobState::Ready(Box::new(socket)))
                .unwrap_or(JobState::Offline),
            Self::Configured { url, policy, .. } => redis_setup::Connection::connect_queue(
                url,
                *policy,
                policy.connect.unwrap_or(timeout),
                stop,
            )
            .map(|socket| JobState::Configured(Box::new(socket)))
            .unwrap_or(JobState::Offline),
        }
    }
}

// Keep the failed stream out of both job access paths. The connector owns
// no commands, and only a later operation can use its replacement.
pub(super) enum JobState {
    Ready(Box<redis::Connection>),
    Configured(Box<redis_setup::Connection>),
    Connecting(Option<Arc<CancelToken>>),
    Offline,
}

impl Drop for JobState {
    fn drop(&mut self) {
        // An explicit setup limit can be very long. A connector outliving
        // a scoped reader or retired worker no longer has a destination.
        if let Self::Connecting(Some(stop)) = self {
            stop.cancel();
        }
    }
}

impl RedisSocket {
    // Selected while holding the store lock; restoring None returns the
    // connection to ordinary queue reads, controls and rate charges.
    pub(super) fn guard(&mut self, role: Option<conditional::Guard>) -> RedisResult<()> {
        let Self::Job { state, client, .. } = self else {
            unreachable!()
        };
        match state {
            JobState::Ready(socket) => {
                let wait = role.map(|_| conditional::job_socket_wait());
                socket.set_read_timeout(wait)?;
                socket.set_write_timeout(wait)
            }
            JobState::Configured(socket) => {
                let JobClient::Configured { policy, .. } = client.as_ref() else {
                    unreachable!()
                };
                let mut waits = *policy;
                if let Some(guard) = role {
                    if matches!(guard, conditional::Guard::Coordination) {
                        waits = KvTimeouts::default();
                    }
                    let max = conditional::job_socket_wait();
                    waits.idle = Some(waits.idle.map_or(max, |gap| gap.min(max)));
                }
                socket.set_queue_waits(waits);
                Ok(())
            }
            JobState::Offline | JobState::Connecting(_) => Ok(()),
        }
    }
}

pub(super) fn lost_stream(e: &redis::RedisError) -> bool {
    matches!(
        e.kind(),
        redis::ErrorKind::IoError | redis::ErrorKind::ParseError
    )
}

pub(super) enum RedisSocket {
    Public {
        url: String,
        policy: redis_setup::KvTimeouts,
        connection: redis_setup::Connection,
    },
    Renewal(redis_setup::Connection),
    Job {
        id: u64,
        client: Arc<JobClient>,
        state: JobState,
    },
}

impl RedisSocket {
    fn connect(url: &str, policy: redis_setup::KvTimeouts) -> Result<redis_setup::Connection> {
        redis_setup::Connection::connect_kv(url, policy, invocation_cancel()).map_err(|e| {
            if matches!(e, redis_setup::ConnectError::Timeout(_)) {
                interrupted(Issue::SetupTimeout);
            }
            IntentError::runtime_error(format!("Failed to connect to Redis: {e}"))
        })
    }

    pub(super) fn configured_job(
        id: u64,
        url: &str,
        policy: KvTimeouts,
        ceiling: Option<Duration>,
    ) -> Result<Self> {
        let limit = policy
            .connect
            .unwrap_or_else(redis_tls::default_connect_timeout);
        let setup = ceiling.map_or(limit, |max| limit.min(max));
        let connection =
            redis_setup::Connection::connect_queue(url, policy, setup, invocation_cancel())
                .map_err(|e| {
                    if matches!(e, redis_setup::ConnectError::Timeout(_)) {
                        interrupted(Issue::SetupTimeout);
                    }
                    IntentError::runtime_error(format!("Failed to connect to Redis: {e}"))
                })?;
        let client = JobClient::Configured {
            url: url.to_owned(),
            policy,
            db: connection.get_db(),
        };
        Ok(Self::Job {
            id,
            client: Arc::new(client),
            state: JobState::Configured(Box::new(connection)),
        })
    }

    pub(super) fn public(url: &str, policy: redis_setup::KvTimeouts) -> Result<Self> {
        Ok(Self::Public {
            url: url.into(),
            policy,
            connection: Self::connect(url, policy)?,
        })
    }

    // Only a new KV operation may reconnect. Do not continue a partially
    // executed operation on a second socket, even for a legacy side key.
    pub(super) fn begin(&mut self) -> Result<()> {
        match self {
            Self::Public {
                url,
                policy,
                connection,
            } => {
                if !connection.is_open() {
                    *connection = Self::connect(url, *policy)?;
                }
                Ok(())
            }
            Self::Renewal(_) => Ok(()),
            Self::Job { .. } => self
                .begin_job()
                .map(|_| ())
                .map_err(conditional::StorageFailure::intent),
        }
    }

    pub(super) fn begin_job(
        &mut self,
    ) -> std::result::Result<&mut JobState, conditional::StorageFailure> {
        use conditional::StorageFailure;
        match self {
            Self::Public { .. } | Self::Renewal(_) => Err(StorageFailure::Other),
            Self::Job {
                state: state @ (JobState::Ready(_) | JobState::Configured(_)),
                ..
            } => Ok(state),
            Self::Job { client, .. } => {
                // A caller budget can retire the shared worker socket.
                // Only this pre-dispatch miss can permit a fresh renewal
                // elsewhere. All ordinary callers still fail as disconnected.
                let limited = matches!(client.as_ref(), JobClient::Configured { policy, .. }
                    if policy.operation.is_some() || policy.idle.is_some());
                self.reconnect();
                Err(if limited {
                    StorageFailure::CommandSocketUnavailable
                } else {
                    StorageFailure::Connection
                })
            }
        }
    }

    // This transition and every command run under the same store lock. Retire
    // the stream before spawning, even when no connector can be started.
    pub(super) fn reconnect(&mut self) {
        let Self::Job { id, client, state } = self else {
            return;
        };
        if matches!(state, JobState::Connecting(_)) {
            return;
        }
        let stop = matches!(client.as_ref(), JobClient::Configured { .. })
            .then(|| Arc::new(CancelToken::new()));
        *state = JobState::Connecting(stop.clone());
        let id = *id;
        let client = Arc::clone(client);
        let timeout = conditional::job_socket_wait();
        if std::thread::Builder::new()
            .name("ntnt-redis-reconnect".into())
            .spawn(move || {
                let result = client.reconnect(timeout, stop);
                // IDs never repeat. Look up only after setup; the pending connector
                // must neither retain nor recreate a closed store.
                let Ok(shared) = registered_redis_kv(id) else {
                    return;
                };
                let mut store = shared
                    .lock()
                    .expect("Redis KV lock poisoned during reconnect");
                if let Self::Job { state, .. } = &mut store.conn {
                    *state = result;
                }
            })
            .is_err()
        {
            *state = JobState::Offline;
        }
    }

    #[cfg(test)]
    pub(super) fn reconnecting(&self) -> bool {
        matches!(
            self,
            Self::Job {
                state: JobState::Connecting(_),
                ..
            }
        )
    }

    // A lost reply on a public store must surface. Classify the reply,
    // not socket liveness: EOF can arrive with a complete server error.
    fn interrupted(&self, error: &redis::RedisError) -> bool {
        matches!(self, Self::Public { .. }) && lost_stream(error)
    }

    // Ordinary queue reads bypass conditional::guarded_call. Capture their
    // typed timeout before conversion, including a raw value's type lookup.
    pub(super) fn observe_queue_read(&self, error: &redis::RedisError) -> bool {
        let timed_out = matches!(self, Self::Job { .. }) && error.is_timeout();
        if timed_out {
            crate::stdlib::jobs::outcome::job_store_timeout();
        }
        timed_out
    }

    pub(super) fn legacy_hint(&mut self, key: &str) -> Result<Option<String>> {
        match self.get(format!("{key}:__type")) {
            Err(e) if self.observe_queue_read(&e) || self.interrupted(&e) => {
                Err(IntentError::runtime_error(format!(
                    "Redis get (key_sha256={}): legacy type lookup failed: {e}",
                    key_tag(key)
                )))
            }
            result => Ok(result.unwrap_or(None)),
        }
    }

    pub(super) fn cleanup_hint(&mut self, key: &str, operation: &str) -> Result<()> {
        if let Err(e) = self.del::<_, i32>(format!("{key}:__type")) {
            if self.interrupted(&e) {
                interrupted(Issue::CleanupInterrupted);
                return Err(IntentError::runtime_error(format!(
                    "Redis {operation} (key_sha256={}): primary reply confirmed; legacy type cleanup failed: {e}", key_tag(key)
                )));
            }
        }
        Ok(())
    }

    // Only for non-atomic reads with one reply per command. A fully drained
    // WRONGTYPE must leave the socket usable to isolate malformed records.
    pub(super) fn read_pipeline<T: redis::FromRedisValue + Send>(
        &mut self,
        pipe: &redis::Pipeline,
    ) -> RedisResult<T> {
        if let Self::Job {
            state: JobState::Configured(socket),
            ..
        } = self
        {
            let result = socket.read_pipeline(pipe);
            return self.observe(result);
        }
        self.pipeline(pipe)
    }

    pub(super) fn pipeline<T: redis::FromRedisValue + Send>(
        &mut self,
        pipe: &redis::Pipeline,
    ) -> RedisResult<T> {
        let result = match self {
            Self::Public { connection, .. } => connection.pipeline(pipe, invocation_cancel()),
            Self::Renewal(connection) => connection.pipeline(pipe, None),
            Self::Job {
                state: JobState::Configured(socket),
                ..
            } => socket.pipeline(pipe, None),
            Self::Job { .. } => return pipe.query(self),
        };
        self.observe(result)
    }

    fn observe<T>(&mut self, result: RedisResult<T>) -> RedisResult<T> {
        // The driver may consume EOF together with a complete final reply.
        // Keep the result but retire the closed socket before another call.
        if matches!(self, Self::Job { state: JobState::Configured(socket), .. } if !socket.is_open())
        {
            self.reconnect();
        } else if result.as_ref().is_err_and(lost_stream) {
            match self {
                Self::Public { connection, .. } => {
                    // Session::exchange takes the socket on first poll. If it
                    // is still installed on an I/O error, the bridge stopped
                    // before dispatch. Cleanup still reports its confirmed primary.
                    if !connection.is_open() {
                        interrupted(Issue::ReplyLost);
                    }
                }
                Self::Job { .. } => self.reconnect(),
                Self::Renewal(_) => {}
            }
        }
        result
    }

    fn inner(&mut self) -> RedisResult<&mut dyn ConnectionLike> {
        match self {
            Self::Public { connection, .. } | Self::Renewal(connection) => Ok(connection),
            Self::Job {
                state: JobState::Ready(socket),
                ..
            } => Ok(socket.as_mut()),
            Self::Job {
                state: JobState::Configured(socket),
                ..
            } => Ok(socket.as_mut()),
            Self::Job { .. } => Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into()),
        }
    }
}

impl ConnectionLike for RedisSocket {
    fn req_command(&mut self, cmd: &redis::Cmd) -> RedisResult<redis::Value> {
        let result = match self {
            Self::Public { connection, .. } => connection.kv_command(cmd, invocation_cancel()),
            _ => self.inner()?.req_command(cmd),
        };
        self.observe(result)
    }
    fn req_packed_command(&mut self, cmd: &[u8]) -> RedisResult<redis::Value> {
        let result = self.inner()?.req_packed_command(cmd);
        self.observe(result)
    }
    fn req_packed_commands(
        &mut self,
        cmd: &[u8],
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<redis::Value>> {
        let result = self.inner()?.req_packed_commands(cmd, offset, count);
        // redis-rs returns the first error in an atomic pipeline. A queueing
        // rejection can hide a later failed read. Only reuse known-good streams.
        if offset > 0 && result.is_err() {
            self.reconnect();
            return result;
        }
        self.observe(result)
    }
    fn supports_pipelining(&self) -> bool {
        matches!(
            self,
            Self::Job {
                state: JobState::Ready(_),
                ..
            }
        )
    }
    fn get_db(&self) -> i64 {
        match self {
            Self::Public { connection, .. } | Self::Renewal(connection) => connection.get_db(),
            Self::Job { client, .. } => match client.as_ref() {
                JobClient::Default(client) => client.get_connection_info().redis.db,
                JobClient::Configured { db, .. } => *db,
            },
        }
    }
    fn check_connection(&mut self) -> bool {
        redis::cmd("PING").query::<String>(self).is_ok()
    }
    fn is_open(&self) -> bool {
        match self {
            Self::Public { connection, .. } | Self::Renewal(connection) => connection.is_open(),
            Self::Job {
                state: JobState::Ready(socket),
                ..
            } => socket.is_open(),
            Self::Job {
                state: JobState::Configured(socket),
                ..
            } => socket.is_open(),
            Self::Job { .. } => false,
        }
    }
}
