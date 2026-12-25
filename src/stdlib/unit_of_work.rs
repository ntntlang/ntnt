//! Transactions end with the work that opened them.
//!
//! A database handle outlives a request: applications open one at startup and
//! share it. A handler that fails between `begin()` and `commit()` would leave
//! its transaction on that handle, and whoever used the handle next would read
//! and write inside it. So a request, task, job or WebSocket callback rolls back
//! what it opened and left open. Transactions opened outside any of these, such
//! as in startup code, are left alone.

use std::cell::RefCell;

/// A transaction some unit of work opened.
pub(crate) trait OpenTransaction {
    /// False once it has ended, however that happened.
    fn is_open(&self) -> bool;
    /// Give it up, unless it has ended: roll it back, or leave that to a task
    /// still using it. Returns whether it was open.
    fn roll_back(&self) -> bool;
}

thread_local! {
    /// One list per unit running on this thread, innermost last.
    static UNITS: RefCell<Vec<Vec<Box<dyn OpenTransaction>>>> = const { RefCell::new(Vec::new()) };
}

/// Record a transaction opened on this thread.
pub(crate) fn opened(transaction: Box<dyn OpenTransaction>) {
    UNITS.with_borrow_mut(|units| {
        if let Some(unit) = units.last_mut() {
            // A long job can open many, one after another.
            unit.retain(|earlier| earlier.is_open());
            unit.push(transaction);
        }
    });
}

/// One request, task, job or callback on this thread. Dropping it rolls back
/// every transaction it opened and did not finish, after a panic too.
pub(crate) struct UnitOfWork(String);

impl UnitOfWork {
    /// `label` names the work in the warning about an unfinished transaction.
    pub(crate) fn enter(label: String) -> Self {
        UNITS.with_borrow_mut(|units| units.push(Vec::new()));
        Self(label)
    }
}

impl Drop for UnitOfWork {
    fn drop(&mut self) {
        let unit = UNITS.with_borrow_mut(Vec::pop).unwrap_or_default();
        for transaction in unit.iter().rev() {
            if transaction.roll_back() {
                eprintln!(
                    "[WARN] {} | ended with an open database transaction. Unfinished transactions are rolled back: call commit() or rollback() on every path.",
                    self.0
                );
            }
        }
    }
}
