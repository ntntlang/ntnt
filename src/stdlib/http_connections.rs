//! A limit on open client connections that slow or silent clients can't exhaust.
//!
//! Every connection costs an open file. Without a limit, clients that connect
//! and send nothing leave none for new visitors, database connections or files.
//! A timeout alone doesn't prevent that: they reconnect. So when the server is
//! full, a new connection takes the place of the one that has gone longest
//! without sending or receiving anything. Connections whose request the
//! application is working on keep their place.

use axum::body::Bytes;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use std::collections::HashMap;
use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// How soon to close another connection if the last one chosen, or none, gave
/// up its place.
const RETRY: Duration = Duration::from_millis(50);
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
            self.close_most_silent();
            tokio::select! {
                permit = self.places.clone().acquire_owned() => {
                    break permit.expect("connection places are never closed");
                }
                _ = tokio::time::sleep(RETRY) => {}
            }
        };
        let id = self.next();
        let activity = Arc::new(Activity {
            last: AtomicU64::new(id),
            requests: AtomicUsize::new(0),
            receiving: AtomicUsize::new(0),
            close: CancellationToken::new(),
        });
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

    fn lock_open(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Activity>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn close_most_silent(&self) {
        let mut open = self.lock_open();
        let silent = open
            .iter()
            .filter(|(_, activity)| !activity.being_handled())
            .min_by_key(|(_, activity)| activity.last.load(Relaxed))
            .map(|(id, _)| *id);
        // Out of the list, so the next attempt picks another.
        if let Some(activity) = silent.and_then(|id| open.remove(&id)) {
            activity.close.cancel();
        }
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
    /// Requests whose response has not started.
    requests: AtomicUsize,
    /// Requests whose body has not fully arrived.
    receiving: AtomicUsize,
    close: CancellationToken,
}

impl Activity {
    fn being_handled(&self) -> bool {
        self.requests.load(Relaxed) > self.receiving.load(Relaxed)
    }

    /// Count a request until the guard drops, and its body until it has arrived.
    pub(crate) fn request(self: &Arc<Self>, body: Incoming) -> (RequestGuard, RequestBody) {
        let receiving = (!body.is_end_stream()).then(|| {
            self.receiving.fetch_add(1, Relaxed);
            ReceivingGuard(self.clone())
        });
        self.requests.fetch_add(1, Relaxed);
        (RequestGuard(self.clone()), RequestBody { body, receiving })
    }
}

pub(crate) struct RequestGuard(Arc<Activity>);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0.requests.fetch_sub(1, Relaxed);
    }
}

struct ReceivingGuard(Arc<Activity>);

impl Drop for ReceivingGuard {
    fn drop(&mut self) {
        self.0.receiving.fetch_sub(1, Relaxed);
    }
}

/// A request body that notes when all of it has arrived.
pub(crate) struct RequestBody {
    body: Incoming,
    receiving: Option<ReceivingGuard>,
}

impl Body for RequestBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let frame = ready!(Pin::new(&mut self.body).poll_frame(cx));
        if !matches!(frame, Some(Ok(_))) || self.body.is_end_stream() {
            self.receiving = None;
        }
        Poll::Ready(frame)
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
