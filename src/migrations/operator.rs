//! Best-effort live observations. A blocked progress reader cannot stall a transaction.
use super::{Diagnostic, Result};
use serde_json::json;
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::time::Instant;
use tokio::sync::watch;

#[derive(Clone, Default)]
pub(super) struct Control {
    output: Option<SyncSender<String>>,
    start: Option<Instant>,
    cancel: Option<watch::Receiver<bool>>,
}

tokio::task_local! { static CONTROL: Control; }

pub(super) fn current() -> Control {
    CONTROL.try_with(Clone::clone).unwrap_or_default()
}

impl Control {
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| *c.borrow())
    }

    pub(super) fn event(
        &self,
        phase: &'static str,
        source: Option<&str>,
        statement: Option<usize>,
    ) {
        self.emit(phase, source, statement, None);
    }

    fn emit(
        &self,
        phase: &'static str,
        source: Option<&str>,
        statement: Option<usize>,
        counts: Option<(usize, usize)>,
    ) {
        if let Some(output) = &self.output {
            let mut line = json!({"event":"db_progress", "phase":phase, "source":source,
                "statement":statement, "elapsed_ms":self.start.map(|i| i.elapsed().as_millis())});
            if let Some((done, total)) = counts {
                line["completed_migrations"] = json!(done);
                line["total_migrations"] = json!(total);
            }
            let _ = output.try_send(line.to_string());
        }
    }
}

pub(super) fn event(phase: &'static str, source: Option<&str>, statement: Option<usize>) {
    let _ = CONTROL.try_with(|c| c.event(phase, source, statement));
}

pub(super) fn migrations(
    phase: &'static str,
    source: Option<&str>,
    completed: usize,
    total: usize,
) {
    let _ = CONTROL.try_with(|c| c.emit(phase, source, None, Some((completed, total))));
}

pub(super) fn cancelled() -> Diagnostic {
    let mut d = Diagnostic::new("DB_CANCELLED", "Operator requested cancellation. A signal does not prove the database committed or rolled back.");
    d.next_action = "Inspect the reported prefix and reconciliation. For a retained non-transactional attempt, run reconcile with the same approved plan before retrying migrate.".into();
    d
}

/// Keep the signal latched across operation boundaries, but do not interrupt
/// rollback or independent inspection with the signal that requested them.
pub(super) async fn cleanup<F: Future>(future: F) -> F::Output {
    let mut c = current();
    c.cancel = None;
    CONTROL.scope(c, future).await
}

pub(super) async fn interruptible<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    let Some(mut cancel) = current().cancel else {
        return future.await;
    };
    tokio::select! {
        biased;
        _ = cancel.wait_for(|v| *v) => Err(cancelled()),
        result = future => result,
    }
}

pub(super) async fn scope<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    let (tx, rx) = sync_channel::<String>(64);
    // Never join a thread potentially blocked on a full stderr pipe. The final
    // stdout report, not delivery of these transient events, is authoritative.
    let enabled = std::env::var_os("NTNT_DB_PROGRESS")
        .map_or_else(|| std::io::stderr().is_terminal(), |value| value == "1");
    let output = enabled
        .then(|| {
            std::thread::Builder::new()
                .name("db-progress".into())
                .spawn(move || {
                    for line in rx {
                        if writeln!(std::io::stderr().lock(), "{line}").is_err() {
                            break;
                        }
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .flatten();
    let (signal, cancel) = watch::channel(false);
    CONTROL.scope(Control { output, start: Some(Instant::now()), cancel: Some(cancel) }, async {
        tokio::pin!(future);
        // Poll the listener before the command, including when stdin is a pipe.
        tokio::select! {
            biased;
            received = tokio::signal::ctrl_c() => {
                received.map_err(|_| Diagnostic::new("DB_RUNTIME", "Could not install the operator interrupt listener."))?;
                signal.send_replace(true);
                event("cancel_requested", None, None);
                future.await
            }
            result = &mut future => result,
        }
    }).await
}
