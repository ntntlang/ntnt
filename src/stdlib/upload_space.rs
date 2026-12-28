//! The memory that request bodies share while they arrive and are handled.
//!
//! A body is read before any application code can refuse it, so without a
//! shared limit a few dozen unfinished uploads can use all of a container's
//! memory. When the space is full, new data waits. If an upload in the space
//! won't finish in time at its recent speed, it is dropped to make room. One
//! that is on track is never dropped.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{futures::OwnedNotified, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Every body gets this much without using the shared space, so sign-ins and
/// ordinary forms never wait.
const FREE: usize = 64 * 1024;
/// What an upload uses while it waits: its first part, the piece that needs
/// room, and what the connection has read ahead.
const WAITING_COST: usize = 3 * FREE;
const MB: usize = 1024 * 1024;
const SMALLEST: usize = 16 * MB;
const LARGEST: usize = 512 * MB;
/// How long an upload has before its speed is judged.
const GRACE: Duration = Duration::from_secs(5);
/// Speed is measured over the last one to two of these.
const WINDOW: Duration = Duration::from_secs(3);
/// How often a waiting upload looks again for one to drop.
const RECHECK: Duration = Duration::from_millis(250);
const WARN_EVERY: Duration = Duration::from_secs(60);

/// Why a body was not read to its end.
#[derive(Debug, PartialEq)]
pub(crate) enum Refusal {
    /// The space stayed full until the request was about to time out, or too
    /// many uploads were waiting for it.
    Full,
    /// This upload was too slow to finish, and others needed its space.
    TooSlow,
}

pub(crate) struct UploadSpace {
    limit: usize,
    timeout: Duration,
    state: Mutex<State>,
    changed: Arc<Notify>,
}

#[derive(Default)]
struct State {
    /// Used by every body, arriving or complete.
    used: usize,
    /// The part of `used` that belongs to complete bodies.
    complete: usize,
    /// How many uploads are waiting for room.
    waiting: usize,
    next_id: u64,
    /// In order of arrival.
    arriving: BTreeMap<u64, Progress>,
    warned: Option<Instant>,
}

impl UploadSpace {
    /// A request gets `timeout` from its start, waiting included.
    pub(crate) fn new(limit: usize, timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            limit,
            timeout,
            state: Mutex::default(),
            changed: Arc::default(),
        })
    }

    /// `NTNT_MAX_UPLOAD_MEMORY`, or a quarter of the memory this process may
    /// use, from 16MB to 512MB.
    pub(crate) fn from_env(timeout: Duration) -> Arc<Self> {
        let configured = std::env::var("NTNT_MAX_UPLOAD_MEMORY")
            .ok()
            .and_then(|size| super::http_server::parse_size(&size))
            .filter(|size| *size > 0);
        let limit = configured.unwrap_or_else(|| available_memory().map_or(LARGEST, default_limit));
        Self::new(limit, timeout)
    }

    /// Start reading a body of `expected` bytes, for a request that arrived at
    /// `arrived`. A body that didn't declare its length is expected to be as
    /// long as its limit.
    pub(crate) fn begin(self: &Arc<Self>, expected: u64, arrived: Instant) -> Upload {
        let now = Instant::now();
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        let dropped = CancellationToken::new();
        state.arriving.insert(
            id,
            Progress::new(now, arrived + self.timeout, expected, dropped.clone()),
        );
        drop(state);
        Upload {
            space: self.clone(),
            id,
            held: 0,
            dropped,
            // Answer just before the request itself times out.
            give_up: arrived + self.timeout.mul_f64(0.95),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Give upload `id` room for `more` bytes, if there is any.
    fn admit(&self, id: u64, more: usize) -> bool {
        let mut state = self.lock();
        if let Some(progress) = state.arriving.get_mut(&id) {
            progress.needs_space = true;
        }
        // The oldest upload that needs space may always go on, or uploads that
        // fill it between them would all wait for each other. It can't do so
        // on top of a space already full of complete bodies.
        let oldest = state
            .arriving
            .iter()
            .find(|(_, progress)| progress.needs_space)
            .is_some_and(|(oldest, _)| *oldest == id);
        if state.used + more > self.limit && !(oldest && state.complete < self.limit) {
            return false;
        }
        state.used += more;
        if let Some(progress) = state.arriving.get_mut(&id) {
            progress.held += more;
            let waited = progress.resume(Instant::now());
            state.waiting -= usize::from(waited);
        }
        true
    }

    /// Join the uploads waiting for room, unless they would use more memory
    /// than the space itself.
    fn wait(&self, id: u64) -> Result<(), Refusal> {
        let mut state = self.lock();
        let full = (state.waiting + 1) * WAITING_COST > self.limit;
        let Some(progress) = state.arriving.get_mut(&id) else {
            return Err(Refusal::Full);
        };
        if progress.waiting_since.is_none() {
            if full {
                return Err(Refusal::Full);
            }
            progress.waiting_since = Some(Instant::now());
            state.waiting += 1;
        }
        Ok(())
    }

    /// Drop the upload furthest from finishing in time, if there is one. It
    /// must hold some of the space, and of several that have stopped, the
    /// largest goes. Only one goes at a time: what it frees may be enough.
    fn drop_slowest(&self) {
        let now = Instant::now();
        let mut state = self.lock();
        if state.arriving.values().any(|p| p.dropped.is_cancelled()) {
            return;
        }
        let slowest = state
            .arriving
            .values_mut()
            .filter(|progress| progress.held > 0)
            .filter_map(|progress| {
                let late = progress.late_by(now)?;
                Some((late, progress))
            })
            .max_by(|(a, x), (b, y)| a.total_cmp(b).then(x.held.cmp(&y.held)));
        if let Some((_, progress)) = slowest {
            progress.dropped.cancel();
        }
    }

    fn warn_full(&self) {
        let now = Instant::now();
        let mut state = self.lock();
        if state
            .warned
            .is_some_and(|last| now.duration_since(last) < WARN_EVERY)
        {
            return;
        }
        state.warned = Some(now);
        drop(state);
        eprintln!(
            "[WARN] Request bodies are using all of their {}MB of memory, so new uploads wait. Set NTNT_MAX_UPLOAD_MEMORY to change it.",
            self.limit / MB
        );
    }
}

/// How one upload is going. Its speed counts only time it was allowed to
/// send, not time it waited for room.
struct Progress {
    started: Instant,
    /// When the request times out.
    end: Instant,
    /// Whether it has asked for any of the space, and how much it holds.
    needs_space: bool,
    held: usize,
    expected: u64,
    received: u64,
    waited: Duration,
    waiting_since: Option<Instant>,
    /// (time spent sending, bytes received) one and two windows ago.
    earlier: (Duration, u64),
    latest: (Duration, u64),
    dropped: CancellationToken,
}

impl Progress {
    fn new(now: Instant, end: Instant, expected: u64, dropped: CancellationToken) -> Self {
        Self {
            started: now,
            end,
            needs_space: false,
            held: 0,
            expected,
            received: 0,
            waited: Duration::ZERO,
            waiting_since: None,
            earlier: Default::default(),
            latest: Default::default(),
            dropped,
        }
    }

    fn sending_for(&self, now: Instant) -> Duration {
        let until = self.waiting_since.unwrap_or(now);
        until
            .duration_since(self.started)
            .saturating_sub(self.waited)
    }

    /// Move the measuring points up to now. Nothing has arrived since the
    /// last call.
    fn measure(&mut self, now: Instant) -> Duration {
        let sending = self.sending_for(now);
        while sending.saturating_sub(self.latest.0) >= WINDOW {
            self.earlier = self.latest;
            self.latest = (self.latest.0 + WINDOW, self.received);
        }
        sending
    }

    fn receive(&mut self, now: Instant, bytes: u64) {
        self.measure(now);
        self.received += bytes;
    }

    /// Whether it had been waiting.
    fn resume(&mut self, now: Instant) -> bool {
        let Some(since) = self.waiting_since.take() else {
            return false;
        };
        self.waited += now.duration_since(since);
        true
    }

    /// How many seconds after its end the rest would arrive at its recent
    /// speed, or `None` if it is on track or too new to judge.
    fn late_by(&mut self, now: Instant) -> Option<f64> {
        let sending = self.measure(now);
        let left = self.expected.saturating_sub(self.received);
        if sending < GRACE || left == 0 {
            return None;
        }
        let bytes = (self.received - self.earlier.1) as f64;
        let speed = bytes / (sending - self.earlier.0).as_secs_f64();
        let late = left as f64 / speed - self.end.saturating_duration_since(now).as_secs_f64();
        (late > 0.0).then_some(late)
    }
}

/// A body on its way in. Dropping it gives its space back.
pub(crate) struct Upload {
    space: Arc<UploadSpace>,
    id: u64,
    held: usize,
    dropped: CancellationToken,
    give_up: Instant,
}

impl Upload {
    /// Wait for the next piece, unless this upload is dropped first.
    pub(crate) async fn or_dropped<T>(
        &self,
        next: impl std::future::Future<Output = T>,
    ) -> Result<T, Refusal> {
        tokio::select! {
            biased;
            _ = self.dropped.cancelled() => Err(Refusal::TooSlow),
            next = next => Ok(next),
        }
    }

    /// Count a piece that has arrived, waiting until there is room for it.
    /// `kept` is how much of the body is in memory with it.
    pub(crate) async fn receive(&mut self, bytes: usize, kept: usize) -> Result<(), Refusal> {
        if let Some(progress) = self.space.lock().arriving.get_mut(&self.id) {
            progress.receive(Instant::now(), bytes as u64);
        }
        let more = kept.saturating_sub(FREE).saturating_sub(self.held);
        if more == 0 {
            return Ok(());
        }
        loop {
            // Watch before looking, so room made in between is not missed.
            let changed: OwnedNotified = self.space.changed.clone().notified_owned();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.space.admit(self.id, more) {
                self.held += more;
                return Ok(());
            }
            self.space.warn_full();
            self.space.wait(self.id)?;
            self.space.drop_slowest();
            tokio::select! {
                biased;
                _ = self.dropped.cancelled() => return Err(Refusal::TooSlow),
                _ = tokio::time::sleep_until(self.give_up) => return Err(Refusal::Full),
                _ = changed => {}
                _ = tokio::time::sleep(RECHECK) => {}
            }
        }
    }

    /// Nothing more of this body will be kept, though it is still being read.
    pub(crate) fn release(&mut self) {
        let mut state = self.space.lock();
        state.used -= std::mem::take(&mut self.held);
        let left = state.arriving.remove(&self.id);
        state.waiting -= usize::from(left.is_some_and(|p| p.waiting_since.is_some()));
        drop(state);
        self.space.changed.notify_waiters();
    }

    /// The whole body is here. It keeps its space until the result is dropped.
    pub(crate) fn complete(mut self) -> CompleteBody {
        let bytes = std::mem::take(&mut self.held);
        self.space.lock().complete += bytes;
        CompleteBody {
            space: self.space.clone(),
            bytes,
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.release();
    }
}

/// The space of a body the application is handling.
pub(crate) struct CompleteBody {
    space: Arc<UploadSpace>,
    bytes: usize,
}

impl std::fmt::Debug for CompleteBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CompleteBody({})", self.bytes)
    }
}

impl Drop for CompleteBody {
    fn drop(&mut self) {
        let mut state = self.space.lock();
        state.used -= self.bytes;
        state.complete -= self.bytes;
        drop(state);
        self.space.changed.notify_waiters();
    }
}

fn default_limit(memory: u64) -> usize {
    usize::try_from(memory / 4)
        .unwrap_or(LARGEST)
        .clamp(SMALLEST, LARGEST)
}

/// The machine's memory, or the container's limit if that is lower.
fn available_memory() -> Option<u64> {
    let machine = machine_memory();
    #[cfg(target_os = "linux")]
    let limit = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|groups| container_limit(&groups, std::path::Path::new("/sys/fs/cgroup")));
    #[cfg(not(target_os = "linux"))]
    let limit = None;
    [machine, limit].into_iter().flatten().min()
}

#[cfg(unix)]
fn machine_memory() -> Option<u64> {
    // SAFETY: sysconf only reads the setting named by its argument.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    u64::try_from(pages)
        .ok()?
        .checked_mul(u64::try_from(size).ok()?)
        .filter(|memory| *memory > 0)
}

#[cfg(not(unix))]
fn machine_memory() -> Option<u64> {
    None
}

/// The lowest memory limit on this process's control group or any above it.
/// Without a limit, version 2 says `max` and version 1 a number larger than
/// any machine.
#[cfg(target_os = "linux")]
fn container_limit(groups: &str, root: &std::path::Path) -> Option<u64> {
    groups
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ':');
            let (_, controllers, path) = (parts.next()?, parts.next()?, parts.next()?);
            let (root, file) = if controllers.is_empty() {
                (root.to_path_buf(), "memory.max")
            } else if controllers.split(',').any(|c| c == "memory") {
                (root.join("memory"), "memory.limit_in_bytes")
            } else {
                return None;
            };
            // A container often sees its own group at the root, whatever the
            // path says, so look at every level.
            let group = std::path::Path::new(path.trim_start_matches('/'));
            group
                .ancestors()
                .filter_map(|group| {
                    let limit = std::fs::read_to_string(root.join(group).join(file)).ok()?;
                    limit.trim().parse::<u64>().ok()
                })
                .min()
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);

    async fn after(seconds: f64) {
        tokio::time::advance(Duration::from_secs_f64(seconds)).await;
    }

    /// An upload that has sent `sent` of `expected` bytes.
    async fn upload(space: &Arc<UploadSpace>, expected: usize, sent: usize) -> Upload {
        let mut upload = space.begin(expected as u64, Instant::now());
        upload.receive(sent, sent).await.unwrap();
        upload
    }

    fn used(space: &UploadSpace) -> usize {
        space.lock().used
    }

    #[tokio::test(start_paused = true)]
    async fn small_bodies_never_use_the_space() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let _full = upload(&space, 2 * MB, MB + FREE).await;
        assert_eq!(used(&space), MB);
        let mut forms = Vec::new();
        for _ in 0..100 {
            forms.push(upload(&space, FREE, FREE).await);
        }
        assert_eq!(used(&space), MB);
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_waits_for_room_and_then_goes_on() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let first = upload(&space, 2 * MB, MB + FREE).await.complete();
        let mut second = space.begin(MB as u64, Instant::now());
        {
            let waiting = second.receive(MB, MB);
            tokio::pin!(waiting);
            assert!(futures_util::poll!(&mut waiting).is_pending());
            drop(first);
            waiting.await.unwrap();
        }
        drop(second);
        assert_eq!(used(&space), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_space_refuses_just_before_the_request_times_out() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let _handled = upload(&space, 2 * MB, MB + FREE).await.complete();
        let mut late = space.begin(MB as u64, Instant::now());
        let waiting = late.receive(MB, MB);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        after(28.0).await;
        assert!(futures_util::poll!(&mut waiting).is_pending());
        after(1.0).await;
        assert_eq!(
            futures_util::poll!(&mut waiting),
            std::task::Poll::Ready(Err(Refusal::Full))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_counts_from_when_the_request_arrived() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let _handled = upload(&space, 2 * MB, MB + FREE).await.complete();
        let arrived = Instant::now();
        // The route's own check took this long.
        after(20.0).await;
        let mut late = space.begin(MB as u64, arrived);
        let waiting = late.receive(MB, MB);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        after(9.0).await;
        assert_eq!(
            futures_util::poll!(&mut waiting),
            std::task::Poll::Ready(Err(Refusal::Full))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_that_fill_the_space_between_them_still_finish() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let mut first = upload(&space, 2 * MB, MB / 2 + FREE).await;
        let mut second = upload(&space, 2 * MB, MB / 2 + FREE).await;
        let waiting = second.receive(MB, 3 * MB / 2 + FREE);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        // The oldest goes past the limit rather than wait for the other.
        first.receive(MB, 3 * MB / 2 + FREE).await.unwrap();
        let first = first.complete();
        // Now the other is the oldest, but complete bodies fill the space.
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(first);
        waiting.await.unwrap();
    }

    /// Fill the space with one upload, then ask for more room.
    async fn dropped_for_room(space: &Arc<UploadSpace>, first: &Upload) -> bool {
        let mut next = space.begin(MB as u64, Instant::now());
        let waiting = next.receive(MB, MB);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        first.dropped.is_cancelled()
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_upload_makes_room() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let stalled = upload(&space, 2 * MB, MB + FREE).await;
        after(4.9).await;
        assert!(
            !dropped_for_room(&space, &stalled).await,
            "too new to judge"
        );
        after(1.2).await;
        assert!(dropped_for_room(&space, &stalled).await);
        assert_eq!(
            stalled.or_dropped(std::future::pending::<()>()).await,
            Err(Refusal::TooSlow)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn sending_most_of_a_body_and_then_a_trickle_does_not_hold_the_space() {
        let space = UploadSpace::new(9 * MB, TIMEOUT);
        let mut upload = upload(&space, 10 * MB, 9 * MB + FREE).await;
        for sent in 1..=7 {
            after(1.0).await;
            upload
                .receive(1, 9 * MB + FREE + sent)
                .await
                .expect("room for a byte: it is the oldest");
        }
        // By average speed it would be nearly done.
        assert!(dropped_for_room(&space, &upload).await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_that_will_finish_in_time_is_never_dropped() {
        // 10MB at 400KB/s takes 25.6 of its 30 seconds.
        let space = UploadSpace::new(MB, TIMEOUT);
        let mut slow = space.begin(10 * MB as u64, Instant::now());
        let mut sent = 0;
        while sent < 10 * MB {
            after(0.5).await;
            sent += 200 * 1024;
            slow.receive(200 * 1024, sent).await.unwrap();
            assert!(!dropped_for_room(&space, &slow).await, "at {sent}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_room_does_not_count_as_slow() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let handled = upload(&space, 2 * MB, MB + FREE).await.complete();
        let mut waited = space.begin(2 * MB as u64, Instant::now());
        {
            let waiting = waited.receive(MB, MB);
            tokio::pin!(waiting);
            assert!(futures_util::poll!(&mut waiting).is_pending());
            after(12.0).await;
            assert!(futures_util::poll!(&mut waiting).is_pending());
            drop(handled);
            waiting.await.unwrap();
        }
        assert!(!dropped_for_room(&space, &waited).await);
    }

    #[tokio::test(start_paused = true)]
    async fn only_one_upload_is_dropped_at_a_time_slowest_first() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let mut slow = upload(&space, 10 * MB, MB / 2 + FREE).await;
        let stalled = upload(&space, 10 * MB, MB / 2 + FREE).await;
        for sent in 1..=7 {
            after(1.0).await;
            slow.receive(1024, MB / 2 + FREE + sent * 1024)
                .await
                .unwrap();
        }
        assert!(dropped_for_room(&space, &stalled).await);
        assert!(!dropped_for_room(&space, &slow).await);
        drop(stalled);
        let mut next = space.begin(MB as u64, Instant::now());
        next.receive(MB / 4, MB / 4).await.unwrap();
        assert!(!slow.dropped.is_cancelled(), "there was room already");
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_small_body_does_not_get_in_the_way() {
        let space = UploadSpace::new(MB, TIMEOUT);
        // Declares a lot, sends almost nothing, and is older than the rest.
        let idle = upload(&space, 10 * MB, 1).await;
        let mut first = upload(&space, 2 * MB, MB / 2 + FREE).await;
        let second = upload(&space, 2 * MB, MB / 2 + FREE).await;
        first.receive(MB / 4, 3 * MB / 4 + FREE).await.unwrap();
        after(7.0).await;
        // Both stopped, and dropping the idle one would free nothing.
        assert!(dropped_for_room(&space, &first).await);
        assert!(!idle.dropped.is_cancelled());
        assert!(!second.dropped.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_that_wait_have_a_limit_too() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let handled = upload(&space, 2 * MB, MB + FREE).await.complete();
        let mut uploads: Vec<_> = (0..6)
            .map(|_| space.begin(MB as u64, Instant::now()))
            .collect();
        let mut waiting: Vec<_> = uploads
            .iter_mut()
            .map(|upload| Box::pin(upload.receive(MB / 8, MB / 8)))
            .collect();
        for (n, upload) in waiting.iter_mut().enumerate() {
            let first = futures_util::poll!(upload.as_mut());
            // Five times 192KB fits in 1MB.
            if n < 5 {
                assert!(first.is_pending(), "{n}");
            } else {
                assert_eq!(first, std::task::Poll::Ready(Err(Refusal::Full)));
            }
        }
        // Once they go on, others can wait again.
        drop(handled);
        for upload in waiting.into_iter().take(5) {
            upload.await.unwrap();
        }
        assert_eq!(space.lock().waiting, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_body_gives_its_space_back_while_it_is_read() {
        let space = UploadSpace::new(MB, TIMEOUT);
        let mut refused = upload(&space, 2 * MB, MB + FREE).await;
        refused.release();
        assert_eq!(used(&space), 0);
        refused.receive(MB, 0).await.unwrap();
        assert_eq!(used(&space), 0);
    }

    #[test]
    fn the_limit_is_a_quarter_of_memory_within_bounds() {
        for (memory, limit) in [(32, 16), (256, 64), (512, 128), (1024, 256), (65_536, 512)] {
            assert_eq!(default_limit(memory * MB as u64), limit * MB);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn container_limits_are_found_at_any_level() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("memory.max", "536870912\n");
        // The path is the host's, which this container can't see.
        assert_eq!(
            container_limit("0::/system.slice/docker-1.scope\n", root.path()),
            Some(536_870_912)
        );
        write("a/memory.max", "268435456\n");
        write("a/b/memory.max", "max\n");
        assert_eq!(container_limit("0::/a/b\n", root.path()), Some(268_435_456));
        write("memory/c/memory.limit_in_bytes", "134217728\n");
        assert_eq!(
            container_limit("5:cpu,memory:/c\n0::/none\n", root.path()),
            Some(134_217_728)
        );
        assert_eq!(container_limit("4:cpu:/c\n", root.path()), None);
    }
}
