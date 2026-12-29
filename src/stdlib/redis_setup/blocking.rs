//! Sync adapter for typed commands, scripts and pipelines. Only the I/O
//! reactor is shared; the caller owns the session and its driver.
use super::Session;
use crate::stdlib::concurrent::CancelToken;
use redis::{Cmd, ConnectionLike, RedisResult, Value};
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::runtime::{Builder, Handle, Runtime};

pub(crate) struct Connection(Session);

// No command tasks or driver tasks are spawned. The caller polls both, so a
// timeout drops the socket before control returns to the interpreter. A
// separate reactor keeps I/O and timers running even in a synchronous call
// from inside an unrelated single-thread Tokio runtime.
fn drive<T: Send>(work: impl Future<Output = T> + Send) -> RedisResult<T> {
    const FAILED: &str = "Redis runtime unavailable";
    // Failure to start the bridge cannot have polled the request. A panic
    // joining a started thread, however, can follow a committed write.
    let unavailable = || redis::RedisError::from((redis::ErrorKind::ClientError, FAILED));
    static RUNTIME: LazyLock<Result<Runtime, &'static str>> = LazyLock::new(|| {
        Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("ntnt-redis-io")
            .enable_all()
            .build()
            .map_err(|_| FAILED)
    });
    let handle = RUNTIME.as_ref().map_err(|_| unavailable())?.handle();
    #[cfg(test)]
    let clock = super::TEST_RUNTIME.with_borrow(Clone::clone);
    #[cfg(test)]
    let handle = clock.as_ref().unwrap_or(handle);
    let _waiting = crate::stdlib::worker_pool::Waiting::start();
    if Handle::try_current().is_err() {
        return Ok(handle.block_on(work));
    }
    // Tokio forbids a nested block_on. Join the borrowed operation rather
    // than detaching a new owner of an unconfirmed write.
    std::thread::scope(|scope| {
        let spawn = || {
            std::thread::Builder::new()
                .name("ntnt-redis-call".into())
                .spawn_scoped(scope, || handle.block_on(work))
        };
        #[cfg(test)]
        let spawn = || {
            if super::FAIL_CALL_SPAWN.try_with(|_| ()).is_ok() {
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            } else {
                spawn()
            }
        };
        spawn()
            .map_err(|_| unavailable())?
            .join()
            .map_err(|_| std::io::Error::other(FAILED).into())
    })
}

#[cfg(test)]
#[tokio::test]
async fn a_started_bridge_panic_is_not_a_spawn_failure() {
    let error = drive::<()>(async { panic!("already polled") }).unwrap_err();
    assert_eq!(error.kind(), redis::ErrorKind::IoError);
}

// Take the invocation signal before drive() can move work to a scoped
// thread. Dropping a polled exchange drops its driver and stream together;
// the next independent caller may reconnect, never resume this command.
fn drive_kv<T: Send>(
    stop: Option<Arc<CancelToken>>,
    work: impl Future<Output = T> + Send,
) -> RedisResult<T> {
    let Some(stop) = stop else { return drive(work) };
    drive(async move {
        tokio::select! {
            biased;
            _ = stop.cancelled() => Err(std::io::Error::other("Redis KV job cancelled").into()),
            output = work => Ok(output),
        }
    })?
}

impl Connection {
    pub(crate) fn connect(url: &str, limit: Duration) -> Result<Self, String> {
        drive(Session::connect(url, limit))
            .map_err(|e| e.to_string())?
            .map(Self)
    }

    pub(crate) fn connect_kv(
        url: &str,
        policy: super::KvTimeouts,
        stop: Option<Arc<CancelToken>>,
    ) -> Result<Self, super::ConnectError> {
        let limit = policy
            .connect
            .unwrap_or_else(super::redis_tls::default_connect_timeout);
        drive_kv(
            stop,
            Session::connect_for(url, limit, super::Purpose::PublicKv(policy)),
        )
        .map_err(|e| e.to_string())?
        .map(Self)
    }

    // The initial private-open ceiling is not an explicit connect_timeout_ms:
    // the latter alone changes how setup time is shared across addresses.
    pub(crate) fn connect_queue(
        url: &str,
        policy: super::KvTimeouts,
        limit: Duration,
        stop: Option<Arc<CancelToken>>,
    ) -> Result<Self, super::ConnectError> {
        drive_kv(
            stop,
            Session::connect_for(url, limit, super::Purpose::Queue(policy)),
        )
        .map_err(|e| e.to_string())?
        .map(Self)
    }

    pub(crate) fn set_queue_waits(&mut self, policy: super::KvTimeouts) {
        self.0.command_wait = super::CommandWait::Public(policy);
    }

    // Only the optional lease helper uses this path. Retiring its owner
    // interrupts DNS/setup and an in-flight exchange, not just the next call.
    // Native DNS can finish later under the resolver's own permit.
    pub(crate) fn connect_renewal(
        url: &str,
        setup: Duration,
        wait: Duration,
        mut stop: tokio::sync::watch::Receiver<()>,
    ) -> Option<Self> {
        drive(async move {
            let mut session = tokio::select! {
                biased;
                _ = stop.changed() => return None,
                result = Session::connect_for(url, setup, super::Purpose::Renewal(wait)) => result.ok()?,
            };
            let mut socket = session.socket.take()?;
            let driver = socket.driver;
            // The driver owns the stream. Dropping it also finishes a pending
            // query with a closed connection; no independent task survives.
            socket.driver = Box::pin(async move {
                tokio::select! {
                    biased;
                    _ = stop.changed() => (),
                    () = driver => (),
                }
            });
            session.socket = Some(socket);
            Some(Self(session))
        })
        .ok()?
    }

    pub(crate) fn kv_command(
        &mut self,
        cmd: &Cmd,
        stop: Option<Arc<CancelToken>>,
    ) -> RedisResult<Value> {
        drive_kv(stop, self.0.request(cmd))?
    }

    // For an unfiltered read pipeline, separate draining the entire response
    // from interpreting its values. A server error is data until that point.
    pub(crate) fn read_pipeline<T: redis::FromRedisValue>(
        &mut self,
        pipe: &redis::Pipeline,
    ) -> RedisResult<T> {
        let replies = drive(
            self.0
                .exchange(async |client| client.send_packed_commands(pipe, 0, pipe.len()).await),
        )??;
        redis::from_owned_redis_value(Value::Array(replies).extract_error()?)
    }

    // Pass the typed pipeline to redis-rs, which knows how to frame MULTI/EXEC,
    // check queued errors and filter ignored replies in a single exchange.
    pub(crate) fn pipeline<T: redis::FromRedisValue + Send>(
        &mut self,
        pipeline: &redis::Pipeline,
        stop: Option<Arc<CancelToken>>,
    ) -> RedisResult<T> {
        drive_kv(
            stop,
            self.0
                .exchange(async |client| pipeline.query_async(client).await),
        )?
    }
}

impl ConnectionLike for Connection {
    fn req_command(&mut self, cmd: &Cmd) -> RedisResult<Value> {
        drive(self.0.request(cmd))?
    }

    // Cmd::query and Script::invoke both enter through req_command. The
    // async driver takes typed commands, not pre-encoded byte streams.
    fn req_packed_command(&mut self, _: &[u8]) -> RedisResult<Value> {
        Err((
            redis::ErrorKind::ClientError,
            "Pre-encoded Redis commands are unsupported",
        )
            .into())
    }

    fn req_packed_commands(&mut self, _: &[u8], _: usize, _: usize) -> RedisResult<Vec<Value>> {
        Err((
            redis::ErrorKind::ClientError,
            "Use the typed Redis pipeline adapter",
        )
            .into())
    }

    fn supports_pipelining(&self) -> bool {
        false
    }

    fn get_db(&self) -> i64 {
        self.0.socket.as_ref().map_or(0, |socket| {
            redis::aio::ConnectionLike::get_db(&socket.client)
        })
    }

    fn check_connection(&mut self) -> bool {
        redis::cmd("PING").query::<String>(self).is_ok()
    }

    fn is_open(&self) -> bool {
        self.0.socket.is_some()
    }
}
