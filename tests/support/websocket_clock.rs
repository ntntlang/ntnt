//! Real loopback I/O with a manually advanced server clock.
use ntnt::stdlib::realtime;
use std::time::Duration;

const HANG_GUARD: Duration = Duration::from_secs(60);

pub fn run(test: impl std::future::Future<Output = ()>) {
    // The connection and payload counters are process-wide. Tear down this
    // runtime before another test can inspect them.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        // A blocking task keeps Tokio from advancing to the next heartbeat
        // while the kernel delivers frames. Its watchdog uses real time.
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let watchdog = tokio::task::spawn_blocking(move || wait.recv_timeout(HANG_GUARD));
        tokio::select! {
            _ = watchdog => panic!("WebSocket fixture stalled: {:?}", realtime::stats()),
            () = test => drop(done),
        }
    });
}

pub async fn open_count_is(expected: usize) {
    while realtime::stats().0 != expected {
        tokio::task::yield_now().await;
    }
}
