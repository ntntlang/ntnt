//! Non-TTY child; wait on progress or database barriers, never a timing guess.
#![allow(dead_code)]
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

pub const HANG_GUARD: Duration = Duration::from_secs(60);
pub struct Run {
    child: Child,
    events: mpsc::Receiver<Value>,
    stdout: mpsc::Receiver<Vec<u8>>,
}
impl Run {
    pub fn start(command: &mut Command) -> Self {
        let mut child = command
            .env("NTNT_DB_PROGRESS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, events) = mpsc::channel();
        let stderr = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(e) = serde_json::from_str(&line) {
                    let _ = tx.send(e);
                }
            }
        });
        let (tx, stdout) = mpsc::channel();
        let mut pipe = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).unwrap();
            let _ = tx.send(bytes);
        });
        Self {
            child,
            events,
            stdout,
        }
    }
    pub fn until(&self, matches: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let event = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("missing progress event");
            if matches(&event) {
                return;
            }
        }
    }
    pub fn interrupt(&self) {
        // SAFETY: the child has not been reaped; this PID cannot be reused.
        assert_eq!(
            unsafe { libc::kill(self.child.id().try_into().unwrap(), libc::SIGINT) },
            0
        );
    }
    pub fn cancelled(&mut self) -> Value {
        let bytes = self
            .stdout
            .recv_timeout(HANG_GUARD)
            .expect("CLI did not finish its cancellation report");
        assert!(!self.child.wait().unwrap().success());
        let report: Value =
            serde_json::from_slice(&bytes).expect("expected one final JSON document after SIGINT");
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "DB_CANCELLED"),
            "{report}"
        );
        report
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
