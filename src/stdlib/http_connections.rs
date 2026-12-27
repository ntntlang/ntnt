//! A limit on open client connections that slow or silent clients can't exhaust.
//!
//! Every connection costs an open file. Without a limit, clients that connect
//! and send nothing leave none for new visitors, database connections or files.
//! A timeout alone doesn't prevent that: they reconnect. So when the server is
//! full, a new connection takes the place of the one that has gone longest
//! without sending or receiving anything. Connections whose request the
//! application is working on keep their place.

use axum::body::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use std::collections::HashMap;
use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// How soon to look again when the application is working on every connection.
const RECHECK: Duration = Duration::from_millis(50);
/// How long the connection chosen has to close before another is chosen too.
const CLOSE_LIMIT: Duration = Duration::from_secs(5);
const WARN_EVERY: Duration = Duration::from_secs(60);

pub(crate) struct Connections {
    limit: usize,
    places: Arc<Semaphore>,
    open: Mutex<HashMap<u64, Arc<Activity>>>,
    /// Orders everything that happens on any connection. No clock is needed to
    /// tell which has been silent longest.
    sequence: AtomicU64,
    warned: Mutex<Option<Instant>>,
}

impl Connections {
    /// At most `configured`, and always leaving a quarter of the process's open
    /// files for everything else.
    pub(crate) fn new(configured: usize) -> Arc<Self> {
        let limit = open_file_limit()
            .map_or(configured, |files| configured.min(files - files / 4))
            .clamp(1, Semaphore::MAX_PERMITS);
        Arc::new(Self {
            limit,
            places: Arc::new(Semaphore::new(limit)),
            open: Mutex::default(),
            sequence: AtomicU64::new(0),
            warned: Mutex::default(),
        })
    }

    /// Give an accepted stream a place, closing silent connections if the
    /// server is full. Waits while the application is working on every one.
    pub(crate) async fn admit<S>(self: &Arc<Self>, stream: S) -> Tracked<S> {
        let permit = loop {
            if let Ok(permit) = self.places.clone().try_acquire_owned() {
                break permit;
            }
            self.warn_full();
            let wait = if self.close_most_silent() {
                CLOSE_LIMIT
            } else {
                RECHECK
            };
            tokio::select! {
                permit = self.places.clone().acquire_owned() => {
                    break permit.expect("connection places are never closed");
                }
                _ = tokio::time::sleep(wait) => {}
            }
        };
        let id = self.next();
        let activity = Activity::new(id);
        self.lock_open().insert(id, activity.clone());
        Tracked {
            stream,
            closed: Box::pin(activity.close.clone().cancelled_owned()),
            place: Place {
                id,
                activity,
                connections: self.clone(),
                _permit: permit,
            },
        }
    }

    fn next(&self) -> u64 {
        self.sequence.fetch_add(1, Relaxed)
    }

    fn lock_open(&self) -> MutexGuard<'_, HashMap<u64, Arc<Activity>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a place is, or is about to be, free.
    fn close_most_silent(&self) -> bool {
        let mut open = self.lock_open();
        let mut silent: Vec<_> = open
            .iter()
            .map(|(id, activity)| (activity.last.load(Relaxed), *id))
            .collect();
        silent.sort_unstable();
        for (_, id) in silent {
            if self.places.available_permits() > 0 {
                return true;
            }
            if open[&id].close_unless_handled() {
                // Out of the list, so a later attempt picks another.
                open.remove(&id);
                return true;
            }
        }
        false
    }

    fn warn_full(&self) {
        let mut warned = self.warned.lock().unwrap_or_else(|e| e.into_inner());
        if warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
            *warned = Some(Instant::now());
            eprintln!(
                "[WARN] http | all {} connections are in use. Closing the most silent ones to make room. Raise the open file limit (ulimit -n) to allow more.",
                self.limit
            );
        }
    }
}

#[cfg(unix)]
fn open_file_limit() -> Option<usize> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes to the struct it is given.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0;
    // An unlimited value saturates and leaves the configured limit in charge.
    known.then(|| usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX))
}

#[cfg(not(unix))]
fn open_file_limit() -> Option<usize> {
    None
}

/// What one connection is doing.
pub(crate) struct Activity {
    /// When bytes last moved in either direction, as a sequence number.
    last: AtomicU64,
    state: Mutex<State>,
    close: CancellationToken,
}

/// Behind one lock, so that choosing a connection to close and handing its
/// request to the application can't both happen.
#[derive(Default)]
struct State {
    /// Requests whose response has not started.
    requests: usize,
    /// Of those, the ones whose body has not fully arrived.
    receiving: usize,
    had_request: bool,
    closing: bool,
}

impl Activity {
    fn new(last: u64) -> Arc<Self> {
        Arc::new(Self {
            last: AtomicU64::new(last),
            state: Mutex::default(),
            close: CancellationToken::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Cancel this to close the connection whatever it is doing.
    pub(crate) fn close_token(&self) -> CancellationToken {
        self.close.clone()
    }

    /// Close the connection unless the application has one of its requests.
    fn close_unless_handled(&self) -> bool {
        let mut state = self.state();
        if state.requests > state.receiving {
            return false;
        }
        state.closing = true;
        self.close.cancel();
        true
    }

    /// Count a request until the guard drops, and its body until it has
    /// arrived. None once the connection is closing.
    pub(crate) fn request<B: Body>(
        self: &Arc<Self>,
        body: B,
    ) -> Option<(RequestGuard, RequestBody<B>)> {
        let receiving = !body.is_end_stream();
        let mut state = self.state();
        if state.closing {
            return None;
        }
        state.had_request = true;
        state.requests += 1;
        state.receiving += usize::from(receiving);
        drop(state);
        let receiving = receiving.then(|| ReceivingGuard(self.clone()));
        Some((RequestGuard(self.clone()), RequestBody { body, receiving }))
    }

    /// Resolves when the connection should close: to make room, or because it
    /// sent no request within `limit`. Hyper times the wait for later ones, but
    /// only once it knows the HTTP version.
    pub(crate) async fn closing(&self, limit: Duration) {
        if tokio::time::timeout(limit, self.close.cancelled())
            .await
            .is_err()
            && self.state().had_request
        {
            self.close.cancelled().await;
        }
    }
}
pub(crate) struct RequestGuard(Arc<Activity>);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0.state().requests -= 1;
    }
}

struct ReceivingGuard(Arc<Activity>);

impl ReceivingGuard {
    /// The body has arrived, so its request goes to the application next,
    /// unless the connection is closing.
    fn arrived(self) -> io::Result<()> {
        let activity = self.0.clone();
        // From here on the connection can't be chosen, so the answer is final.
        drop(self);
        if activity.state().closing {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }
}

impl Drop for ReceivingGuard {
    fn drop(&mut self) {
        self.0.state().receiving -= 1;
    }
}

/// A request body that notes when all of it has arrived.
pub(crate) struct RequestBody<B> {
    body: B,
    receiving: Option<ReceivingGuard>,
}

impl<B> Body for RequestBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<axum::BoxError>,
{
    type Data = Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::BoxError>>> {
        let frame = ready!(Pin::new(&mut self.body).poll_frame(cx));
        if !matches!(frame, Some(Ok(_))) || self.body.is_end_stream() {
            if let Some(receiving) = self.receiving.take() {
                receiving.arrived()?;
            }
        }
        Poll::Ready(frame.map(|frame| frame.map_err(Into::into)))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A connection's place. Giving it up lets another connection in.
struct Place {
    id: u64,
    activity: Arc<Activity>,
    connections: Arc<Connections>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.connections.lock_open().remove(&self.id);
    }
}

/// A client stream that holds a place, through an upgrade to WebSocket too.
/// Once chosen to make room, it fails its next read or write.
pub(crate) struct Tracked<S> {
    // Closes before the place is given up.
    stream: S,
    closed: Pin<Box<WaitForCancellationFutureOwned>>,
    place: Place,
}

impl<S> Tracked<S> {
    pub(crate) fn activity(&self) -> &Arc<Activity> {
        &self.place.activity
    }

    fn check_open(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.closed.as_mut().poll(cx) {
            Poll::Ready(()) => Err(io::ErrorKind::ConnectionAborted.into()),
            Poll::Pending => Ok(()),
        }
    }

    fn moved_bytes(&self) {
        let now = self.place.connections.next();
        self.place.activity.last.store(now, Relaxed);
    }

    fn wrote(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if matches!(result, Poll::Ready(Ok(1..))) {
            self.moved_bytes();
        }
        result
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tracked<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check_open(cx)?;
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.stream).poll_read(cx, buf))?;
        if buf.filled().len() > before {
            self.moved_bytes();
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tracked<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_open(cx)?;
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.wrote(result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.check_open(cx)?;
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.wrote(result)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body as TestBody;

    #[tokio::test]
    async fn a_connection_is_closed_or_handled_but_never_both() {
        // Nothing for the application yet: it can be closed, and a request that
        // completes at that moment goes nowhere.
        let uploading = Activity::new(0);
        let (_request, body) = uploading.request(TestBody::from("upload")).unwrap();
        assert!(uploading.close_unless_handled());
        assert!(axum::body::to_bytes(TestBody::new(body), 10).await.is_err());
        assert!(uploading.request(TestBody::empty()).is_none());

        // Once the body has arrived, the connection is safe until the response.
        let handled = Activity::new(0);
        let (request, body) = handled.request(TestBody::from("upload")).unwrap();
        let bytes = axum::body::to_bytes(TestBody::new(body), 10).await.unwrap();
        assert_eq!(bytes, "upload");
        assert!(!handled.close_unless_handled());
        // HTTP/2 can start more requests meanwhile.
        let (_other, _body) = handled.request(TestBody::from("other")).unwrap();
        assert!(!handled.close_unless_handled());
        drop(request);
        assert!(handled.close_unless_handled());
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_connection_without_a_request_times_out_here() {
        let limit = Duration::from_secs(620);
        Activity::new(0).closing(limit).await;

        let used = Activity::new(0);
        drop(used.request(TestBody::empty()));
        let mut closing = Box::pin(used.closing(limit));
        tokio::time::advance(limit * 2).await;
        assert!(futures_util::poll!(&mut closing).is_pending());
        assert!(used.close_unless_handled());
        closing.await;
    }

    #[tokio::test(start_paused = true)]
    async fn one_arrival_closes_one_connection() {
        let connections = Connections::new(2);
        let first = connections.admit(tokio::io::empty()).await;
        let second = connections.admit(tokio::io::empty()).await;
        let mut arriving = Box::pin(connections.admit(tokio::io::empty()));
        assert!(futures_util::poll!(&mut arriving).is_pending());
        // The first is slow to close. The second stays.
        assert!(futures_util::poll!(&mut arriving).is_pending());
        assert!(first.activity().close.is_cancelled());
        assert!(!second.activity().close.is_cancelled());
        drop(first);
        arriving.await;
        assert!(!second.activity().close.is_cancelled());
    }
}
