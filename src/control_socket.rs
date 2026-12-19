//! Owner-locked Unix worker control endpoints. See docs/worker-control.md.
//! Protocol: one newline-delimited JSON request and response per connection.

use crate::stdlib::jobs::{PoolId, ScaleOrigin};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// Explicit options take precedence over NTNT_CONTROL_SOCKET / NTNT_WORKER_GROUP.
#[derive(Clone, Debug, Default)]
pub struct ControlOptions {
    pub control_socket: Option<PathBuf>,
    pub worker_group: Option<String>,
}

thread_local! {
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

// Shutdown must be able to retire both listeners even if the caller is still
// running application setup. Only the reservation travels with that caller.
#[derive(Default)]
struct Listeners {
    pending: Option<Arc<AtomicBool>>,
    #[cfg(unix)]
    active: Option<SocketHandle>,
    #[cfg(unix)]
    staged: Option<SocketHandle>,
    #[cfg(unix)]
    restage_error: Option<std::io::Error>,
}

static SOCKET_HANDLE: LazyLock<Mutex<Listeners>> =
    LazyLock::new(|| Mutex::new(Listeners::default()));
static AVAILABLE: std::sync::Condvar = std::sync::Condvar::new();
static SHUTDOWN_EPOCH: AtomicUsize = AtomicUsize::new(0);

/// Dropping a reservation rolls back only its own staged listener.
pub struct Startup {
    stopped: Arc<AtomicBool>,
}

impl Startup {
    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn owns(&self, listeners: &Listeners) -> bool {
        listeners
            .pending
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &self.stopped))
    }

    // Take before the pool locks. Never hold it across source evaluation.
    pub(crate) fn publication(&self) -> std::io::Result<Publication<'_>> {
        let listeners = SOCKET_HANDLE
            .lock()
            .map_err(|_| std::io::Error::other("listener mutex poisoned"))?;
        if !self.owns(&listeners) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "job worker startup cancelled",
            ));
        }
        #[cfg(unix)]
        if let Some(error) = &listeners.restage_error {
            return Err(std::io::Error::other(format!(
                "cannot restage worker control endpoint: {error}"
            )));
        }
        #[cfg(unix)]
        if !listeners
            .staged
            .as_ref()
            .or(listeners.active.as_ref())
            .is_some_and(SocketHandle::live)
        {
            return Err(std::io::Error::other(
                "worker control endpoint changed during startup",
            ));
        }
        Ok(Publication(listeners))
    }

    /// Publish a listener or report the reason it could not be published.
    /// Shutdown that invalidates this reservation returns `Interrupted`.
    pub fn try_commit(self) -> std::io::Result<()> {
        self.publication()?
            .commit(crate::stdlib::jobs::current_pool(), || {})
    }

    /// Compatibility entry point. Hosts that require a live endpoint must
    /// use `try_commit` to distinguish interruption from successful publication.
    pub fn commit(self) {
        if let Err(error) = self.try_commit() {
            eprintln!("[ntnt] cannot publish worker control endpoint: {error}");
        }
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        let mut listeners = SOCKET_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
        if self.owns(&listeners) {
            listeners.pending = None;
            AVAILABLE.notify_all();
            #[cfg(unix)]
            drop(listeners.staged.take());
        }
    }
}

pub(crate) struct Publication<'a>(std::sync::MutexGuard<'a, Listeners>);

impl Publication<'_> {
    // Keep acceptance closed from final validation through old endpoint
    // revocation, the map switch and worker activation. The accept loop
    // releases this mutex before reading commands or acquiring pool locks.
    pub(crate) fn commit(mut self, pool: PoolId, publish: impl FnOnce()) -> std::io::Result<()> {
        #[cfg(not(unix))]
        drop(pool);
        #[cfg(unix)]
        {
            let target = self
                .0
                .staged
                .as_ref()
                .or(self.0.active.as_ref())
                .ok_or_else(|| std::io::Error::other("missing worker control endpoint"))?;
            let acceptor = target.acceptor.clone();
            let mut state = acceptor.lock().expect("acceptor lock");
            if !target.live() {
                return Err(std::io::Error::other(
                    "worker control endpoint changed during startup",
                ));
            }
            let listener = state.as_mut().expect("owned listener");
            if let Some(new) = self.0.staged.take() {
                self.0.active = Some(new);
            }
            publish();
            listener.pool = Some(pool);
        }
        #[cfg(not(unix))]
        publish();
        self.0.pending = None;
        AVAILABLE.notify_all();
        Ok(())
    }
}

/// Take the same lifecycle guard as publication *before* cancelling the
/// owned workers. A pending publisher cannot inherit a retired accept queue.
pub(crate) fn retire_pool(cancel_workers: impl FnOnce() -> bool) {
    let mut listeners = SOCKET_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if cancel_workers() {
        listeners.retire_active();
    }
}

impl Listeners {
    fn retire_active(&mut self) {
        #[cfg(unix)]
        if let Some(active) = self.active.take() {
            if self.pending.is_some() && self.staged.is_none() {
                // Keep the owner lock, not the connections or backlog.
                match active.restage() {
                    Ok(next) => self.staged = Some(next),
                    Err(error) => self.restage_error = Some(error),
                }
            }
        }
    }
}

// Concurrent starts used to serialize behind the listener lock. Preserve that
// order without making shutdown wait too, or restarting a pre-stop waiter.
fn await_turn(
    epoch: usize,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<std::sync::MutexGuard<'static, Listeners>> {
    let mut listeners = SOCKET_HANDLE
        .lock()
        .map_err(|_| std::io::Error::other("listener mutex poisoned"))?;
    loop {
        if SHUTDOWN_EPOCH.load(Ordering::Acquire) != epoch || cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "job worker startup cancelled",
            ));
        }
        if listeners.pending.is_none() {
            return Ok(listeners);
        }
        (listeners, _) = AVAILABLE
            .wait_timeout(listeners, std::time::Duration::from_millis(50))
            .map_err(|_| std::io::Error::other("listener mutex poisoned"))?;
    }
}

/// Acquire ownership and start listening before any workers run.
pub fn start_control_socket(options: &ControlOptions) -> std::io::Result<Startup> {
    reserve(options, &AtomicBool::new(false))
}

pub(crate) fn reserve(options: &ControlOptions, shutdown: &AtomicBool) -> std::io::Result<Startup> {
    #[cfg(not(unix))]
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
    // Include time spent waiting for the first lock, not just the condvar.
    let epoch = SHUTDOWN_EPOCH.load(Ordering::Acquire);
    let mut listeners = await_turn(epoch, || {
        shutdown.load(Ordering::Acquire) || crate::stdlib::concurrent::is_current_task_cancelled()
    })?;
    #[cfg(unix)]
    {
        let context = SOURCE
            .with(|s| s.borrow().clone())
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)?;
        let base = resolve(&context, options)?;
        listeners.restage_error = None;
        if !listeners
            .active
            .as_ref()
            .is_some_and(|h| h.endpoint == base && h.live())
        {
            listeners.staged = Some(bind_listener(base, options)?);
        }
    }
    let stopped = Arc::new(AtomicBool::new(false));
    listeners.pending = Some(stopped.clone());
    Ok(Startup { stopped })
}

#[cfg(unix)]
fn bind_listener(base: PathBuf, options: &ControlOptions) -> std::io::Result<SocketHandle> {
    let slots = if explicit_path(options) {
        1
    } else {
        MAX_GROUP_INSTANCES
    };
    let mut last = None;
    for slot in 0..slots {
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
                return Ok(new);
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

/// Invalidate any pending publication, then retire only the endpoints we own.
pub fn stop_control_socket() {
    let mut listeners = SOCKET_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    SHUTDOWN_EPOCH.fetch_add(1, Ordering::Release);
    if let Some(stopped) = listeners.pending.take() {
        stopped.store(true, Ordering::Release);
        AVAILABLE.notify_all();
    }
    #[cfg(unix)]
    {
        drop(listeners.staged.take());
        drop(listeners.active.take());
    }
}

#[cfg(unix)]
struct Acceptor {
    listener: UnixListener,
    pool: Option<PoolId>,
    serving: Option<Arc<UnixStream>>,
}

#[cfg(unix)]
struct SocketHandle {
    acceptor: Arc<Mutex<Option<Acceptor>>>,
    cancel: Arc<AtomicBool>,
    path: PathBuf,
    /// Resolved group endpoint (slot 0); equals `path` for explicit sockets.
    endpoint: PathBuf,
    identity: (u64, u64),
    thread: Option<std::thread::JoinHandle<()>>,
    // Never unlink the sidecar: its stable inode is the cross-process lock identity.
    owner: Arc<std::fs::File>,
}

#[cfg(unix)]
impl SocketHandle {
    fn live(&self) -> bool {
        !self.cancel.load(Ordering::Acquire)
            && self.owns_path()
            && self
                .thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
    }

    fn owns_path(&self) -> bool {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        std::fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && (m.dev(), m.ino()) == self.identity)
    }
    fn bind(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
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
        Self::bind_owned(path, Arc::new(lock))
    }

    fn restage(self) -> std::io::Result<Self> {
        let lock = self.owner.clone();
        let path = self.path.clone();
        let endpoint = self.endpoint.clone();
        drop(self);
        validate_parent(&path)?;
        let mut new = Self::bind_owned(&path, lock)?;
        new.endpoint = endpoint;
        Ok(new)
    }

    fn bind_owned(path: &Path, owner: Arc<std::fs::File>) -> std::io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let listener = UnixListener::bind(path)?;
        let m = std::fs::symlink_metadata(path)?;
        let mut handle = Self {
            acceptor: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
            path: path.to_path_buf(),
            endpoint: path.to_path_buf(),
            identity: (m.dev(), m.ino()),
            thread: None,
            owner,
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
        let acceptor = handle.acceptor.clone();
        *acceptor.lock().expect("new acceptor") = Some(Acceptor {
            listener,
            pool: None,
            serving: None,
        });
        handle.thread = Some(
            std::thread::Builder::new()
                .name("ntnt-control-socket".into())
                .spawn(move || run_accept_loop(acceptor, cancel))?,
        );
        Ok(handle)
    }
}
#[cfg(unix)]
impl Drop for SocketHandle {
    fn drop(&mut self) {
        crate::stdlib::jobs::revoke_scale_origin(&self.cancel);
        // Closing the listener drops its kernel accept queue. The dispatch
        // thread does not own the endpoint or lock and may still be in I/O.
        if let Some(acceptor) = self.acceptor.lock().expect("acceptor lock").take() {
            if let Some(stream) = &acceptor.serving {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        if self.owns_path() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
struct AcceptGuard<'a>(&'a Arc<AtomicBool>);

#[cfg(unix)]
impl Drop for AcceptGuard<'_> {
    fn drop(&mut self) {
        // Normal teardown has already detached this endpoint. A terminal
        // accept failure (or unwind) must not strand an unserviced listener
        // and its sidecar lock. Never retire a successor at the same path.
        self.0.store(true, Ordering::Release);
        let mut listeners = SOCKET_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
        if listeners
            .active
            .as_ref()
            .is_some_and(|h| Arc::ptr_eq(&h.cancel, self.0))
        {
            listeners.retire_active();
        }
    }
}

#[cfg(unix)]
fn retry_accept(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset, WouldBlock};
    matches!(
        error.kind(),
        WouldBlock | ConnectionAborted | ConnectionReset
    ) || matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

#[cfg(unix)]
fn run_accept_loop(acceptor: Arc<Mutex<Option<Acceptor>>>, cancel: Arc<AtomicBool>) {
    let _guard = AcceptGuard(&cancel);
    while !cancel.load(Ordering::Acquire) {
        let request = {
            let mut state = acceptor.lock().expect("acceptor lock");
            let Some(state) = state.as_mut() else { return };
            state.serving = None;
            // Accept and tag together, with no storage operation under this lock.
            state.pool.clone().map(|pool| {
                let accepted = state.listener.accept();
                // Record terminal failure under the same short lock used by
                // publish, before cleanup waits for the lifecycle guard.
                if let Err(error) = &accepted {
                    if error.kind() != std::io::ErrorKind::Interrupted && !retry_accept(error) {
                        cancel.store(true, Ordering::Release);
                    }
                }
                accepted.map(|(stream, _)| {
                    let stream = Arc::new(stream);
                    state.serving = Some(stream.clone());
                    (stream, pool)
                })
            })
        };
        let Some(request) = request else {
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        };
        match request {
            Ok((stream, pool)) => handle_connection(&stream, &cancel, pool),
            Err(e) if retry_accept(&e) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
            Err(e) => {
                eprintln!("[ntnt] control socket accept: {e}");
                break;
            }
        }
    }
}

#[cfg(unix)]
fn queue_writer_owner(cancel: &AtomicBool) -> Option<Arc<std::fs::File>> {
    let listeners = SOCKET_HANDLE.lock().ok()?;
    let active = listeners.active.as_ref()?;
    (std::ptr::eq(active.cancel.as_ref(), cancel) && !cancel.load(Ordering::Acquire))
        .then(|| active.owner.clone())
}

#[cfg(unix)]
fn handle_connection(mut stream: &UnixStream, cancel: &AtomicBool, pool: PoolId) {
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
    let end = line.iter().position(|b| *b == b'\n');
    let response = if end.is_none() && line.len() == 65_536 {
        serde_json::json!({"error": "request too large (max 64KB)"}).to_string()
    } else {
        let Ok(line) = std::str::from_utf8(&line[..end.unwrap_or(line.len())]) else {
            return;
        };
        match parse_command(line.trim()) {
            Ok(command) => {
                let name = command.get("cmd").and_then(|v| v.as_str());
                let _slot = if workers_only(&command) || name == Some("scale") {
                    None
                } else {
                    let Some(slot) = acquire_dispatch(cancel, deadline) else {
                        return;
                    };
                    Some(slot)
                };
                // An issued queue writer may still be waiting for the local
                // store handle. Keep the cross-process lock through dispatch,
                // not the listener or a lifecycle mutex. A same-process
                // restage shares this owner and serializes via STORE_DISPATCH.
                let _writer = if matches!(name, Some("pause" | "resume")) {
                    let Some(lock) = queue_writer_owner(cancel) else {
                        return;
                    };
                    Some(lock)
                } else {
                    None
                };
                dispatch(
                    &command,
                    Some(ScaleOrigin {
                        pool: &pool,
                        cancel,
                    }),
                )
            }
            Err(error) => error,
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

// One control operation may remain in the store after its endpoint closes.
// Use the existing request deadline while waiting for that slot; do not change
// the store's command policy or let each rebind strand another blocked read.
#[cfg(unix)]
static STORE_DISPATCH: Mutex<()> = Mutex::new(());

#[cfg(unix)]
fn acquire_dispatch(
    cancel: &AtomicBool,
    deadline: std::time::Instant,
) -> Option<std::sync::MutexGuard<'static, ()>> {
    use std::sync::TryLockError;
    use std::time::Duration;
    loop {
        let remaining = deadline.saturating_duration_since(socket_now());
        if cancel.load(Ordering::Acquire) || remaining.is_zero() {
            return None;
        }
        let slot = match STORE_DISPATCH.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                socket_wait(remaining.min(Duration::from_millis(10)));
                continue;
            }
        };
        return (!cancel.load(Ordering::Acquire) && socket_now() < deadline).then_some(slot);
    }
}

#[cfg(test)]
fn dispatch_command(line: &str) -> String {
    match parse_command(line) {
        Ok(command) => dispatch(&command, None),
        Err(error) => error,
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
fn parse_command(line: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(line)
        .map_err(|e| serde_json::json!({ "error": format!("invalid JSON: {}", e) }).to_string())
}

fn workers_only(cmd: &serde_json::Value) -> bool {
    cmd.get("cmd").and_then(|v| v.as_str()) == Some("status")
        && cmd.get("workers_only").and_then(|v| v.as_bool()) == Some(true)
}

#[cfg_attr(not(unix), allow(dead_code))]
fn dispatch(cmd: &serde_json::Value, origin: Option<ScaleOrigin<'_>>) -> String {
    match cmd.get("cmd").and_then(|v| v.as_str()) {
        Some("status") if workers_only(cmd) => {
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
            cmd_scale(&band, count, origin)
        }
        Some("pause") => match get_queue(cmd) {
            Ok(q) => cmd_queue_paused(&q, true),
            Err(e) => e,
        },
        Some("resume") => match get_queue(cmd) {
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

fn cmd_scale(band: &str, count: usize, origin: Option<ScaleOrigin<'_>>) -> String {
    match crate::stdlib::jobs::scale_workers_for_pool(band, count, origin) {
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
                handle_connection(&server, &cancel, None);
                drop(server);
            },
        );
        // Still holding the write side open: only cancellation can end this read.
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn dispatch_slot_does_not_renew_the_request_deadline() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let busy = STORE_DISPATCH.lock().unwrap();
        with_waits(
            &[10, 10, 5],
            move || drop(busy),
            || {
                let deadline = socket_now() + Duration::from_millis(25);
                assert!(acquire_dispatch(&AtomicBool::new(false), deadline).is_none());
                assert!(
                    STORE_DISPATCH.try_lock().is_ok(),
                    "slot was released exactly at expiry"
                );
            },
        );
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

    static LISTENER_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn successor_cannot_accept_during_the_worker_map_switch() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = directory();
        let opts = |name: &str| ControlOptions {
            control_socket: Some(dir.path().join(name)),
            worker_group: None,
        };
        start_control_socket(&opts("a.sock"))
            .unwrap()
            .try_commit()
            .unwrap();
        let next = start_control_socket(&opts("b.sock")).unwrap();
        let (old, target) = {
            let listeners = SOCKET_HANDLE.lock().unwrap();
            (
                listeners.active.as_ref().unwrap().cancel.clone(),
                listeners.staged.as_ref().unwrap().acceptor.clone(),
            )
        };
        let mut fenced = false;
        next.publication()
            .unwrap()
            .commit(None, || {
                fenced = old.load(Ordering::Acquire) && target.try_lock().is_err();
            })
            .unwrap();
        let enabled = target.lock().unwrap().as_ref().unwrap().pool.is_some();
        stop_control_socket();
        assert!(fenced && enabled, "acceptance overlapped the pool switch");
    }

    #[test]
    fn checked_commit_reports_failed_restage_and_preserves_replacement() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = directory();
        let path = dir.path().join("gone.sock");
        let opts = ControlOptions {
            control_socket: Some(path.clone()),
            worker_group: None,
        };
        start_control_socket(&opts).unwrap().try_commit().unwrap();
        let pending = start_control_socket(&opts).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        retire_pool(|| true);
        let error = pending.try_commit().unwrap_err();
        assert!(error.to_string().contains("cannot restage"), "{error}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "replacement");
    }

    #[test]
    fn terminal_listener_is_not_a_publication_target() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = directory();
        let path = dir.path().join("stop.sock");
        let handle = SocketHandle::bind(&path).unwrap();
        let state = handle.acceptor.lock().unwrap();
        let blocked = SOCKET_HANDLE.lock().unwrap();
        handle.cancel.store(true, Ordering::Release);
        let live = handle.live();
        drop(blocked);
        drop(state);
        assert!(
            !live,
            "a stopped thread waiting to clean up was publishable"
        );
    }

    #[test]
    fn temporary_accept_pressure_does_not_retire_the_listener() {
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
        ] {
            assert!(retry_accept(&std::io::Error::from_raw_os_error(code)));
        }
        assert!(!retry_accept(&std::io::Error::from_raw_os_error(
            libc::EINVAL
        )));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_accept_error_releases_owned_endpoint() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let d = directory();
        let path = d.path().join("exit.sock");
        let options = ControlOptions {
            control_socket: Some(path.clone()),
            worker_group: None,
        };
        start_control_socket(&options).unwrap().commit();
        let thread = {
            let mut listeners = SOCKET_HANDLE.lock().unwrap();
            let handle = listeners.active.as_mut().unwrap();
            let mut state = handle.acceptor.lock().unwrap();
            // A connected stream cannot accept (EINVAL). Shutting down an
            // empty nonblocking listener alone can still yield WouldBlock.
            let (stream, _peer) = UnixStream::pair().unwrap();
            stream.set_nonblocking(true).unwrap();
            let invalid = UnixListener::from(std::os::fd::OwnedFd::from(stream));
            assert_eq!(
                invalid.accept().unwrap_err().raw_os_error(),
                Some(libc::EINVAL)
            );
            state.as_mut().unwrap().listener = invalid;
            handle.thread.take().unwrap()
        };
        thread.join().unwrap();
        let cleaned = !path.exists();
        let restart = start_control_socket(&options);
        stop_control_socket();
        assert!(cleaned, "dead acceptor retained its endpoint");
        assert!(restart.is_ok(), "dead acceptor retained its sidecar lock");
    }

    #[test]
    fn shutdown_before_first_lock_invalidates_waiter() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let epoch = SHUTDOWN_EPOCH.load(Ordering::Acquire);
        stop_control_socket();
        assert!(matches!(await_turn(epoch, || false), Err(e) if e.kind()==ErrorKind::Interrupted));
    }

    #[test]
    fn blocking_owner_retires_only_its_own_pool() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let d = directory();
        let first = d.path().join("one.sock");
        // A pre-existing CLI stop interrupts the reservation before binding.
        let flag = AtomicBool::new(true);
        let args = crate::interpreter::Value::Map(std::collections::HashMap::from([(
            "control_socket".into(),
            crate::interpreter::Value::String(first.to_str().unwrap().into()),
        )]));
        std::fs::write(&first, "must not attempt to bind").unwrap();
        assert!(crate::stdlib::jobs::start_async_workers(&[args], &flag)
            .unwrap()
            .is_none());
        std::fs::remove_file(&first).unwrap();
        for path in [first.clone(), d.path().join("two.sock")] {
            let options = |p: &Path| ControlOptions {
                control_socket: Some(p.into()),
                worker_group: None,
            };
            let old = start_control_socket(&options(&first)).unwrap();
            old.publication().unwrap().commit(None, || {}).unwrap();
            let new = start_control_socket(&options(&path)).unwrap();
            let mut queued = UnixStream::connect(&first).unwrap();
            queued.set_read_timeout(Some(HANG_GUARD)).unwrap();
            queued.write_all(b"{").unwrap();
            retire_pool(|| true);
            match queued.read(&mut [0]) {
                Ok(0) => (),
                Err(e) if e.kind() == ErrorKind::ConnectionReset => (),
                other => panic!("old request survived handoff: {other:?}"),
            }
            assert_eq!(first.exists(), first == path);
            new.publication().unwrap().commit(None, || {}).unwrap();
            retire_pool(|| false);
            assert!(path.exists());
            retire_pool(|| true);
            assert!(!path.exists());
        }
    }

    #[test]
    fn stopped_startup_cannot_publish_or_discard_a_successor() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let d = directory();
        let path = d.path().join("stage.sock");
        let options = ControlOptions {
            control_socket: Some(path.clone()),
            worker_group: None,
        };
        let late = start_control_socket(&options).unwrap();
        use crate::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
        let task = Arc::new(CancelToken::new());
        task.cancel();
        let previous = CURRENT_CANCEL_TOKEN.replace(Some(task));
        let waiting = start_control_socket(&options);
        CURRENT_CANCEL_TOKEN.set(previous);
        assert!(matches!(waiting, Err(e) if e.kind() == ErrorKind::Interrupted));
        assert!(
            SOCKET_HANDLE.try_lock().is_ok(),
            "shutdown blocked by staged listener"
        );
        let (entered, waiting) = std::sync::mpsc::channel();
        let queued = std::thread::spawn(move || {
            let outcome = await_turn(SHUTDOWN_EPOCH.load(Ordering::Acquire), || {
                let _ = entered.send(());
                false
            });
            assert!(matches!(outcome, Err(e) if e.kind() == ErrorKind::Interrupted));
        });
        waiting.recv_timeout(HANG_GUARD).unwrap();
        stop_control_socket();
        queued.join().unwrap();
        assert!(!path.exists());
        let next = start_control_socket(&options).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert!(late.stopped());
        assert!(late.publication().is_err());
        assert_eq!(
            late.try_commit().unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        next.try_commit().unwrap();
        let reuse = start_control_socket(&options).unwrap();
        stop_control_socket();
        let replacement = start_control_socket(&options).unwrap();
        drop(reuse);
        assert!(replacement.publication().is_ok());
        replacement.try_commit().unwrap();
        assert!(path.exists());
        stop_control_socket();
        assert!(!path.exists());
    }

    #[test]
    fn stalled_status_does_not_own_the_listener() {
        use crate::interpreter::Value;
        use crate::stdlib::{jobs, kv, redis_test_server as redis};
        use std::sync::mpsc;
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let _jobs = jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        jobs::JOB_RUNTIME.reset();
        let server = redis::start(vec![redis::Plan::PauseScan], None);
        let Value::NativeFunction { func, .. } = jobs::init().remove("configure_queue").unwrap()
        else {
            unreachable!()
        };
        let store_url = Value::String(format!("redis://127.0.0.1:{}/0", server.port));
        let config = Value::Map(std::collections::HashMap::from([(
            "store".into(),
            store_url,
        )]));
        func(&[config]).unwrap();
        let store = jobs::JOB_RUNTIME.get_or_init_kv().unwrap();

        let dir = directory();
        let path = dir.path().join("held.sock");
        let options = ControlOptions {
            control_socket: Some(path.clone()),
            worker_group: None,
        };
        let old = start_control_socket(&options).unwrap();
        old.publication().unwrap().commit(None, || {}).unwrap();
        let next = start_control_socket(&options).unwrap();
        let mut blocked = UnixStream::connect(&path).unwrap();
        blocked.set_read_timeout(Some(HANG_GUARD)).unwrap();
        blocked.write_all(b"{\"cmd\":\"status\"}\n").unwrap();
        let redis::Event::Paused { resume, .. } = server.next() else {
            panic!("status did not reach the store")
        };

        // This request is queued in the old listener, not in an application
        // worker. A late read of it must not become part of the successor.
        let mut queued = UnixStream::connect(&path).unwrap();
        queued.set_read_timeout(Some(HANG_GUARD)).unwrap();
        queued
            .write_all(b"{\"cmd\":\"scale\",\"band\":\"normal\",\"count\":2}\n")
            .unwrap();
        let (enter, retiring) = mpsc::channel();
        let (allow, cancel) = mpsc::channel();
        let retire = std::thread::spawn(move || {
            retire_pool(|| {
                enter.send(()).unwrap();
                cancel.recv_timeout(HANG_GUARD).unwrap();
                true
            });
            drop(old);
        });
        retiring.recv_timeout(HANG_GUARD).unwrap();
        let retirement_owns_publication = SOCKET_HANDLE.try_lock().is_err();
        let (done, published) = mpsc::channel();
        let replacement = std::thread::spawn(move || {
            next.publication().unwrap().commit(None, || {}).unwrap();
            done.send(()).ok();
        });
        allow.send(()).unwrap();
        let ready = published.recv_timeout(HANG_GUARD);
        let closed = |peer: &mut UnixStream| match peer.read(&mut [0]) {
            Ok(0) => true,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => true,
            _ => false,
        };
        let old_clients_closed = ready.is_ok() && closed(&mut queued) && closed(&mut blocked);
        // Register two worker slots without starting store clients. Scaling
        // down must cancel only the second while the retired read is held.
        use crate::stdlib::concurrent::{CancelToken, TaskStartGuard, RUNTIME};
        let tokens = [Arc::new(CancelToken::new()), Arc::new(CancelToken::new())];
        let mut ids = Vec::new();
        let mut guards = Vec::new();
        for token in &tokens {
            let id = RUNTIME.register_task(token.clone()).unwrap();
            RUNTIME.active_tasks.fetch_add(1, Ordering::Release);
            guards.push(TaskStartGuard::new(&RUNTIME, id));
            ids.push(id);
        }
        jobs::JOB_RUNTIME
            .band_worker_task_ids
            .lock()
            .unwrap()
            .insert("normal".into(), ids);
        jobs::JOB_RUNTIME
            .band_cancel_arcs
            .lock()
            .unwrap()
            .insert("normal".into(), tokens.to_vec());
        *jobs::JOB_RUNTIME.active_bands.lock().unwrap() = jobs::default_bands();
        let mut scale = UnixStream::connect(&path).unwrap();
        scale.set_read_timeout(Some(HANG_GUARD)).unwrap();
        scale
            .write_all(b"{\"cmd\":\"scale\",\"band\":\"normal\",\"count\":1}\n")
            .unwrap();
        let mut response = String::new();
        let scale_result =
            std::io::BufRead::read_line(&mut std::io::BufReader::new(scale), &mut response);
        resume.send(()).ok();
        retire.join().unwrap();
        replacement.join().unwrap();
        stop_control_socket();
        let _finished = STORE_DISPATCH.lock().unwrap();
        let Value::NativeFunction { func: close, .. } =
            kv::create_kv_module().remove("close").unwrap()
        else {
            unreachable!()
        };
        close(&[store]).unwrap();
        jobs::JOB_RUNTIME.reset();
        assert!(
            retirement_owns_publication,
            "pool changed without the publication guard"
        );
        ready.expect("replacement waited for an unrelated status read to finish");
        assert!(
            old_clients_closed,
            "accepted or queued connection survived retirement"
        );
        scale_result.unwrap();
        let result: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(result["ok"], true, "blocked scale: {response:?}");
        assert!(!tokens[0].is_cancelled() && tokens[1].is_cancelled());
    }

    #[test]
    fn retired_queue_writer_retains_exclusive_endpoint_until_dispatch_finishes() {
        use crate::interpreter::Value;
        use crate::stdlib::{jobs, kv};
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let _jobs = jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        jobs::JOB_RUNTIME.reset();
        let Value::NativeFunction { func, .. } = jobs::init().remove("configure_queue").unwrap()
        else {
            unreachable!()
        };
        func(&[Value::Map(std::collections::HashMap::from([(
            "store".into(),
            Value::String("sqlite::memory:".into()),
        )]))])
        .unwrap();
        let store = jobs::JOB_RUNTIME.get_or_init_kv().unwrap();
        let dir = directory();
        let path = dir.path().join("write.sock");
        let opts = ControlOptions {
            control_socket: Some(path.clone()),
            worker_group: None,
        };
        start_control_socket(&opts).unwrap().try_commit().unwrap();
        let owner = Arc::downgrade(&SOCKET_HANDLE.lock().unwrap().active.as_ref().unwrap().owner);
        // Hold the process-local job handle before the DEL can begin.
        let hold = jobs::JOB_RUNTIME.hold_test_store();
        let mut client = UnixStream::connect(&path).unwrap();
        client
            .write_all(b"{\"cmd\":\"resume\",\"queue\":\"held\"}\n")
            .unwrap();
        let deadline = Instant::now() + HANG_GUARD;
        while owner.strong_count() != 2 {
            assert!(Instant::now() < deadline, "resume never dispatched");
            std::thread::yield_now();
        }
        stop_control_socket();
        let protected =
            matches!(SocketHandle::bind(&path), Err(e) if e.kind()==ErrorKind::AddrInUse);
        drop(hold);
        let _finished = STORE_DISPATCH.lock().unwrap();
        let Value::NativeFunction { func: close, .. } =
            kv::create_kv_module().remove("close").unwrap()
        else {
            unreachable!()
        };
        close(&[store]).unwrap();
        jobs::JOB_RUNTIME.reset();
        assert!(protected, "another owner overtook a dispatched resume");
        drop(SocketHandle::bind(&path).unwrap());
    }

    #[test]
    fn failed_reconfiguration_and_uncommitted_start_preserve_listener() {
        let _serial = LISTENER_TEST.lock().unwrap_or_else(|e| e.into_inner());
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
