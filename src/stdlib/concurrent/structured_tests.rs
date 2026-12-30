use super::*;

fn native_handler(operation: fn(&[Value]) -> Result<Value>) -> Value {
    let mut env = crate::interpreter::Environment::new();
    env.define(
        "operation".to_string(),
        Value::NativeFunction {
            name: "operation".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: operation,
        },
    );
    Value::Function {
        name: "branch".to_string(),
        params: vec![].into(),
        contract: None,
        type_params: vec![].into(),
        closure: std::rc::Rc::new(std::cell::RefCell::new(env)).into(),
        body: crate::ast::Block {
            statements: vec![crate::ast::Statement::Expression(
                crate::ast::Expression::Call {
                    function: Box::new(crate::ast::Expression::Identifier("operation".to_string())),
                    arguments: vec![],
                },
            )],
        }
        .into(),
    }
}

type StartedTask = (u64, TaskArcs, Arc<CancelToken>);

thread_local! {
    pub(super) static BEFORE_NOTIFY: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

#[test]
fn gather_does_not_refill_on_success_after_a_failure_was_published() {
    use crate::system_fixture::HANG_GUARD;
    type Gate = (crossbeam::Sender<()>, crossbeam::Receiver<()>);
    static READY: LazyLock<Gate> = LazyLock::new(crossbeam::unbounded);
    static PUBLISHED: LazyLock<Gate> = LazyLock::new(crossbeam::unbounded);
    static RELEASE: LazyLock<Gate> = LazyLock::new(crossbeam::unbounded);
    static FINISHED_AFTER_FAILURE: AtomicBool = AtomicBool::new(false);
    static RAN: AtomicBool = AtomicBool::new(false);

    let success = native_handler(|_| {
        READY.0.send(()).unwrap();
        PUBLISHED.1.recv_timeout(HANG_GUARD).unwrap();
        FINISHED_AFTER_FAILURE.store(true, AtomicOrdering::Release);
        Ok(Value::Int(7))
    });
    let failure = native_handler(|_| {
        READY.1.recv_timeout(HANG_GUARD).unwrap();
        // The error is visible in the registry, but the parent's first
        // notification must be the success. No sleeps or ordering guesses.
        BEFORE_NOTIFY.set(Some(|| {
            PUBLISHED.0.send(()).unwrap();
            RELEASE.1.recv_timeout(HANG_GUARD).unwrap();
        }));
        Ok(Value::err(Value::String("stop".into())))
    });
    let waiting = native_handler(|_| {
        RAN.store(true, AtomicOrdering::Release);
        RELEASE.0.send(()).unwrap();
        Ok(Value::Unit)
    });
    let result = concurrent_gather(&[
        Value::array(vec![success, failure, waiting]),
        Value::Map(HashMap::from([("limit".into(), Value::Int(2))])),
    ]);
    RELEASE.0.send(()).unwrap();
    assert!(FINISHED_AFTER_FAILURE.load(AtomicOrdering::Acquire));
    assert!(
        matches!(result.unwrap(), Value::EnumValue { enum_name, variant, values }
        if enum_name == "Result" && variant == "Err" && matches!(values.as_slice(), [Value::String(s)] if s == "stop"))
    );
    assert!(
        !RAN.load(AtomicOrdering::Acquire),
        "queued callback ran after failure"
    );
}

#[test]
fn gather_closes_registration_and_callback_entry_without_overwriting_the_first_error() {
    let runtime = ConcurrencyRuntime::new();
    let group = Arc::new(GatherState {
        parent: None,
        first_failure: OnceLock::new(),
    });
    let register = || {
        runtime.register_child(
            Arc::new(CancelToken::new()),
            TaskKind::Ephemeral,
            Some(Arc::clone(&group)),
        )
    };
    let first = register().unwrap();
    let second = register().unwrap();
    let (capture, body) =
        validate_and_capture("gather", &native_handler(|_| panic!("late callback"))).unwrap();
    let finish = |id, result| {
        let arcs = runtime.get_task_arcs(id).unwrap().unwrap();
        runtime.finish_task(
            id,
            Ok(result),
            &arcs.inner,
            &arcs.completed_notify,
            Instant::now(),
        );
    };
    finish(first, Err(IntentError::runtime_error("first")));
    // Simulate one capture in progress and one child already registered but
    // still setting up its interpreter when the failure became visible.
    assert!(register().is_err());
    let stopped = run_task_body(&capture, &body, Some(&group)).0;
    assert!(
        matches!(&stopped, Err(IntentError::RuntimeError { message, .. }) if message == "Task cancelled")
    );
    finish(second, stopped);
    assert_eq!(group.first_failure.get(), Some(&first));
    assert_eq!(runtime.active_tasks.load(AtomicOrdering::Acquire), 0);
}

struct RaceProbe {
    started: (
        crossbeam::Sender<StartedTask>,
        crossbeam::Receiver<StartedTask>,
    ),
    both_started: std::sync::Barrier,
    release: (crossbeam::Sender<()>, crossbeam::Receiver<()>),
}

static RACE_PROBE: LazyLock<RaceProbe> = LazyLock::new(|| RaceProbe {
    started: crossbeam::unbounded(),
    both_started: std::sync::Barrier::new(2),
    release: crossbeam::unbounded(),
});

fn uncooperative_loser(_: &[Value]) -> Result<Value> {
    let token = CURRENT_CANCEL_TOKEN.with(|cell| cell.borrow().as_ref().unwrap().clone());
    let id = {
        let tasks = RUNTIME.tasks.lock().unwrap();
        *tasks
            .entries
            .iter()
            .find(|(_, entry)| Arc::ptr_eq(&entry.cancelled, &token))
            .unwrap()
            .0
    };
    let arcs = RUNTIME.get_task_arcs(id).unwrap().unwrap();
    RACE_PROBE.started.0.send((id, arcs, token)).unwrap();
    RACE_PROBE.both_started.wait();
    // Intentionally no cancellation yield point, and no timeout: the enclosing
    // race must return while this is still blocked, not join/drain it.
    RACE_PROBE.release.1.recv().unwrap();
    Ok(Value::String("late-result".repeat(4096)))
}

fn winner(_: &[Value]) -> Result<Value> {
    RACE_PROBE.both_started.wait();
    Ok(Value::Int(7))
}

#[test]
fn race_returns_before_uncooperative_loser_exits_and_discards_late_result() {
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = RACE_PROBE.release.0.send(());
        }
    }
    let release = Release;
    let (done_tx, done_rx) = crossbeam::unbounded();
    let runner = thread::spawn(move || {
        let result = concurrent_race(&Value::array(vec![
            native_handler(uncooperative_loser),
            native_handler(winner),
        ]))
        .unwrap();
        assert!(
            matches!(result, Value::EnumValue { variant, values, .. } if variant == "Ok" && matches!(values[0], Value::Int(7)))
        );
        done_tx.send(()).unwrap();
    });
    let (id, arcs, token) = RACE_PROBE
        .started
        .1
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("race blocked on loser");
    assert!(RUNTIME.get_task_arcs(id).unwrap().is_none());
    assert!(!RUNTIME.tasks.lock().unwrap().history.contains_key(&id));
    assert!(token.is_cancelled());
    assert_eq!(arcs.inner.lock().unwrap().state, TaskState::Running);
    assert!(RUNTIME.active_tasks.load(AtomicOrdering::Acquire) >= 1);
    drop(release);
    let (done, timeout) = arcs
        .completed_notify
        .1
        .wait_timeout_while(
            arcs.completed_notify.0.lock().unwrap(),
            Duration::from_secs(5),
            |done| !*done,
        )
        .unwrap();
    assert!(!timeout.timed_out());
    assert!(*done);
    drop(done);
    runner.join().unwrap();
    assert_eq!(arcs.inner.lock().unwrap().state, TaskState::Expired);
    assert!(arcs.inner.lock().unwrap().result.is_none());
    assert!(RUNTIME.get_task_arcs(id).unwrap().is_none());
    assert!(!RUNTIME.tasks.lock().unwrap().history.contains_key(&id));
}

static FAILED_IDS: LazyLock<Mutex<Vec<u64>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn record_failure_id() {
    let token = CURRENT_CANCEL_TOKEN.with(|cell| cell.borrow().as_ref().unwrap().clone());
    let tasks = RUNTIME.tasks.lock().unwrap();
    if let Some((id, _)) = tasks
        .entries
        .iter()
        .find(|(_, entry)| Arc::ptr_eq(&entry.cancelled, &token))
    {
        FAILED_IDS.lock().unwrap().push(*id);
    }
}
fn failure(_: &[Value]) -> Result<Value> {
    record_failure_id();
    Err(IntentError::runtime_error("failed branch"))
}
fn panic_branch(_: &[Value]) -> Result<Value> {
    record_failure_id();
    panic!("isolated branch panic")
}
fn returned_error(_: &[Value]) -> Result<Value> {
    record_failure_id();
    Ok(Value::err(Value::String("returned error".to_string())))
}

#[test]
fn structured_error_panic_and_partial_validation_exits_leave_no_recorded_children() {
    let race = concurrent_race(&Value::array(vec![
        native_handler(failure),
        native_handler(panic_branch),
        native_handler(returned_error),
    ]))
    .unwrap();
    assert!(is_task_failure(&race));
    for operation in [
        failure as fn(&[Value]) -> Result<Value>,
        panic_branch,
        returned_error,
    ] {
        let result = concurrent_parallel(&Value::array(vec![native_handler(operation)])).unwrap();
        assert!(is_task_failure(&result));
    }
    for id in FAILED_IDS.lock().unwrap().drain(..) {
        assert!(RUNTIME.get_task_arcs(id).unwrap().is_none());
        assert!(!RUNTIME.tasks.lock().unwrap().history.contains_key(&id));
    }
    // The local-runtime guard tests assert exact object/counter cleanup for the
    // partial-start path; this checks both real dispatchers propagate validation.
    assert!(concurrent_parallel(&Value::array(vec![
        native_handler(|_| Ok(Value::Unit)),
        Value::Int(7)
    ]))
    .is_err());
    assert!(concurrent_race(&Value::array(vec![
        native_handler(|_| Ok(Value::Unit)),
        Value::Int(7)
    ]))
    .is_err());
}
