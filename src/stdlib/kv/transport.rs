//! The registry chooses the policy at open, never from a caller's handle.
use super::*;
use crate::stdlib::jobs::outcome::{interrupted, Issue};
use crate::stdlib::{redis_setup, redis_tls};
use redis::{ConnectionLike, RedisResult};
use sha2::{Digest, Sha256};

// Keys may contain private identifiers. Tag the primary key consistently
// for both side operations without putting its contents in diagnostics.
fn key_tag(key: &str) -> String {
    hex::encode(&Sha256::digest(key.as_bytes())[..8])
}

pub(super) enum RedisSocket {
    Public {
        url: String,
        connection: redis_setup::Connection,
    },
    Renewal(redis_setup::Connection),
    Job {
        client: Arc<redis::Client>,
        socket: Box<redis::Connection>,
    },
}

impl RedisSocket {
    fn connect(url: &str) -> Result<redis_setup::Connection> {
        redis_setup::Connection::connect_kv(url, redis_tls::default_connect_timeout()).map_err(
            |e| {
                if matches!(e, redis_setup::ConnectError::Timeout(_)) {
                    interrupted(Issue::SetupTimeout);
                }
                IntentError::runtime_error(format!("Failed to connect to Redis: {e}"))
            },
        )
    }

    pub(super) fn public(url: &str) -> Result<Self> {
        Ok(Self::Public {
            url: url.into(),
            connection: Self::connect(url)?,
        })
    }

    // Only a new KV operation may reconnect. Do not continue a partially
    // executed operation on a second socket, even for a legacy side key.
    pub(super) fn begin(&mut self) -> Result<()> {
        if let Self::Public { url, connection } = self {
            if !connection.is_open() {
                *connection = Self::connect(url)?;
            }
        }
        Ok(())
    }

    // Keep legacy hints best-effort on job stores and on definite server
    // errors. A lost reply on a public store must surface. Classify the reply,
    // not socket liveness: EOF can arrive with a complete server error.
    fn interrupted(&self, error: &redis::RedisError) -> bool {
        matches!(self, Self::Public { .. })
            && matches!(
                error.kind(),
                redis::ErrorKind::IoError | redis::ErrorKind::ParseError
            )
    }

    pub(super) fn legacy_hint(&mut self, key: &str) -> Result<Option<String>> {
        match self.get(format!("{key}:__type")) {
            Err(e) if self.interrupted(&e) => Err(IntentError::runtime_error(format!(
                "Redis get (key_sha256={}): legacy type lookup failed: {e}",
                key_tag(key)
            ))),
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

    pub(super) fn pipeline<T: redis::FromRedisValue + Send>(
        &mut self,
        pipe: &redis::Pipeline,
    ) -> RedisResult<T> {
        let result = match self {
            Self::Public { connection, .. } | Self::Renewal(connection) => {
                connection.pipeline(pipe)
            }
            Self::Job { socket, .. } => pipe.query(socket.as_mut()),
        };
        self.observe(result)
    }

    fn observe<T>(&self, result: RedisResult<T>) -> RedisResult<T> {
        if result.as_ref().is_err_and(|e| self.interrupted(e)) {
            interrupted(Issue::ReplyLost);
        }
        result
    }

    fn inner(&mut self) -> &mut dyn ConnectionLike {
        match self {
            Self::Public { connection, .. } | Self::Renewal(connection) => connection,
            Self::Job { socket, .. } => socket.as_mut(),
        }
    }
}

impl ConnectionLike for RedisSocket {
    fn req_command(&mut self, cmd: &redis::Cmd) -> RedisResult<redis::Value> {
        let result = self.inner().req_command(cmd);
        self.observe(result)
    }
    fn req_packed_command(&mut self, cmd: &[u8]) -> RedisResult<redis::Value> {
        self.inner().req_packed_command(cmd)
    }
    fn req_packed_commands(
        &mut self,
        cmd: &[u8],
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<redis::Value>> {
        self.inner().req_packed_commands(cmd, offset, count)
    }
    fn supports_pipelining(&self) -> bool {
        matches!(self, Self::Job { .. })
    }
    fn get_db(&self) -> i64 {
        match self {
            Self::Public { connection, .. } | Self::Renewal(connection) => connection.get_db(),
            Self::Job { socket, .. } => socket.get_db(),
        }
    }
    fn check_connection(&mut self) -> bool {
        self.inner().check_connection()
    }
    fn is_open(&self) -> bool {
        match self {
            Self::Public { connection, .. } | Self::Renewal(connection) => connection.is_open(),
            Self::Job { socket, .. } => socket.is_open(),
        }
    }
}
