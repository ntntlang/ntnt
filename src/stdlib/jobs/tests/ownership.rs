use super::startup::{directory, isolated, opts};
use super::*;
use crate::system_fixture::HANG_GUARD;

fn options(dir: &std::path::Path, queue: &str, count: i64) -> Value {
    let Value::Map(mut map) = opts(dir, count) else {
        unreachable!()
    };
    map.insert(
        "queues".into(),
        Value::array(vec![Value::String(queue.into())]),
    );
    Value::Map(map)
}

fn tokens() -> Vec<Arc<CancelToken>> {
    JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["normal"].clone()
}

fn start(dir: &std::path::Path, queue: &str) -> StartedPool {
    start_workers(
        &[options(dir, queue, 1)],
        &AtomicBool::new(false),
        || Ok(()),
    )
    .unwrap()
    .unwrap()
}

fn wait_stopped() {
    let limit = std::time::Instant::now() + HANG_GUARD;
    while RUNTIME.active_tasks.load(AtomicOrdering::Acquire) != 0 {
        assert!(std::time::Instant::now() < limit);
        std::thread::yield_now();
    }
}

#[test]
fn displaced_blocking_caller_stops_its_scaled_workers_not_the_replacement() {
    if isolated() {
        return;
    }
    with_temp_kv("displaced", |_| {
        let d = directory();
        let (_, a) = start(d.path(), "old");
        scale_workers_impl("normal", 2).unwrap();
        let old = tokens();
        assert_eq!(old.len(), 2);
        let (_, b) = start(d.path(), "new");
        let new = tokens();
        let ids = JOB_RUNTIME.band_worker_task_ids.lock().unwrap().clone();
        assert!(old.iter().all(|t| !t.is_cancelled()));
        wait_for_blocking_pool(&AtomicBool::new(true), a).unwrap();
        assert!(
            old.iter().all(|t| t.is_cancelled()),
            "old scaled worker survived"
        );
        assert!(
            !new[0].is_cancelled(),
            "old caller cancelled its replacement"
        );
        assert!(Arc::ptr_eq(&new[0], &tokens()[0]));
        assert_eq!(*JOB_RUNTIME.band_worker_task_ids.lock().unwrap(), ids);
        assert_eq!(
            JOB_RUNTIME.active_queues.lock().unwrap().as_deref(),
            Some(["new".to_string()].as_slice())
        );
        if cfg!(unix) {
            assert!(d.path().join("staged.sock").exists());
        }
        scale_workers_impl("normal", 2).unwrap();
        assert_eq!(tokens().len(), 2);
        wait_for_blocking_pool(&AtomicBool::new(true), b).unwrap();
        wait_stopped();
    });
}

#[test]
fn retired_pool_cannot_be_resurrected_by_scale() {
    if isolated() {
        return;
    }
    with_temp_kv("retire", |_| {
        let d = directory();
        let (_, pool) = start(d.path(), "only");
        wait_for_blocking_pool(&AtomicBool::new(true), pool).unwrap();
        wait_stopped();
        assert!(
            scale_workers_impl("normal", 1).is_err(),
            "retired pool was scaled"
        );
        assert!(JOB_RUNTIME.band_worker_task_ids.lock().unwrap().is_empty());
        assert!(JOB_RUNTIME.band_cancel_arcs.lock().unwrap().is_empty());
        assert!(JOB_RUNTIME.active_bands.lock().unwrap().is_empty());
        assert!(JOB_RUNTIME.active_queues.lock().unwrap().is_none());
        assert!(!d.path().join("staged.sock").exists());
    });
}

#[test]
fn displaced_async_workers_remain_individually_cancellable() {
    if isolated() {
        return;
    }
    with_temp_kv("async", |_| {
        let d = directory();
        let handles =
            start_async_workers(&[options(d.path(), "async", 2)], &AtomicBool::new(false))
                .unwrap()
                .unwrap();
        let old = tokens();
        let (_, new) = start(d.path(), "blocking");
        wait_for_blocking_pool(&AtomicBool::new(true), new).unwrap();
        assert!(old.iter().all(|t| !t.is_cancelled()));
        let cancel = get_fn(&crate::stdlib::concurrent::init(), "cancel_task");
        cancel(&handles[..1]).unwrap();
        assert!(old[0].is_cancelled() && !old[1].is_cancelled());
        cancel(&handles[1..]).unwrap();
        wait_stopped();
    });
}

#[cfg(unix)]
#[test]
fn replacement_between_cancellation_and_socket_cleanup_keeps_its_listener() {
    if isolated() {
        return;
    }
    for reuse in [true, false] {
        with_temp_kv("handoff", |_| {
            let first = directory();
            let other = directory();
            let next = if reuse { first.path() } else { other.path() };
            let (_, a) = start(first.path(), "old");
            scale_workers_impl("normal", 2).unwrap();
            let old = tokens();
            // Order the two sides of the grace period without racing a timer.
            a.cancel().unwrap();
            assert!(old.iter().all(|worker| worker.is_cancelled()));
            let (_, b) = start(next, "new");
            crate::control_socket::stop_pool_socket(&a);
            let path = next.join("staged.sock");
            assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
            assert!(!tokens()[0].is_cancelled());
            b.cancel().unwrap();
            crate::control_socket::stop_pool_socket(&b);
            assert!(!path.exists());
            wait_stopped();
        });
    }
}

#[test]
fn failed_successor_leaves_scaled_membership_with_the_original_caller() {
    if isolated() {
        return;
    }
    with_temp_kv("rejected", |_| {
        let d = directory();
        let (_, a) = start(d.path(), "active");
        scale_workers_impl("normal", 2).unwrap();
        let old = tokens();
        JOB_RUNTIME.set_source_file(d.path().join("missing.tnt").to_string_lossy().into_owned());
        let error =
            start_async_workers(&[options(d.path(), "rejected", 1)], &AtomicBool::new(false))
                .unwrap_err();
        assert!(error.to_string().contains("missing.tnt"));
        let live = tokens();
        assert_eq!(live.len(), old.len());
        for (a, b) in old.iter().zip(&live) {
            assert!(Arc::ptr_eq(a, b) && !a.is_cancelled());
        }
        wait_for_blocking_pool(&AtomicBool::new(true), a).unwrap();
        assert!(old.iter().all(|worker| worker.is_cancelled()));
        assert!(!d.path().join("staged.sock").exists());
        wait_stopped();
    });
}

#[test]
fn poisoned_queue_metadata_does_not_skip_worker_and_listener_cleanup() {
    if isolated() {
        return;
    }
    with_temp_kv("poisoned", |_| {
        let dir = directory();
        let (_, owner) = start(dir.path(), "owned");
        scale_workers_impl("normal", 2).unwrap();
        let workers = tokens();
        assert!(std::thread::spawn(|| {
            let _queues = JOB_RUNTIME.active_queues.lock().unwrap();
            panic!("fixture: embedding thread failed");
        })
        .join()
        .is_err());
        let result = wait_for_blocking_pool(&AtomicBool::new(true), owner);
        assert!(result.is_err());
        assert!(
            workers.iter().all(|token| token.is_cancelled()),
            "live workers escaped cleanup"
        );
        assert!(!dir.path().join("staged.sock").exists());
        assert!(JOB_RUNTIME.active_queues.is_poisoned());
        assert!(scale_workers_impl("normal", 1).is_err());
        wait_stopped();
    });
}

#[cfg(unix)]
#[test]
fn draining_body_remains_visible_but_its_pool_cannot_scale() {
    use std::os::unix::fs::OpenOptionsExt;
    if isolated() {
        return;
    }
    with_temp_kv("draining", |_| {
        let d = directory();
        let fifo = d.path().join("gate");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path is a live NUL-terminated string in this private directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let src = format!(
            r#"import {{ read_file }} from "std/fs"
            job Hold on owned {{ perform() {{ unwrap(read_file({})) }} }}"#,
            serde_json::to_string(&fifo).unwrap()
        );
        let entry = d.path().join("worker.tnt");
        std::fs::write(&entry, &src).unwrap();
        parse_job_def(&src);
        JOB_RUNTIME.set_source_file(entry.to_string_lossy().into_owned());
        enqueue_job(&init(), "Hold", HashMap::new());
        let (_, owner) = start(d.path(), "owned");
        // A successful writer open proves the job is in read_file. Keep the
        // writer silent until after observing status; cancellation is cooperative.
        let limit = std::time::Instant::now() + HANG_GUARD;
        let writer = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
            {
                Ok(writer) => break writer,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(std::time::Instant::now() < limit);
                    std::thread::yield_now();
                }
                Err(e) => panic!("open fixture gate: {e}"),
            }
        };
        owner.cancel().unwrap();
        assert!(scale_workers_impl("normal", 2).is_err());
        let stats = worker_process_stats();
        let Value::Array(bands) = &stats["bands"] else {
            panic!()
        };
        assert_eq!(bands.len(), 1, "retirement hid the blocked job");
        let Value::Map(band) = &bands[0] else {
            panic!()
        };
        assert!(matches!(band["workers"], Value::Int(1)));
        assert!(matches!(band["active"], Value::Int(1)));
        drop(writer);
        wait_stopped();
        crate::control_socket::stop_pool_socket(&owner);
    });
}
