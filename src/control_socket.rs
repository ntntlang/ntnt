//! Owner-locked Unix worker control endpoints. See docs/worker-control.md.
//! Protocol: one newline-delimited JSON request and response per connection.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};

/// Explicit options take precedence over NTNT_CONTROL_SOCKET / NTNT_WORKER_GROUP.
#[derive(Clone, Debug, Default)]
pub struct ControlOptions {
    pub control_socket: Option<PathBuf>,
    pub worker_group: Option<String>,
}

thread_local! {
    #[cfg(all(test, unix))]
    pub(crate) static BEFORE_JOIN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static SOURCE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Scope source identity to a native worker call, without changing process environment.
pub fn with_source<T>(source: Option<&Path>, call: impl FnOnce() -> T) -> T {
    struct Restore(Option<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SOURCE.with(|s| {
                s.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(SOURCE.with(|s| s.replace(source.map(Path::to_path_buf))));
    call()
}

/// Canonical nearest ntnt.toml ancestor, or the supplied source directory.
pub fn project_identity(context: &Path) -> std::io::Result<PathBuf> {
    let canonical = context.canonicalize()?;
    let directory = if canonical.is_file() {
        canonical.parent().unwrap()
    } else {
        &canonical
    };
    Ok(directory
        .ancestors()
        .find(|p| p.join("ntnt.toml").is_file())
        .unwrap_or(directory)
        .to_path_buf())
}

/// Resolve an endpoint identically for server and client. Relative explicit paths
/// are relative to canonical project identity, not the shell's working directory.
/// On Unix, creates/validates the private default runtime directory on first use.
pub fn resolve(context: &Path, options: &ControlOptions) -> std::io::Result<PathBuf> {
    let explicit = options
        .control_socket
        .clone()
        .or_else(|| std::env::var_os("NTNT_CONTROL_SOCKET").map(PathBuf::from));
    let group = options.worker_group.clone().or_else(|| {
        std::env::var_os("NTNT_WORKER_GROUP").map(|s| s.to_string_lossy().into_owned())
    });
    #[cfg(not(unix))]
    {
        let _ = (context, explicit, group);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix worker control sockets and worker groups are unsupported on Windows",
        ))
    }
    #[cfg(unix)]
    {
        use sha2::{Digest, Sha256};
        use std::os::unix::ffi::OsStrExt;
        let group = group.as_deref().unwrap_or("default");
        if group.is_empty() {
            return Err(invalid("worker group must not be empty"));
        }
        let path = if let Some(path) = explicit {
            if path.as_os_str().is_empty() {
                return Err(invalid("control socket path must not be empty"));
            }
            let path = if path.is_absolute() {
                path
            } else {
                project_identity(context)?.join(path)
            };
            let parent = path
                .parent()
                .ok_or_else(|| invalid("control socket requires a parent directory"))?;
            let parent = parent
                .canonicalize()
                .map_err(|e| endpoint_error(&path, e))?;
            parent.join(
                path.file_name()
                    .ok_or_else(|| invalid("control socket requires a filename"))?,
            )
        } else {
            let project = project_identity(context)?;
            let mut hash = Sha256::new();
            hash.update(project.as_os_str().as_bytes());
            hash.update([0]);
            hash.update(group.as_bytes());
            runtime_directory()?.join(format!("{}.sock", hex::encode(&hash.finalize()[..20])))
        };
        // macOS has the smallest supported sockaddr_un pathname (104 bytes).
        if path.as_os_str().as_bytes().len() > 103 || path.as_os_str().as_bytes().contains(&0) {
            return Err(endpoint_error(
                &path,
                "Unix socket path must be at most 103 bytes and contain no NUL",
            ));
        }
        validate_parent(&path)?;
        Ok(path)
    }
}

/// Several worker processes may share one default group endpoint. Each takes
/// the first free numbered slot: `<name>.sock`, then `<name>.1.sock`, ... Every
/// slot has its own ownership lock. Explicit socket paths stay single-owner.
pub const MAX_GROUP_INSTANCES: usize = 1000;
/// Longest slot suffix, `.999`, reserved in default runtime path budgets.
#[cfg(unix)]
const SLOT_SUFFIX_MAX: usize = 4;

fn explicit_path(options: &ControlOptions) -> bool {
    options.control_socket.is_some() || std::env::var_os("NTNT_CONTROL_SOCKET").is_some()
}

/// Endpoint of one group slot; slot 0 is the base endpoint itself.
pub fn instance_path(base: &Path, slot: usize) -> PathBuf {
    if slot == 0 {
        return base.to_path_buf();
    }
    let name = base.file_name().unwrap_or_default().to_string_lossy();
    let stem = name.strip_suffix(".sock").unwrap_or(&name);
    base.with_file_name(format!("{stem}.{slot}.sock"))
}

/// Every endpoint a client should address, in slot order: the explicit
/// socket, or each existing slot of the default group endpoint. Stale slots
/// are included; callers skip those that refuse connections.
pub fn resolve_instances(
    context: &Path,
    options: &ControlOptions,
) -> std::io::Result<Vec<PathBuf>> {
    let base = resolve(context, options)?;
    if explicit_path(options) {
        return Ok(vec![base]);
    }
    let name = base
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let stem = name.strip_suffix(".sock").unwrap_or(&name).to_owned();
    let mut slots = vec![];
    let entries = match std::fs::read_dir(base.parent().unwrap_or(Path::new("/"))) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![base]),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let file = entry?.file_name().to_string_lossy().into_owned();
        let slot = if file == name {
            Some(0)
        } else {
            file.strip_prefix(&stem)
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.strip_suffix(".sock"))
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| (1..MAX_GROUP_INSTANCES).contains(n))
        };
        if let Some(slot) = slot {
            slots.push(slot);
        }
    }
    slots.sort_unstable();
    if slots.is_empty() {
        return Ok(vec![base]);
    }
    Ok(slots
        .into_iter()
        .map(|slot| instance_path(&base, slot))
        .collect())
}

#[cfg(unix)]
fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into())
}
#[cfg(unix)]
fn endpoint_error(path: &Path, error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(format!("control socket {}: {error}", path.display()))
}

#[cfg(unix)]
fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn validate_directory(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path)?;
    if !m.is_dir() || m.uid() != uid() || m.mode() & 0o077 != 0 {
        return Err(endpoint_error(path, "directory must be owned by the caller and have safe permissions (runtime and explicit parent: 0700)"));
    }
    Ok(())
}

#[cfg(unix)]
fn private_directory(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(endpoint_error(path, e)),
    }
    validate_directory(path)
}

#[cfg(unix)]
fn runtime_directory() -> std::io::Result<PathBuf> {
    if let Some(base) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if base.is_absolute()
            && base.as_os_str().len() + "/ntnt/".len() + 40 + SLOT_SUFFIX_MAX + ".sock".len() <= 103
            && validate_directory(&base).is_ok()
        {
            let path = base.join("ntnt");
            private_directory(&path)?;
            return Ok(path);
        }
    }
    // A short, stable path on Linux/macOS; do not inherit a long or untrusted TMPDIR.
    let path = PathBuf::from(format!("/tmp/ntnt-{}", uid()));
    private_directory(&path)?;
    Ok(path)
}

#[cfg(unix)]
fn validate_parent(path: &Path) -> std::io::Result<()> {
    validate_directory(path.parent().ok_or_else(|| invalid("missing parent"))?)
        .map_err(|e| endpoint_error(path, e))
}

/// Probe without consuming a stream listener's backlog. A live stream socket
/// rejects a datagram peer with EPROTOTYPE even before listen(). In particular,
/// macOS STREAM connect can return ECONNREFUSED merely because a backlog is full.
#[cfg(unix)]
fn probe_live_endpoint(path: &Path) -> std::io::Result<()> {
    let probe = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::DGRAM, None)?;
    probe.set_nonblocking(true)?;
    match probe.connect(&socket2::SockAddr::unix(path)?) {
        Err(e) if e.raw_os_error() == Some(libc::EPROTOTYPE) => Ok(()),
        result => result,
    }
}

#[cfg(unix)]
fn socket_now() -> std::time::Instant {
    #[cfg(test)]
    if let Ok(now) = ownership_tests::CLOCK.try_with(ownership_tests::Clock::now) {
        return now;
    }
    std::time::Instant::now()
}

#[cfg(unix)]
fn socket_wait(delay: std::time::Duration) {
    #[cfg(test)]
    if ownership_tests::CLOCK
        .try_with(|clock| clock.wait(delay))
        .is_ok()
    {
        return;
    }
    std::thread::sleep(delay);
}

/// Connect within one deadline, including temporary listen-backlog saturation.
/// No request bytes are sent until an actual connection has been established.
#[cfg(unix)]
pub fn connect_client(
    path: &Path,
    timeout: std::time::Duration,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::io::ErrorKind;
    use std::time::Duration;
    let deadline = socket_now()
        .checked_add(timeout)
        .ok_or_else(|| invalid("invalid connect timeout"))?;
    let address = socket2::SockAddr::unix(path)?;
    loop {
        connect_remaining(deadline)?;
        validate_client_endpoint(path)?;
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        let connected = match socket.connect(&address) {
            Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {
                wait_for_connect(&socket, deadline)
            }
            result => result,
        };
        match connected {
            Ok(()) => {
                socket.set_nonblocking(false)?;
                return Ok(socket.into());
            }
            Err(e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::Interrupted
                    || (e.kind() == ErrorKind::ConnectionRefused
                        && probe_live_endpoint(path).is_ok()) =>
            {
                // Linux EAGAIN does not initiate a pending AF_UNIX connection:
                // polling that unconnected fd can misleadingly report SO_ERROR=0.
                // Close it and retry, without ever replaying a command. On macOS,
                // retry ECONNREFUSED only when the independent probe proves live.
                drop(socket);
                socket_wait(connect_remaining(deadline)?.min(Duration::from_millis(10)));
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(unix)]
fn connect_remaining(deadline: std::time::Instant) -> std::io::Result<std::time::Duration> {
    deadline
        .checked_duration_since(socket_now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "control socket connect deadline elapsed",
            )
        })
}

#[cfg(unix)]
fn wait_for_connect(socket: &socket2::Socket, deadline: std::time::Instant) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        let timeout = connect_remaining(deadline)?
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut descriptor = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // A single valid descriptor and a bounded millisecond timeout.
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue;
        }
        if let Some(error) = socket.take_error()? {
            return Err(error);
        }
        // Confirm connection completion rather than treating writability alone
        // (including a hung-up/unconnected descriptor) as success.
        socket.peer_addr()?;
        return Ok(());
    }
}

/// Refuse symlinks, non-sockets, and endpoints not restricted to this user.
#[cfg(unix)]
pub fn validate_client_endpoint(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    validate_parent(path)?;
    let m = std::fs::symlink_metadata(path)?;
    if !m.file_type().is_socket() || m.uid() != uid() || m.mode() & 0o077 != 0 {
        return Err(endpoint_error(
            path,
            "endpoint must be an owned, owner-only socket (no symlinks)",
        ));
    }
    Ok(())
}

// Competing starts and host shutdown serialize through START. A retiring
// pool needs only LIVE, which is never held across store setup or replay.
#[cfg(unix)]
static START: Mutex<()> = Mutex::new(());
#[cfg(unix)]
static LIVE: Mutex<Option<Published>> = Mutex::new(None);

#[cfg(unix)]
struct Published {
    owner: std::sync::Weak<crate::stdlib::jobs::Pool>,
    socket: Arc<SocketHandle>,
}

#[cfg(unix)]
enum Reservation {
    Bound(SocketHandle),
    // Keep the listener, its inode and its sidecar lock together even if
    // the previous pool retires before this start commits or rolls back.
    Reused(Arc<SocketHandle>),
}

/// A staged listener. Dropping it does not disturb a still-live owner.
/// Commit only after all workers have been started successfully.
pub struct Startup {
    // Release the reservation before letting another start or shutdown in.
    #[cfg(unix)]
    reservation: Reservation,
    #[cfg(unix)]
    _start: std::sync::MutexGuard<'static, ()>,
}
impl Startup {
    pub(crate) fn commit_pool(self, pool: &std::sync::Arc<crate::stdlib::jobs::Pool>) {
        #[cfg(unix)]
        self.publish(Some(pool));
        #[cfg(not(unix))]
        let _ = pool;
    }

    pub fn commit(self) {
        #[cfg(unix)]
        self.publish(None);
    }

    #[cfg(unix)]
    fn publish(self, pool: Option<&Arc<crate::stdlib::jobs::Pool>>) {
        let socket = match self.reservation {
            Reservation::Bound(handle) => Arc::new(handle),
            // A listener-only recommit never takes ownership from a pool
            // or brings back a listener whose owner has retired.
            Reservation::Reused(_) if pool.is_none() => return,
            Reservation::Reused(socket) => socket,
        };
        let mut live = LIVE.lock().expect("listener mutex poisoned");
        socket.ready.store(true, Ordering::Release);
        *live = Some(Published {
            owner: pool.map(Arc::downgrade).unwrap_or_default(),
            socket,
        });
    }
}

/// Acquire ownership and start listening before any workers run.
pub fn start_control_socket(options: &ControlOptions) -> std::io::Result<Startup> {
    start_unless_stopped(options, || false).map(|s| s.expect("unconditional listener start"))
}

pub(crate) fn start_unless_stopped(
    options: &ControlOptions,
    stopped: impl Fn() -> bool,
) -> std::io::Result<Option<Startup>> {
    #[cfg(not(unix))]
    {
        if options.control_socket.is_some()
            || options.worker_group.is_some()
            || std::env::var_os("NTNT_CONTROL_SOCKET").is_some()
            || std::env::var_os("NTNT_WORKER_GROUP").is_some()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Unix worker control sockets and worker groups are unsupported on Windows",
            ));
        }
        Ok((!stopped()).then_some(Startup {}))
    }
    #[cfg(unix)]
    {
        let context = SOURCE
            .with(|s| s.borrow().clone())
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)?;
        let base = resolve(&context, options)?;
        let Some(start) = crate::stdlib::jobs::lock_for_start(&START, &stopped)
            .map_err(|_| endpoint_error(&base, "startup mutex poisoned"))?
        else {
            return Ok(None);
        };
        let Some(live) = crate::stdlib::jobs::lock_for_start(&LIVE, &stopped)
            .map_err(|_| endpoint_error(&base, "listener mutex poisoned"))?
        else {
            return Ok(None);
        };
        if let Some(current) = live.as_ref() {
            let h = &current.socket;
            if h.endpoint == base && h.owns_path() && !h.thread.as_ref().unwrap().is_finished() {
                return Ok(Some(Startup {
                    reservation: Reservation::Reused(h.clone()),
                    _start: start,
                }));
            }
        }
        drop(live);
        let slots = if explicit_path(options) {
            1
        } else {
            MAX_GROUP_INSTANCES
        };
        let mut last = None;
        for slot in 0..slots {
            if stopped() {
                return Ok(None);
            }
            let path = instance_path(&base, slot);
            if std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).len() > 103 {
                return Err(endpoint_error(
                    &path,
                    "Unix socket path must be at most 103 bytes and contain no NUL",
                ));
            }
            match SocketHandle::bind(&path) {
                Ok(mut new) => {
                    new.endpoint = base.clone();
                    return Ok(Some(Startup {
                        reservation: Reservation::Bound(new),
                        _start: start,
                    }));
                }
                // Another live process owns this slot: try the next one.
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && slots > 1 => {
                    last = Some(endpoint_error(&path, e))
                }
                Err(e) => return Err(endpoint_error(&path, e)),
            }
        }
        Err(last.unwrap_or_else(|| endpoint_error(&base, "no free worker group slot")))
    }
}

/// Stop accepting, join the listener, remove only its inode, then release the lock.
pub fn stop_control_socket() {
    #[cfg(unix)]
    stop_listener(None);
}

/// A blocking worker owns only its publication, unlike host shutdown.
pub(crate) fn stop_pool_socket(pool: &std::sync::Arc<crate::stdlib::jobs::Pool>) {
    #[cfg(unix)]
    stop_listener(Some(pool));
    #[cfg(not(unix))]
    let _ = pool;
}

#[cfg(unix)]
fn stop_listener(pool: Option<&Arc<crate::stdlib::jobs::Pool>>) {
    // Only global shutdown waits for an uncommitted reservation. Even a
    // poisoned lock still excludes other callers. Use it only for teardown:
    // panicking here would skip shutdown of the remaining runtimes.
    let start = pool.is_none().then(|| START.lock());
    let live = LIVE.lock();
    let poisoned = live.is_err() || start.as_ref().is_some_and(Result::is_err);
    let mut guard = live.unwrap_or_else(std::sync::PoisonError::into_inner);
    if pool.is_none_or(|owner| {
        guard
            .as_ref()
            .is_some_and(|handle| handle.owner.ptr_eq(&Arc::downgrade(owner)))
    }) {
        *guard = None;
    }
    drop(guard);
    drop(start);
    if poisoned {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "[ntnt] worker control lock poisoned during shutdown"
        );
    }
}

#[cfg(unix)]
struct SocketHandle {
    ready: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    path: PathBuf,
    /// Resolved group endpoint (slot 0); equals `path` for explicit sockets.
    endpoint: PathBuf,
    identity: (u64, u64),
    thread: Option<std::thread::JoinHandle<()>>,
    // Never unlink the sidecar: its stable inode is the cross-process lock identity.
    _lock: std::fs::File,
}

#[cfg(unix)]
impl SocketHandle {
    fn owns_path(&self) -> bool {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        std::fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && (m.dev(), m.ino()) == self.identity)
    }
    fn bind(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
        use std::os::unix::net::UnixListener;
        validate_parent(path)?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&lock_path)
            .map_err(|e| endpoint_error(Path::new(&lock_path), e))?;
        let m = lock.metadata()?;
        if !m.is_file() || m.uid() != uid() || m.mode() & 0o777 != 0o600 || m.nlink() != 1 {
            return Err(invalid(format!(
                "unsafe lock file {} (requires owned regular file, 0600, one link)",
                Path::new(&lock_path).display()
            )));
        }
        lock.try_lock().map_err(|e| {
            let kind = match e {
                std::fs::TryLockError::WouldBlock => std::io::ErrorKind::AddrInUse,
                std::fs::TryLockError::Error(_) => std::io::ErrorKind::Other,
            };
            std::io::Error::new(
                kind,
                format!(
                    "cannot acquire ownership lock {}: {e}",
                    Path::new(&lock_path).display()
                ),
            )
        })?;
        match std::fs::symlink_metadata(path) {
            Ok(m) => {
                if !m.file_type().is_socket() || m.uid() != uid() || m.mode() & 0o077 != 0 {
                    return Err(invalid(
                        "existing endpoint is not an owned, owner-only socket",
                    ));
                }
                match probe_live_endpoint(path) {
                    Err(e) if e.raw_os_error() == Some(libc::ECONNREFUSED) => (),
                    Ok(()) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::AddrInUse,
                            "existing endpoint is live",
                        ))
                    }
                    Err(e) => {
                        return Err(std::io::Error::other(format!(
                            "existing endpoint is live or ambiguous: {e}"
                        )))
                    }
                }
                let current = std::fs::symlink_metadata(path)?;
                if (current.dev(), current.ino()) != (m.dev(), m.ino()) {
                    return Err(invalid("endpoint changed during stale probe"));
                }
                std::fs::remove_file(path)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        let m = std::fs::symlink_metadata(path)?;
        let mut handle = Self {
            ready: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
            path: path.to_path_buf(),
            endpoint: path.to_path_buf(),
            identity: (m.dev(), m.ino()),
            thread: None,
            _lock: lock,
        };
        let setup = (|| {
            if !handle.owns_path() {
                return Err(invalid("endpoint replaced during bind"));
            }
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)
        })();
        if let Err(e) = setup {
            // Close the actual listener before the handle cleans up/releases its lock.
            drop(listener);
            return Err(e);
        }
        let cancel = handle.cancel.clone();
        let ready = handle.ready.clone();
        handle.thread = Some(
            std::thread::Builder::new()
                .name("ntnt-control-socket".into())
                .spawn(move || run_accept_loop(listener, cancel, ready))?,
        );
        Ok(handle)
    }
}
#[cfg(unix)]
impl Drop for SocketHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            #[cfg(test)]
            if let Some(check) = BEFORE_JOIN.take() {
                check();
            }
            let _ = thread.join();
        }
        if self.owns_path() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn run_accept_loop(
    listener: std::os::unix::net::UnixListener,
    cancel: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
) {
    while !cancel.load(Ordering::Acquire) {
        if !ready.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => handle_connection(stream, &cancel),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(25))
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
            Err(e) => {
                eprintln!("[ntnt] control socket accept: {e}");
                break;
            }
        }
    }
}

#[cfg(unix)]
fn handle_connection(mut stream: std::os::unix::net::UnixStream, cancel: &AtomicBool) {
    use std::io::{Read, Write};
    use std::time::Duration;
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    let deadline = socket_now() + Duration::from_secs(5);
    let mut line = Vec::new();
    let mut buf = [0; 1024];
    while line.len() < 65_536 && !line.contains(&b'\n') {
        if cancel.load(Ordering::Acquire) || socket_now() >= deadline {
            return;
        }
        let count = buf.len().min(65_536 - line.len());
        match stream.read(&mut buf[..count]) {
            Ok(0) => break,
            Ok(n) => line.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                socket_wait(Duration::from_millis(10))
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
            Err(_) => return,
        }
    }
    if line.is_empty() || cancel.load(Ordering::Acquire) {
        return;
    }
    let response = if let Some(end) = line.iter().position(|b| *b == b'\n') {
        match std::str::from_utf8(&line[..end]) {
            Ok(line) => dispatch_command(line.trim()),
            Err(_) => return,
        }
    } else if line.len() == 65_536 {
        serde_json::json!({"error": "request too large (max 64KB)"}).to_string()
    } else {
        match std::str::from_utf8(&line) {
            Ok(line) => dispatch_command(line.trim()),
            Err(_) => return,
        }
    };
    let response = format!("{response}\n");
    let mut remaining = response.as_bytes();
    while !remaining.is_empty() && !cancel.load(Ordering::Acquire) && socket_now() < deadline {
        match stream.write(remaining) {
            Ok(0) => break,
            Ok(n) => remaining = &remaining[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                socket_wait(Duration::from_millis(10))
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
            Err(_) => break,
        }
    }
}

// ── Command dispatch ──────────────────────────────────────────────────────────

fn dispatch_command(line: &str) -> String {
    let cmd: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return serde_json::json!({ "error": format!("invalid JSON: {}", e) }).to_string();
        }
    };

    match cmd.get("cmd").and_then(|v| v.as_str()) {
        Some("status") if cmd.get("workers_only").and_then(|v| v.as_bool()) == Some(true) => {
            let stats = crate::stdlib::jobs::worker_process_stats();
            let mut response = crate::stdlib::json::intent_value_to_json(
                &crate::interpreter::Value::Map(stats),
            );
            response["pid"] = std::process::id().into();
            response["sampled_at_unix_ms"] = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
                .into();
            response.to_string()
        }
        Some("status") => cmd_status(),
        Some("scale") => {
            let band = match cmd.get("band").and_then(|v| v.as_str()) {
                Some(b) => b.to_string(),
                None => return serde_json::json!({ "error": "missing 'band' field" }).to_string(),
            };
            let count = match cmd.get("count").and_then(|v| v.as_u64()) {
                Some(c) if c >= 1 && c <= usize::MAX as u64 => c as usize,
                Some(c) if c > usize::MAX as u64 => {
                    return serde_json::json!({ "error": format!("count {} exceeds maximum ({})", c, usize::MAX) }).to_string()
                }
                Some(_) => return serde_json::json!({ "error": "count must be >= 1" }).to_string(),
                None => {
                    return serde_json::json!({ "error": "missing or invalid 'count' field" })
                        .to_string()
                }
            };
            cmd_scale(&band, count)
        }
        Some("pause") => match get_queue(&cmd) {
            Ok(q) => cmd_queue_paused(&q, true),
            Err(e) => e,
        },
        Some("resume") => match get_queue(&cmd) {
            Ok(q) => cmd_queue_paused(&q, false),
            Err(e) => e,
        },
        Some("batches") => {
            let status = cmd.get("status").and_then(|v| v.as_str());
            let limit = cmd
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .min(10_000) as usize;
            cmd_batches(status, limit)
        }
        Some("batch_status") => match cmd.get("batch_id").and_then(|v| v.as_str()) {
            Some(bid) => cmd_batch_status(bid),
            None => serde_json::json!({ "error": "missing 'batch_id' field" }).to_string(),
        },
        _ => serde_json::json!({ "error": "unknown command; expected 'status', 'scale', 'pause', 'resume', 'batches', or 'batch_status'" })
            .to_string(),
    }
}

fn cmd_status() -> String {
    match crate::stdlib::jobs::worker_status_impl() {
        Ok(value) => {
            let json = crate::stdlib::json::intent_value_to_json(&value);
            serde_json::to_string(&json)
                .unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.to_string())
        }
        Err(e) => serde_json::json!({ "error": e.to_string() }).to_string(),
    }
}

fn cmd_scale(band: &str, count: usize) -> String {
    match crate::stdlib::jobs::scale_workers_impl(band, count) {
        Ok(_) => serde_json::json!({ "ok": true, "band": band, "count": count }).to_string(),
        Err(e) => serde_json::json!({ "error": e.to_string() }).to_string(),
    }
}

fn get_queue(cmd: &serde_json::Value) -> Result<String, String> {
    cmd.get("queue")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| serde_json::json!({ "error": "missing 'queue' field" }).to_string())
}

fn cmd_batches(status: Option<&str>, limit: usize) -> String {
    match crate::stdlib::jobs::list_batches_impl(status, limit) {
        Ok(value) => {
            let json = crate::stdlib::json::intent_value_to_json(&value);
            serde_json::to_string(&json)
                .unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.to_string())
        }
        Err(e) => serde_json::json!({ "error": e.to_string() }).to_string(),
    }
}

fn cmd_batch_status(batch_id: &str) -> String {
    match crate::stdlib::jobs::batch_status_impl(batch_id) {
        Ok(value) => {
            let json = crate::stdlib::json::intent_value_to_json(&value);
            serde_json::to_string(&json)
                .unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.to_string())
        }
        Err(e) => serde_json::json!({ "error": e.to_string() }).to_string(),
    }
}

fn cmd_queue_paused(queue: &str, paused: bool) -> String {
    let result = if paused {
        crate::stdlib::jobs::pause_queue_impl(queue)
    } else {
        crate::stdlib::jobs::resume_queue_impl(queue)
    };
    match result {
        Ok(_) => serde_json::json!({ "ok": true, "queue": queue, "paused": paused }).to_string(),
        Err(e) => serde_json::json!({ "error": e.to_string() }).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dispatch_invalid_json() {
        let resp = dispatch_command("not json");
        assert!(resp.contains("invalid JSON"));
    }

    #[test]
    fn worker_only_status_excludes_store_fields_at_the_source() {
        let reply = dispatch_command(r#"{"cmd":"status","workers_only":true}"#);
        let status: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(status["pid"], std::process::id());
        assert!(status["bands"].is_array());
        assert!(status.get("pending").is_none());
        assert!(status.get("paused_queues").is_none());
    }

    #[test]
    fn test_dispatch_unknown_command() {
        let resp = dispatch_command(r#"{"cmd":"reboot"}"#);
        assert!(resp.contains("unknown command"));
    }

    #[test]
    fn test_dispatch_pause_missing_queue() {
        let resp = dispatch_command(r#"{"cmd":"pause"}"#);
        assert!(resp.contains("missing 'queue'"));
    }

    #[test]
    fn test_dispatch_resume_missing_queue() {
        let resp = dispatch_command(r#"{"cmd":"resume"}"#);
        assert!(resp.contains("missing 'queue'"));
    }

    #[test]
    fn test_dispatch_scale_missing_band() {
        let resp = dispatch_command(r#"{"cmd":"scale","count":4}"#);
        assert!(resp.contains("missing 'band'"));
    }

    #[test]
    fn test_dispatch_scale_missing_count() {
        let resp = dispatch_command(r#"{"cmd":"scale","band":"low"}"#);
        assert!(resp.contains("missing or invalid 'count'"));
    }

    #[test]
    fn test_dispatch_scale_zero_count() {
        let resp = dispatch_command(r#"{"cmd":"scale","band":"low","count":0}"#);
        assert!(resp.contains("count must be >= 1"));
    }

    #[test]
    fn test_dispatch_no_cmd_field() {
        let resp = dispatch_command(r#"{"band":"low"}"#);
        assert!(resp.contains("unknown command"));
    }
}

#[cfg(all(test, unix))]
#[path = "../tests/support/control_backlog.rs"]
mod control_backlog;

#[cfg(all(test, unix))]
mod ownership_tests {
    use super::*;
    use crate::system_fixture::HANG_GUARD;
    use std::cell::Cell;
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    tokio::task_local! {
        pub(super) static CLOCK: Clock;
    }

    // Each wait follows an actual refusal or WouldBlock. Release the peer
    // synchronously at the last wait, without racing another thread.
    pub(super) struct Clock {
        now: Cell<Instant>,
        guard: Instant,
        waits: Cell<&'static [u64]>,
        release: Cell<Option<Box<dyn FnOnce()>>>,
    }

    impl Clock {
        pub(super) fn now(&self) -> Instant {
            assert!(
                Instant::now() < self.guard,
                "stalled control socket fixture"
            );
            self.now.get()
        }

        pub(super) fn wait(&self, delay: Duration) {
            let (ms, rest) = self
                .waits
                .get()
                .split_first()
                .expect("unexpected socket wait");
            assert_eq!(delay, Duration::from_millis(*ms));
            self.now.set(self.now.get() + delay);
            self.waits.set(rest);
            if rest.is_empty() {
                self.release.take().unwrap()();
            }
        }
    }

    fn with_waits<T>(
        waits: &'static [u64],
        release: impl FnOnce() + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        let clock = Clock {
            now: Cell::new(Instant::now()),
            guard: Instant::now() + HANG_GUARD,
            waits: Cell::new(waits),
            release: Cell::new(Some(Box::new(release))),
        };
        CLOCK.sync_scope(clock, || {
            let result = run();
            CLOCK.with(|c| assert!(c.waits.get().is_empty(), "missing socket wait"));
            result
        })
    }

    fn directory() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    #[test]
    fn client_deadline_and_stale_failure_are_distinct() {
        let d = directory();
        let path = d.path().join("pending.sock");
        let socket =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        socket
            .bind(&socket2::SockAddr::unix(&path).unwrap())
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Bound but not listening: the independent probe proves this is a live endpoint.
        let connect = || {
            connect_client(&path, Duration::from_millis(25))
                .unwrap_err()
                .kind()
        };
        assert_eq!(
            with_waits(&[10, 10, 5], || {}, connect),
            ErrorKind::TimedOut
        );
        drop(socket);
        assert_eq!(
            with_waits(&[], || {}, connect),
            ErrorKind::ConnectionRefused
        );
    }

    #[test]
    fn client_waits_for_live_listener_backlog_to_clear() {
        for budget in [21, 20] {
            let d = directory();
            let path = d.path().join("busy.sock");
            let (listener, pending) = control_backlog::fill(&path);
            let drain = listener.try_clone().unwrap();
            let result = with_waits(
                &[10, 10],
                move || {
                    // No real client can be in the queue yet. Drain only the fillers.
                    for _peer in &pending {
                        drain.accept().unwrap();
                    }
                },
                || connect_client(&path, Duration::from_millis(budget)),
            );
            if budget == 20 {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
                assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            } else {
                let mut client = result.unwrap();
                let (mut server, _) = listener.accept().unwrap();
                server.set_nonblocking(false).unwrap();
                server.set_read_timeout(Some(HANG_GUARD)).unwrap();
                client.set_write_timeout(Some(HANG_GUARD)).unwrap();
                client.write_all(b"status").unwrap();
                let mut request = [0; 6];
                server.read_exact(&mut request).unwrap();
                assert_eq!(&request, b"status");
            }
        }
    }

    #[test]
    fn cancellation_stops_a_partial_request_without_waiting_for_the_deadline() {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANG_GUARD)).unwrap();
        client.set_write_timeout(Some(HANG_GUARD)).unwrap();
        client.write_all(b"{").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        with_waits(
            &[10],
            move || stop.store(true, Ordering::Release),
            || {
                handle_connection(server, &cancel);
            },
        );
        // Still holding the write side open: only cancellation can end this read.
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn bound_socket_before_listen_is_not_stale() {
        let d = directory();
        let path = d.path().join("binding.sock");
        let socket =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        socket
            .bind(&socket2::SockAddr::unix(&path).unwrap())
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert!(
            SocketHandle::bind(&path).is_err(),
            "a bound socket is live even before listen"
        );
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
    }

    #[test]
    fn failed_reconfiguration_and_uncommitted_start_preserve_listener() {
        let d = directory();
        let path = d.path().join("first.sock");
        let options = ControlOptions {
            control_socket: Some(path.clone()),
            worker_group: None,
        };
        start_control_socket(&options).unwrap().commit();
        let inode = std::fs::metadata(&path).unwrap().ino();
        start_control_socket(&options).unwrap().commit();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        let other = d.path().join("other.sock");
        let options = ControlOptions {
            control_socket: Some(other.clone()),
            worker_group: None,
        };
        std::fs::write(&other, "preserve").unwrap();
        assert!(start_control_socket(&options).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        std::fs::remove_file(&other).unwrap();
        drop(start_control_socket(&options).unwrap());
        assert!(!other.exists());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        stop_control_socket();
        assert!(!path.exists());
    }
    #[test]
    fn private_runtime_paths_reject_symlinks_files_and_unsafe_modes() {
        let d = directory();
        let path = d.path().join("runtime");
        std::fs::write(&path, "untouched").unwrap();
        assert!(private_directory(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "untouched");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(d.path(), &path).unwrap();
        assert!(private_directory(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(private_directory(&path).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o777);
    }
    #[test]
    fn canonical_source_identity_uses_nearest_manifest() {
        let d = directory();
        let nested = d.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let source = nested.join("worker.tnt");
        std::fs::write(&source, "").unwrap();
        assert_eq!(
            project_identity(&source).unwrap(),
            nested.canonicalize().unwrap()
        );
        std::fs::write(d.path().join("ntnt.toml"), "").unwrap();
        assert_eq!(
            project_identity(&source).unwrap(),
            d.path().canonicalize().unwrap()
        );
        std::fs::write(nested.join("ntnt.toml"), "").unwrap();
        assert_eq!(
            project_identity(&source).unwrap(),
            nested.canonicalize().unwrap()
        );
    }
    #[test]
    fn group_slots_are_numbered_and_discovered_in_order() {
        let d = directory();
        // Canonical: resolve() canonicalizes, and macOS temp dirs are symlinked.
        let dir = d.path().canonicalize().unwrap();
        let base = dir.join("abc.sock");
        assert_eq!(instance_path(&base, 0), base);
        assert_eq!(instance_path(&base, 12), dir.join("abc.12.sock"));
        let explicit = ControlOptions {
            control_socket: Some(base.clone()),
            worker_group: None,
        };
        // Explicit sockets never fan out, even if numbered files exist.
        std::fs::write(dir.join("abc.1.sock"), "").unwrap();
        assert_eq!(
            resolve_instances(&dir, &explicit).unwrap(),
            vec![base.clone()]
        );
        let first = SocketHandle::bind(&base).unwrap();
        // A live slot reports AddrInUse so startup moves to the next slot.
        assert_eq!(
            SocketHandle::bind(&base).err().unwrap().kind(),
            std::io::ErrorKind::AddrInUse
        );
        drop(first);
    }
    #[test]
    fn hard_linked_lock_is_rejected() {
        let d = directory();
        let path = d.path().join("socket");
        let lock = d.path().join("socket.lock");
        std::fs::write(&lock, "preserve").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::hard_link(&lock, d.path().join("alias")).unwrap();
        assert!(SocketHandle::bind(&path).is_err());
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "preserve");
    }
}
