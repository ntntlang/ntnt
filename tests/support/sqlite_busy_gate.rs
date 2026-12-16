//! Make a SQLite busy wait observable and controlled by the test.
//!
//! The busy handler that `sqlite3_busy_timeout` installs runs only after a lock
//! attempt has failed with SQLITE_BUSY, and it waits through its connection's VFS
//! (`xSleep`) before the next attempt. [`install`] makes the process's default
//! VFS a copy of the current default whose `xSleep` calls the test's gate
//! instead. Entering the gate is the busy boundary itself, and the next lock
//! attempt runs only when the gate returns. The handler charges each wait
//! against the timeout by its requested length, not by elapsed time, so a held
//! gate uses up no more of the budget than one short sleep.
#![allow(dead_code)]
use rusqlite::ffi;
use std::ffi::c_int;
use std::sync::OnceLock;

type Gate = Box<dyn Fn() + Send + Sync>;
static GATE: OnceLock<Gate> = OnceLock::new();

unsafe extern "C" fn gated(_vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    let gate = GATE.get().expect("busy gate installed");
    // A failed fixture assertion must not unwind into SQLite.
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(gate)).is_err() {
        std::process::abort();
    }
    microseconds
}

/// Route every busy-handler wait in this process through `gate`. Install it
/// before opening the connections it should cover: a connection keeps the VFS
/// it was opened with.
pub fn install(gate: impl Fn() + Send + Sync + 'static) {
    assert!(
        GATE.set(Box::new(gate)).is_ok(),
        "one busy gate per process"
    );
    // SAFETY: sqlite3_vfs_find initializes SQLite and returns the registered
    // default VFS, which stays valid for the life of the process. The copy keeps
    // its methods, pAppData and file size, so the files it opens are the base
    // VFS's own; only the name and xSleep differ. SQLite keeps the registered
    // pointer, so the copy is leaked rather than freed.
    unsafe {
        let base = ffi::sqlite3_vfs_find(std::ptr::null());
        assert!(!base.is_null(), "no default SQLite VFS");
        let mut vfs = *base;
        vfs.zName = c"ntnt-busy-gate".as_ptr();
        vfs.xSleep = Some(gated);
        vfs.pNext = std::ptr::null_mut();
        let vfs = Box::into_raw(Box::new(vfs));
        assert_eq!(ffi::sqlite3_vfs_register(vfs, 1), ffi::SQLITE_OK);
    }
}
