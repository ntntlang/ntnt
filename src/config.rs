//! Configuration for NTNT runtime and lint modes.
//!
//! Provides [`TypeMode`] (runtime behavior for type mismatches) and [`LintMode`]
//! (lint-time behavior for missing annotations), read from environment variables.
//! Values are cached via `OnceLock` in non-test builds (`#[cfg(not(test))]`);
//! re-read on every call in test builds so that tests can manipulate env vars
//! with isolation.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum ProjectManifestError {
    #[error("could not read project manifest {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    // TOML's error display quotes the input line, which could contain private data.
    #[error("project manifest {path} is not valid TOML")]
    InvalidToml { path: PathBuf },
}

/// Read the nearest `ntnt.toml`, treating only an absent entry as a reason to
/// look higher. A dangling link, non-file, or unreadable entry fails closed.
pub fn read_project_manifest_from(
    start: &Path,
) -> Result<Option<toml::Value>, ProjectManifestError> {
    // A bare filename has an empty parent, and relative ancestors stop at
    // the working directory instead of continuing up the filesystem.
    let directory = if start.as_os_str().is_empty() {
        Path::new(".")
    } else {
        start
    };
    let start = std::path::absolute(directory).map_err(|source| ProjectManifestError::Read {
        path: directory.join("ntnt.toml"),
        source,
    })?;
    for directory in start.ancestors() {
        let path = directory.join("ntnt.toml");
        let read_error = |source| ProjectManifestError::Read {
            path: path.clone(),
            source,
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(read_error(error)),
        };
        let is_file = if metadata.is_symlink() {
            fs::metadata(&path).map_err(read_error)?.is_file()
        } else {
            metadata.is_file()
        };
        if !is_file {
            return Err(read_error(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            )));
        }
        let content = fs::read_to_string(&path).map_err(read_error)?;
        return content
            .parse()
            .map(Some)
            .map_err(|_| ProjectManifestError::InvalidToml { path });
    }
    Ok(None)
}

/// Runtime type safety mode, controlled by the `NTNT_TYPE_MODE` env var.
///
/// Controls how runtime type mismatches are handled in:
/// - Index operations (`[]`) on unexpected types
/// - `for..in` on non-collection values
/// - Template expression errors
///
/// | Value | Behaviour |
/// |-------|-----------|
/// | `strict` | Type mismatches are runtime errors (program halts) |
/// | `warn` | Type mismatches emit a warning to stderr and continue **(default)** |
/// | `forgiving` | Type mismatches are silently ignored |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeMode {
    /// Type mismatches are runtime errors — the program halts.
    Strict,
    /// Type mismatches emit `[WARN]` to stderr and continue (default).
    Warn,
    /// Type mismatches are silently ignored (pre-v0.4 behaviour).
    Forgiving,
}

/// Lint-time type annotation mode, controlled by `NTNT_LINT_MODE` or CLI flags.
///
/// Controls how the linter treats functions without type annotations.
///
/// | Value | Behaviour |
/// |-------|-----------|
/// | `default` | Only report type errors where annotations exist **(default)** |
/// | `warn` | Also emit warnings for functions missing type annotations |
/// | `strict` | Missing annotations are lint errors (non-zero exit code) |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LintMode {
    /// Only report type errors where annotations exist (default behaviour).
    Default,
    /// Also emit warnings for functions missing type annotations.
    Warn,
    /// Missing annotations are lint errors (non-zero exit code).
    Strict,
}

#[cfg_attr(test, allow(dead_code))]
/// Default type mode when NTNT_TYPE_MODE is unset. Verification commands
/// (`ntnt intent check`, `ntnt test`) set this to Strict before the first
/// get_type_mode() read so verification means verification (DD-063 Rec 7);
/// an explicit NTNT_TYPE_MODE always wins.
static TYPE_MODE_DEFAULT: std::sync::OnceLock<TypeMode> = std::sync::OnceLock::new();

/// Set the default type mode used when NTNT_TYPE_MODE is unset.
/// Must be called before the first `get_type_mode()` read — a late call
/// cannot take effect (the resolved mode is already cached), so it is
/// surfaced loudly instead of silently leaving verification in warn mode.
pub fn set_default_type_mode(mode: TypeMode) {
    #[cfg(not(test))]
    if TYPE_MODE_CACHE.get().is_some() {
        eprintln!(
            "[WARN] set_default_type_mode({:?}) called after the type mode was already resolved — default not applied",
            mode
        );
        debug_assert!(
            false,
            "set_default_type_mode must run before the first get_type_mode() read"
        );
        return;
    }
    let _ = TYPE_MODE_DEFAULT.set(mode);
}

#[cfg(not(test))]
fn read_type_mode_from_env() -> TypeMode {
    match std::env::var("NTNT_TYPE_MODE").as_deref() {
        Ok("strict") => TypeMode::Strict,
        Ok("forgiving") => TypeMode::Forgiving,
        Ok(_) => TypeMode::Warn,
        Err(_) => TYPE_MODE_DEFAULT.get().copied().unwrap_or(TypeMode::Warn),
    }
}

/// Get the current runtime type mode.
///
/// Default is [`TypeMode::Warn`]. In production builds the result is read from
/// `NTNT_TYPE_MODE` env var and cached via `OnceLock`. In test builds, a
/// thread-local override is used instead of env vars (since `std::env::set_var`
/// is unsafe in multi-threaded contexts on Rust 1.83+). Use
/// [`set_test_type_mode`] to override in tests.
#[cfg(not(test))]
static TYPE_MODE_CACHE: std::sync::OnceLock<TypeMode> = std::sync::OnceLock::new();

#[cfg(not(test))]
pub fn get_type_mode() -> TypeMode {
    *TYPE_MODE_CACHE.get_or_init(read_type_mode_from_env)
}

#[cfg(test)]
pub fn get_type_mode() -> TypeMode {
    // In tests, use thread-local override only (no env var reads).
    // std::env::var is unsafe to call concurrently with set_var on macOS
    // (Rust 1.83+ / POSIX getenv is not thread-safe on all platforms).
    TYPE_MODE_OVERRIDE.with(|cell| (*cell.borrow()).unwrap_or(TypeMode::Warn))
}

thread_local! {
    /// Thread-local override for TypeMode in tests. Avoids `std::env::set_var`
    /// which is unsafe in multi-threaded contexts (Rust 1.83+).
    static TYPE_MODE_OVERRIDE: RefCell<Option<TypeMode>> = const { RefCell::new(None) };
}

/// Set a thread-local TypeMode override for the current test. Returns a guard
/// that restores `None` on drop. Use instead of `std::env::set_var("NTNT_TYPE_MODE", ...)`.
#[cfg(test)]
pub fn set_test_type_mode(mode: TypeMode) -> TestTypeModeGuard {
    TYPE_MODE_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(mode));
    TestTypeModeGuard
}

/// RAII guard that clears the thread-local TypeMode override on drop.
#[cfg(test)]
pub struct TestTypeModeGuard;

#[cfg(test)]
impl Drop for TestTypeModeGuard {
    fn drop(&mut self) {
        TYPE_MODE_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
    }
}

#[cfg_attr(test, allow(dead_code))]
fn read_lint_mode_from_env() -> LintMode {
    match std::env::var("NTNT_LINT_MODE")
        .as_deref()
        .unwrap_or("default")
    {
        "warn" => LintMode::Warn,
        "strict" => LintMode::Strict,
        _ => LintMode::Default,
    }
}

/// Get the current lint mode.
///
/// Default is [`LintMode::Default`]. In production builds the result is read
/// from `NTNT_LINT_MODE` env var and cached via `OnceLock`. CLI flags take
/// precedence (caller applies the override). In test builds, always returns
/// `LintMode::Default` for thread safety (no env var reads). Add a thread-local
/// override similar to `TypeMode` if lint-mode testing is needed.
#[cfg(not(test))]
pub fn get_lint_mode() -> LintMode {
    use std::sync::OnceLock;
    static LINT_MODE: OnceLock<LintMode> = OnceLock::new();
    *LINT_MODE.get_or_init(read_lint_mode_from_env)
}

#[cfg(test)]
pub fn get_lint_mode() -> LintMode {
    // In tests, always return Default (no env var reads for thread safety).
    LintMode::Default
}

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

thread_local! {
    /// Tracks already-warned type mismatch locations to prevent duplicate warnings
    /// in the same evaluation context (e.g., a template for-loop iterating 50 bad rows).
    static WARNED_LOCATIONS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// Log a type-mode warning to stderr, deduplicating by message key.
/// Returns `true` if the warning was emitted, `false` if it was suppressed
/// as a duplicate.
pub fn type_warn_dedup(key: &str, message: &str) -> bool {
    WARNED_LOCATIONS.with(|warned| {
        let mut set = warned.borrow_mut();
        if set.contains(key) {
            false
        } else {
            set.insert(key.to_string());
            eprintln!("[WARN] {}", message);
            true
        }
    })
}

/// How often one place logs the same kind of warning.
const PLACE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// How many places are remembered. A name can come from a request, such as a
/// header built from one, so the list must not grow with them. When this many
/// logged within a minute, new ones stay quiet.
const MAX_PLACES: usize = 1000;

/// When each place last logged a warning, by name and line. Shared, so that
/// several workers don't each log it.
static WARNED_PLACES: std::sync::LazyLock<std::sync::Mutex<HashMap<(String, usize), Instant>>> =
    std::sync::LazyLock::new(Default::default);

/// Log a warning about one place, at most once a minute, so a loop or a busy
/// route can't fill the log.
pub(crate) fn warn_at(place: &str, line: usize, message: impl FnOnce() -> String) {
    if place_is_due(place, line, Instant::now()) {
        eprintln!("[WARN] {}", message());
    }
}

/// Log an error that a condition counted as no.
pub(crate) fn warn_failed_condition(file: &str, line: usize, error: &str) {
    warn_at(file, line, || {
        // The text can come from a request, so it must stay on one line.
        let error: String = error
            .chars()
            .take(300)
            .flat_map(char::escape_debug)
            .collect();
        format!("An error was used as a condition and counted as no: {error} ({file}, line {line})")
    });
}

fn place_is_due(file: &str, line: usize, now: Instant) -> bool {
    let mut logged = WARNED_PLACES.lock().unwrap_or_else(|e| e.into_inner());
    remember(&mut logged, file, line, now)
}

fn remember(
    logged: &mut HashMap<(String, usize), Instant>,
    file: &str,
    line: usize,
    now: Instant,
) -> bool {
    let key = (file.to_string(), line);
    let due = logged
        .get(&key)
        .is_none_or(|last| now.duration_since(*last) >= PLACE_INTERVAL);
    if !due {
        return false;
    }
    if logged.len() >= MAX_PLACES && !logged.contains_key(&key) {
        logged.retain(|_, last| now.duration_since(*last) < PLACE_INTERVAL);
        if logged.len() >= MAX_PLACES {
            return false;
        }
    }
    logged.insert(key, now);
    true
}

/// Clear the warning dedup set. Call at the start of each request
/// or evaluation to allow warnings to fire again for the next request.
pub fn clear_type_warnings() {
    WARNED_LOCATIONS.with(|warned| warned.borrow_mut().clear());
}

#[cfg(test)]
mod failed_condition_tests {
    use super::*;

    #[test]
    fn a_condition_logs_its_errors_once_a_minute() {
        let start = Instant::now();
        let due = |line, seconds| {
            let now = start + std::time::Duration::from_secs(seconds);
            place_is_due("once-a-minute.tnt", line, now)
        };
        assert!(due(1, 0));
        assert!(!due(1, 59));
        assert!(due(2, 59));
        assert!(due(1, 60));
        // Another worker doesn't log it again.
        std::thread::scope(|scope| {
            scope.spawn(|| assert!(!due(1, 61)));
        });
    }

    #[test]
    fn names_from_requests_do_not_pile_up() {
        let mut logged = HashMap::new();
        let start = Instant::now();
        for i in 0..MAX_PLACES {
            assert!(remember(&mut logged, &format!("header x-{i}"), 0, start));
        }
        assert!(!remember(&mut logged, "one too many", 0, start));
        assert_eq!(logged.len(), MAX_PLACES);
        // A minute later the old ones make room.
        let later = start + PLACE_INTERVAL;
        assert!(remember(&mut logged, "one too many", 0, later));
        assert_eq!(logged.len(), 1);
    }
}
