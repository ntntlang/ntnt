//! Private child lifetime gate. Dropping the parent lock also frees a survivor
//! if the test unwinds. No PID from a file is ever used as a signal target.
use std::fs::{self, File};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const HANG_GUARD: Duration = Duration::from_secs(60);

pub fn until<T>(event: &str, mut observe: impl FnMut() -> Option<T>) -> T {
    let limit = Instant::now() + HANG_GUARD;
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(Instant::now() < limit, "waiting for {event}");
        std::thread::yield_now();
    }
}

pub struct Gate {
    release: mpsc::Sender<()>,
    watchdog: Option<std::thread::JoinHandle<bool>>,
    dir: tempfile::TempDir,
}

impl Gate {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let release = File::create_new(dir.path().join("release")).unwrap();
        release.lock().unwrap();
        // Tests call blocking run/wait APIs. A missing signal must fail the
        // test rather than leave that API and the child waiting on each other.
        let (send, recv) = mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            let released = recv.recv_timeout(HANG_GUARD).is_ok();
            drop(release);
            released
        });
        Self {
            release: send,
            watchdog: Some(watchdog),
            dir,
        }
    }

    pub fn path(&self) -> &str {
        self.dir.path().to_str().unwrap()
    }

    pub fn release(&mut self) {
        if let Some(watchdog) = self.watchdog.take() {
            let _ = self.release.send(());
            let released = watchdog.join().unwrap_or(false);
            assert!(
                released || std::thread::panicking(),
                "child gate watchdog expired"
            );
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn wait_exit(live: &File) {
    // OS lock cleanup can lag process exit. The parent gate remains closed
    // for killed children, so a surviving writer cannot finish on its own.
    until("live lock release", || match live.try_lock() {
        Ok(()) => Some(()),
        Err(fs::TryLockError::WouldBlock) => None,
        Err(e) => panic!("live lock: {e}"),
    });
}

pub fn ready(dir: impl AsRef<Path>) -> File {
    let dir = dir.as_ref();
    let path = dir.join("ready");
    until("child to hold the live lock", || {
        path.try_exists().unwrap().then_some(())
    });
    let live = File::open(dir.join("live")).unwrap();
    assert!(matches!(live.try_lock(), Err(fs::TryLockError::WouldBlock)));
    live
}

pub fn hold(dir: &Path) {
    let release = File::open(dir.join("release")).unwrap();
    let live = File::create_new(dir.join("live")).unwrap();
    live.lock().unwrap();
    File::create_new(dir.join("ready")).unwrap();
    release.lock().unwrap();
}
