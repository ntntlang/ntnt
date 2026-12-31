use super::*;
use std::cell::Cell;
use std::sync::mpsc;

const HANG_GUARD: Duration = Duration::from_secs(60);

// Transfer one gate from the registering thread to just its timer. Nothing
// in the callback thread or another test can consume a pending tick.
thread_local! {
    pub(super) static NEXT: Cell<Option<Clock>> = const { Cell::new(None) };
}

pub(super) struct Clock {
    waiting: mpsc::Sender<Event>,
    ticks: mpsc::Receiver<()>,
}

#[derive(Debug, PartialEq)]
enum Event {
    Waiting(Duration),
    Stopped,
}

impl Drop for Clock {
    fn drop(&mut self) {
        // A disconnected channel alone would also accept a panicked timer.
        if !thread::panicking() {
            let _ = self.waiting.send(Event::Stopped);
        }
    }
}

pub(super) fn remaining(clock: Option<&Clock>, delay: Duration) -> Duration {
    let Some(clock) = clock else { return delay };
    clock.waiting.send(Event::Waiting(delay)).unwrap();
    clock.ticks.recv_timeout(HANG_GUARD).unwrap();
    // Deliver expiry, not a cancellation decision. The real token still
    // determines whether the timer should dispatch its callback.
    Duration::ZERO
}

fn check_cancelled_timer(kind: &str) {
    let (waiting, armed) = mpsc::channel();
    let (advance, ticks) = mpsc::channel();
    let mut interpreter = crate::interpreter::Interpreter::new();
    let source = format!(
        r#"
import {{ channel, send, {kind} }} from "std/concurrent"
let [tx, rx] = channel()
let handle = {kind}(5000, fn() {{ send(tx, 1); 42 }})
tx = None
"#
    );
    let program = crate::parser::Parser::new(crate::lexer::Lexer::new(&source).collect())
        .parse()
        .unwrap();
    NEXT.set(Some(Clock { waiting, ticks }));
    interpreter.eval(&program).unwrap();
    let handle = interpreter.get_global("handle").unwrap();
    let id = get_handle_id(&interpreter.get_global("rx").unwrap(), "RxChannel").unwrap();
    let events = RUNTIME.get_receiver_clone(id).unwrap();
    let wait = || {
        assert_eq!(
            armed.recv_timeout(HANG_GUARD).unwrap(),
            Event::Waiting(Duration::from_secs(5))
        )
    };
    wait();
    if kind == "schedule" {
        // Prove the callback can run, then cancel with the next tick pending.
        advance.send(()).unwrap();
        assert!(matches!(
            events.recv_timeout(HANG_GUARD),
            Ok(SerializedValue::Int(1))
        ));
        wait();
        assert!(matches!(
            concurrent_cancel_schedule(&handle),
            Ok(Value::Bool(true))
        ));
    } else {
        assert!(matches!(
            concurrent_cancel_task(&handle),
            Ok(Value::Bool(true))
        ));
    }
    advance.send(()).unwrap();
    // Only the callback captures still own senders. Wait for normal timer
    // exit and for all captures to drop, not a window without a message.
    assert_eq!(armed.recv_timeout(HANG_GUARD).unwrap(), Event::Stopped);
    assert!(matches!(
        events.recv_timeout(HANG_GUARD),
        Err(crossbeam::RecvTimeoutError::Disconnected)
    ));
    if kind == "after" {
        let result = concurrent_await_task(&handle).unwrap();
        assert_eq!(result.to_string(), "error: Runtime error: Task cancelled");
    }
    RUNTIME.close_channel(id);
}

#[test]
fn test_after_cancel_before_execution() {
    check_cancelled_timer("after");
}

#[test]
fn cancel_schedule_prevents_the_next_tick() {
    check_cancelled_timer("schedule");
}

#[test]
fn a_blocked_contract_warning_cannot_hold_the_next_tick() {
    let source = r#"
import { schedule, send, channel } from "std/concurrent"
let [tx, rx] = channel()
fn tick() -> Int ensures result == 20 { send(tx, 1); return 10 }
let handle = schedule(1, tick)
"#;
    let program = crate::parser::Parser::new(crate::lexer::Lexer::new(source).collect())
        .parse()
        .unwrap();
    let mut interpreter = crate::interpreter::Interpreter::new();
    // A synchronous writer cannot finish while this thread owns stderr.
    let stderr = std::io::stderr().lock();
    interpreter.eval(&program).unwrap();
    let handle = interpreter.get_global("handle").unwrap();
    let id = get_handle_id(&interpreter.get_global("rx").unwrap(), "RxChannel").unwrap();
    let events = RUNTIME.get_receiver_clone(id).unwrap();
    let first = events.recv_timeout(HANG_GUARD);
    let second = events.recv_timeout(HANG_GUARD);
    drop(stderr);
    concurrent_cancel_schedule(&handle).unwrap();
    RUNTIME.close_channel(id);
    assert!(matches!(first, Ok(SerializedValue::Int(1))));
    assert!(matches!(second, Ok(SerializedValue::Int(1))));
}
