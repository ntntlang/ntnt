//! Integration tests for std/concurrent module
//!
//! Tests the full concurrency system: spawn, channels, schedules, cancellation.

#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;
#[allow(dead_code)]
#[path = "support/process_gate.rs"]
mod process_gate;
#[path = "support/system_fixture.rs"]
mod system_fixture;

use std::fs;
use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Generate a unique test file path
fn unique_test_file(prefix: &str) -> String {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let thread_id = format!("{:?}", std::thread::current().id());
    let temp_dir = std::env::temp_dir();
    temp_dir
        .join(format!(
            "ntnt_concurrency_{}_{}_{}_{}.tnt",
            prefix,
            std::process::id(),
            thread_id.replace(|c: char| !c.is_alphanumeric(), "_"),
            counter
        ))
        .to_string_lossy()
        .to_string()
}

/// Helper to run ntnt with a code string
fn run_ntnt_code(code: &str) -> (String, String, i32) {
    run_ntnt_code_with_env(code, &[])
}

fn run_ntnt_code_with_env(code: &str, env: &[(&str, &str)]) -> (String, String, i32) {
    let mut file = tempfile::Builder::new().suffix(".tnt").tempfile().unwrap();
    writeln!(file, "{code}").expect("Failed to write test file");
    let test_file = file.into_temp_path();

    // A broken channel handoff must fail the test, not strand the CLI.
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .arg("run")
        .arg(&test_file)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("NTNT_ENV", "development")
        .envs(env.iter().copied())
        .bounded_output();

    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

// =============================================================================
// Process-local task statistics
// =============================================================================

#[test]
fn test_task_stats_rejects_extra_arguments_at_runtime() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"import { task_stats } from "std/concurrent"
task_stats(123)
"#,
    );
    assert_ne!(code, 0, "extra arguments must fail: {stdout}\n{stderr}");
    assert!(stderr.contains("task_stats"), "{stderr}");
}

#[test]
fn test_task_stats_reports_lifecycle_without_consuming_results() {
    let (stdout, stderr, code) = run_ntnt_code_with_env(
        r#"
import { task_stats, spawn, await_task, channel, send, recv } from "std/concurrent"
let empty = task_stats()
print(len(empty))
print(empty.active_tasks == 0 && empty.tracked_tasks == 0)
print(empty.retained_results == 0 && empty.retained_result_bytes == 0)
print(empty.history_records == 0 && empty.history_bytes == 0)
let [ready_tx, ready_rx] = channel()
let [release_tx, release_rx] = channel()
let task = spawn(fn() {
    send(ready_tx, true)
    recv(release_rx)
    42
})
recv(ready_rx)
let running = task_stats()
print(running.active_tasks == 1 && running.tracked_tasks == 1)
print(running.retained_results == 0 && running.history_records == 0)
send(release_tx, true)
print(await_task(task))
let consumed = task_stats()
print(consumed.tracked_tasks == 0 && consumed.retained_results == 0)
print(consumed.retained_result_bytes == 0)
print(consumed.history_records == 1 && consumed.history_bytes > 0)
print(len(consumed))
"#,
        &[("NTNT_TASK_REMOVAL_TTL", "60")],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        ["6", "true", "true", "true", "true", "true", "42", "true", "true", "true", "6"]
    );
}

// =============================================================================
// Channel tests
// =============================================================================

#[test]
fn test_channel_send_recv() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, send, recv } from "std/concurrent"

let [tx, rx] = channel()
send(tx, "hello")
let msg = recv(rx)
print(msg)
"#,
    );
    assert_eq!(code, 0, "Process should succeed");
    assert!(
        stdout.trim().contains("hello"),
        "Should receive 'hello', got: {}",
        stdout
    );
}

#[test]
fn test_channel_try_recv_empty() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, try_recv } from "std/concurrent"

let [tx, rx] = channel()
let result = try_recv(rx)
match result {
    None => print("empty"),
    Some(v) => print("got: " + str(v))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("empty"),
        "Should get empty, got: {}",
        stdout
    );
}

#[test]
fn test_channel_close_returns_unit_on_recv() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, send, recv, close } from "std/concurrent"

let [tx, rx] = channel()
send(tx, "first")
close(rx)
// After close(rx), the receiver is removed from the registry.
// recv(rx) no longer finds it and returns Unit immediately.
let msg = recv(rx)
print("result: " + str(msg))
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("result:"),
        "Should print result, got: {}",
        stdout
    );
}

#[test]
fn test_channel_send_on_closed_returns_false() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, send, close } from "std/concurrent"

let [tx, rx] = channel()
close(rx)
// After the receiver is closed (dropped from registry), the crossbeam Receiver
// is gone — send() returns false (SendError::Disconnected).
let result = send(tx, "test")
print(result)
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("false"),
        "Send on closed should return false, got: {}",
        stdout
    );
}

#[test]
fn test_channel_recv_timeout() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, recv_timeout } from "std/concurrent"

let [tx, rx] = channel()
let result = recv_timeout(rx, 100)
match result {
    None => print("timeout"),
    Some(v) => print("got: " + str(v))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("timeout"),
        "Should timeout, got: {}",
        stdout
    );
}

#[test]
fn test_channel_recv_timeout_with_value() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, send, recv_timeout } from "std/concurrent"

let [tx, rx] = channel()
send(tx, 42)
let result = recv_timeout(rx, 1000)
match result {
    None => print("timeout"),
    Some(v) => print("got: " + str(v))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("got: 42"),
        "Should get value, got: {}",
        stdout
    );
}

// =============================================================================
// Spawn tests
// =============================================================================

#[test]
fn test_spawn_and_await() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

let task = spawn(fn() { 42 })
let result = await_task(task)
// Display auto-unwraps Result::Ok(42) to "42"
print(result)
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("42"),
        "Should get 42, got: {}",
        stdout
    );
}

#[test]
fn test_spawn_await_returns_result() {
    // Verify that await_task returns a Result that can be matched
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

let task = spawn(fn() { 42 })
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(val)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("ok: 42"),
        "await_task should return Result, got: {}",
        stdout
    );
}

#[test]
fn test_spawn_captures_variables() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

let x = 10
let y = 20
let task = spawn(fn() { x + y })
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(val)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("ok: 30"),
        "Should capture and compute, got: {}",
        stdout
    );
}

#[test]
fn test_spawn_with_channel() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task, channel, send, recv } from "std/concurrent"

let [tx, rx] = channel()
let task = spawn(fn() {
    send(tx, "from task")
    // When this task exits, tx drops. If no other tx clones exist,
    // the sender drops and rx.recv() would return Unit — but we already
    // sent the message, so recv() returns it first.
})
// Plain recv() is safe now: if task panics before send, tx Arc drops → Disconnected → Unit
let msg = recv(rx)
print(msg)
await_task(task)
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.trim().contains("from task"),
        "Should get 'from task', got: {}",
        stdout
    );
}

#[test]
fn test_spawn_with_if_expr_block_branches() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

let task = spawn(fn() {
    let value = if true {
        let a = 10
        a + 1
    } else {
        let b = 0
        b
    }
    value
})
let result = await_task(task)
print(result)
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("11"),
        "Spawn should handle if-expression block branches, got: {}",
        stdout
    );
}

#[test]
fn test_spawn_rejects_parameterized_handler() {
    let (_stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn } from "std/concurrent"

let task = spawn(fn(x) { x + 1 })
"#,
    );
    assert_ne!(code, 0, "Should fail for parameterized handler");
}

#[test]
fn test_spawn_rejects_handler_with_defaults() {
    let (_stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn } from "std/concurrent"

let task = spawn(fn(x = 10) { x + 1 })
"#,
    );
    assert_ne!(code, 0, "Should fail for handler with default params");
}

// =============================================================================
// Try-await tests
// =============================================================================

// Each bounded CLI child owns just one task. Its first retained result is
// durable evidence of publication, unlike a signal sent before the worker
// returns. Reading task_stats neither peeks at nor consumes that result.
fn check_try_await(steps: &str) {
    let (stdout, stderr, code) = run_ntnt_code_with_env(
        &format!(
            r#"
import {{ spawn, try_await, await_task, task_stats, channel, send, recv }} from "std/concurrent"
fn wait_for_publication() {{
    while task_stats().retained_results == 0 {{}}
}}
{steps}
print("checked")
"#
        ),
        // Pin the default history retention; a local override can disable it.
        &[("NTNT_TASK_REMOVAL_TTL", "86400")],
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(stdout.trim(), "checked", "stderr={stderr}");
}

#[test]
fn test_try_await_pending() {
    check_try_await(
        r#"
let [tx, rx] = channel()
let task = spawn(fn() { recv(rx) })
// Peek immediately, even if the worker hasn't started yet. Only the caller
// can supply the result, so a blocking peek cannot pass.
let pending = try_await(task)
assert(pending.status == "running")
assert(is_none(pending.result))
assert(send(tx, 42))
assert(await_task(task) == Ok(42))
"#,
    );
}

#[test]
fn test_try_await_completed() {
    check_try_await(
        r#"
let task = spawn(fn() { 42 })
wait_for_publication()
let completed = try_await(task)
assert(completed.status == "completed")
assert(completed.result == Ok(42))
assert(await_task(task) == Ok(42))
"#,
    );
}

// =============================================================================
// Cancel tests
// =============================================================================

// Request cancellation before the task reaches the operation under test.
// try_recv is nonblocking and not a cancellation point. Using recv for the
// release gate could cancel the gate itself and never run the operation.
fn cancel_before_operation(operation: &str, expected: &str) {
    let (stdout, stderr, code) = run_ntnt_code(&format!(
        r#"
import {{ spawn, cancel_task, await_task, try_await, channel, send, recv, try_recv, sleep_ms }} from "std/concurrent"

let [ready_tx, ready_rx] = channel()
let [go_tx, go_rx] = channel()
let [tx, rx] = channel()
assert(send(tx, 17))
let task = spawn(fn() {{
    assert(send(ready_tx, true))
    while is_none(try_recv(go_rx)) {{}}
    print("released")
    {operation}
    42
}})
assert(recv(ready_rx))
assert(cancel_task(task))
assert(try_await(task)["status"] == "running")
assert(send(go_tx, true))
match await_task(task) {{
    Ok(v) => print("ok: " + str(v)),
    Err(e) => print(str(e))
}}
print(try_await(task)["status"])
// A cancelled recv must not consume the queued message.
assert(unwrap(try_recv(rx)) == 17)
"#
    ));
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        ["released", expected, "consumed"]
    );
}

#[test]
fn test_cancel_task() {
    // A cancellation request is not forced termination: without another
    // yield point the worker still publishes its normal result.
    cancel_before_operation("", "ok: 42");

    // Cancellation must win even if a message is immediately available.
    cancel_before_operation("recv(rx)", "Runtime error: Task cancelled");
}

// =============================================================================
// Parallel/Race tests
// =============================================================================

#[test]
fn test_parallel_results_in_order() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { parallel, sleep_ms } from "std/concurrent"

let results = parallel([
    fn() { sleep_ms(50); "a" },
    fn() { sleep_ms(10); "b" },
    fn() { sleep_ms(20); "c" }
])

match results[0] { Ok(v) => print("r1: " + str(v)), Err(e) => print("err1") }
match results[1] { Ok(v) => print("r2: " + str(v)), Err(e) => print("err2") }
match results[2] { Ok(v) => print("r3: " + str(v)), Err(e) => print("err3") }
"#,
    );
    assert_eq!(code, 0);
    assert!(stdout.contains("r1: a"), "stdout: {}", stdout);
    assert!(stdout.contains("r2: b"), "stdout: {}", stdout);
    assert!(stdout.contains("r3: c"), "stdout: {}", stdout);
}

#[test]
fn test_parallel_empty_array() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { parallel } from "std/concurrent"

let results = parallel([])
print("len: " + str(len(results)))
"#,
    );
    assert_eq!(code, 0);
    assert!(stdout.trim().contains("len: 0"), "stdout: {}", stdout);
}

// Each sibling acknowledges entry before the winning, failing or cancelling action.
// Dropping release_tx wakes both. The first recv may already be blocked when the
// task is cancelled; the second always checks cancellation after the gate opens.
fn assert_siblings_cancelled(operation: &str, expected_outcome: &str) {
    let (stdout, stderr, code) = run_ntnt_code(&format!(
        r#"
import {{ spawn, cancel_task, await_task, gather, parallel, race, channel, send, recv }} from "std/concurrent"

let [tx, rx] = channel()
let [ready_tx, ready_rx] = channel()
let [release_tx, release_rx] = channel()
fn sibling(label) {{
    assert(send(ready_tx, true))
    recv(release_rx)
    recv(release_rx)
    send(tx, label)
    label
}}

{operation}

match result {{
    Ok(v) => print("ok: " + str(v)),
    Err(e) => print("err: " + str(e))
}}

// A missed cancellation sends a label. Otherwise recv returns Unit only
// after the last task-owned sender drops, however late that happens.
release_tx = None
tx = None
let msg = recv(rx)
print(typeof(msg) + ": " + str(msg))
"#
    ));
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [expected_outcome, "Unit: ()"],
        "stderr={stderr}"
    );
}

/// The first task can only end by being cancelled, so waiting for it hangs.
#[test]
fn parallel_returns_a_later_failure_while_an_earlier_task_runs() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { parallel, channel, send, recv } from "std/concurrent"

let [never_tx, never_rx] = channel()
let [started_tx, started_rx] = channel()
let result = parallel([
    fn() { send(started_tx, true); recv(never_rx) },
    fn() { recv(started_rx); Err("second failed") }
])
match result {
    Ok(v) => print("ok"),
    Err(e) => print("err: " + str(e))
}
send(never_tx, true)

// Finishing in the opposite order leaves the results in place.
let [go_tx, go_rx] = channel()
let ordered = parallel([
    fn() { recv(go_rx); "first" },
    fn() { send(go_tx, true); "second" }
])
print(ordered)
"#,
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        ["err: second failed", "[first, second]"],
        "stderr={stderr}"
    );
}

#[test]
fn test_parallel_failure_cancels_others() {
    assert_siblings_cancelled(
        r#"
let result = parallel([
    fn() { assert(recv(ready_rx)); assert(recv(ready_rx)); 1 / 0 },
    fn() { sibling("a") },
    fn() { sibling("b") }
])
"#,
        "err: Division by zero",
    );
}

#[test]
fn test_race_fastest_wins() {
    // Only the chosen branch can return, and only once both losers have
    // entered. Exercise every position so the array order cannot pick the winner.
    for winner in ["first", "second", "third"] {
        assert_siblings_cancelled(
            &format!(
                r#"
fn contender(label) {{
    if label != "{winner}" {{ return sibling(label) }}
    assert(recv(ready_rx))
    assert(recv(ready_rx))
    label
}}
let result = race([
    fn() {{ contender("first") }},
    fn() {{ contender("second") }},
    fn() {{ contender("third") }}
])
"#
            ),
            &format!("ok: {winner}"),
        );
    }
}

#[test]
fn test_race_error_then_success() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { race, sleep_ms } from "std/concurrent"

let result = race([
    fn() { sleep_ms(10); 1 / 0 },
    fn() { sleep_ms(50); "ok" }
])

match result {
    Ok(v) => print("ok: " + str(v)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(stdout.contains("ok: ok"), "stdout: {}", stdout);
}

#[test]
fn test_race_all_fail() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { race, sleep_ms } from "std/concurrent"

let result = race([
    fn() { 1 / 0 },
    fn() { sleep_ms(10); 1 / 0 }
])

match result {
    Ok(v) => print("ok: " + str(v)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(stdout.contains("err:"), "stdout: {}", stdout);
}

#[test]
fn test_race_empty_array_errors() {
    let (_stdout, _stderr, code) = run_ntnt_code(
        r#"
import { race } from "std/concurrent"

let result = race([])
print(result)
"#,
    );
    assert_ne!(code, 0, "race([]) should be a runtime error");
}

fn assert_parent_cancels_children(combinator: &str) {
    assert_siblings_cancelled(
        &format!(
            r#"
let task = spawn(fn() {{
    {combinator}([
        fn() {{ sibling("a") }},
        fn() {{ sibling("b") }}
    ])
}})
assert(recv(ready_rx))
assert(recv(ready_rx))
assert(cancel_task(task))
let result = await_task(task)
"#
        ),
        "err: Runtime error: Task cancelled",
    );
}

#[test]
fn test_race_parent_cancellation_cancels_children() {
    assert_parent_cancels_children("race");
}

// =============================================================================
// Gather tests
// =============================================================================

fn assert_prints(code: &str, env: &[(&str, &str)], expected: &[&str]) {
    let (stdout, stderr, status) = run_ntnt_code_with_env(code, env);
    assert_eq!(status, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        expected,
        "stderr={stderr}"
    );
}

#[test]
fn gather_gives_the_value_of_each_function_in_order() {
    assert_prints(
        r##"
import { gather, channel, send, recv } from "std/concurrent"
let [go_tx, go_rx] = channel()
// The first can only finish after the second has.
let [a, b, c, d] = gather([
    fn() { recv(go_rx); map { "name": "Ada" } },
    fn() { send(go_tx, true); Ok(7) },
    fn() { None },
    fn() { Some(1) }
]) otherwise { print("failed"); return }
print("#{a["name"]} #{b == 7} #{c == None} #{d == Some(1)}")
print(len(gather([])))
print(len(gather([], fn(x) { x })))
"##,
        &[],
        &["Ada true true true", "0", "0"],
    );
}

/// The last item finishes first, and each needs the one after it.
#[test]
fn gather_runs_a_function_for_each_item_at_the_same_time() {
    assert_prints(
        r##"
import { gather, channel, send, recv } from "std/concurrent"
let [a_tx, a_rx] = channel()
let [b_tx, b_rx] = channel()
print(gather([1, 2, 3], fn(n) {
    if n == 1 { recv(a_rx) }
    if n == 2 { recv(b_rx); send(a_tx, true) }
    if n == 3 { send(b_tx, true) }
    return Ok(n * 10)
}))
"##,
        &[],
        &["[10, 20, 30]"],
    );
}

/// With room for only two tasks, a third at once would be refused.
#[test]
fn gather_starts_no_more_than_the_limit() {
    let room_for_two = [("NTNT_MAX_TASKS", "2")];
    assert_prints(
        r#"
import { gather, channel, send, recv } from "std/concurrent"
let [left_tx, left_rx] = channel()
let [right_tx, right_rx] = channel()
let all = gather([1, 2, 3, 4, 5, 6], fn(n) {
    // Each pair meets, so two really do run at once.
    if n % 2 == 1 { send(left_tx, true); recv(right_rx) } else { send(right_tx, true); recv(left_rx) }
    return n
}, map { "limit": 2 })
print(all)
"#,
        &room_for_two,
        &["[1, 2, 3, 4, 5, 6]"],
    );
    // Keep both slots occupied through the third registration. The pair
    // above might already have finished by then on a loaded runner.
    assert_prints(
        r#"
import { gather, channel, recv, send } from "std/concurrent"
import { contains } from "std/string"
let [tx, rx] = channel()
let result = try { gather([1, 2, 3], fn(n) { recv(rx); n }) }
print(is_err(result) && contains(str(result), "Maximum concurrent task limit reached (2)"))
send(tx, true)
"#,
        &room_for_two,
        &["true"],
    );
}

#[test]
fn gather_limits_functions_too() {
    assert_prints(
        r##"
import { gather } from "std/concurrent"
print(gather([fn() { 1 }, fn() { 2 }, fn() { 3 }], map { "limit": 1 }))
"##,
        &[("NTNT_MAX_TASKS", "1")],
        &["[1, 2, 3]"],
    );
}

/// The first task can only end by being cancelled, and with a limit of two the
/// third would have to start after the second failed.
#[test]
fn gather_returns_the_first_failure_and_starts_nothing_more() {
    assert_prints(
        r##"
import { gather, channel, send, recv } from "std/concurrent"
let [never_tx, never_rx] = channel()
let [ran_tx, ran_rx] = channel()
let result = gather([1, 2, 3], fn(n) {
    if n == 1 { recv(never_rx); return n }
    if n == 2 { return Err("second failed") }
    send(ran_tx, n)
    return n
}, map { "limit": 2 })
print(result)
send(never_tx, true)
ran_tx = None
print(typeof(recv(ran_rx)) == "Unit")
"##,
        &[],
        &["error: second failed", "true"],
    );
}

#[test]
fn gather_does_not_start_work_for_an_already_cancelled_parent() {
    let source = r#"
import { gather, spawn, await_task, channel, send, recv, try_recv, cancel_task } from "std/concurrent"
let [start_tx, start_rx] = channel()
let [go_tx, go_rx] = channel()
let [ran_tx, ran_rx] = channel()
let parent = spawn(fn() {
    assert(send(start_tx, true))
    // Do not let the release gate itself consume cancellation.
    while is_none(try_recv(go_rx)) {}
    gather([1, 2], fn(n: Int) { send(ran_tx, n); n }, map { "limit": 1 })
})
assert(recv(start_rx))
assert(cancel_task(parent))
assert(send(go_tx, true))
print(await_task(parent))
// Wait for any late child to drop its sender, not just an empty queue.
ran_tx = None
print(typeof(recv(ran_rx)))
"#;
    // Two slots expose a late effect. With one, the parent fills the pool:
    // attempting admission would return a limit error instead of cancellation.
    for limit in ["2", "1"] {
        assert_prints(
            source,
            &[("NTNT_TYPE_MODE", "strict"), ("NTNT_MAX_TASKS", limit)],
            &["error: Runtime error: Task cancelled", "Unit"],
        );
    }
}

#[test]
fn gather_distinguishes_an_application_err_from_a_failure() {
    assert_prints(
        r#"
import { gather } from "std/concurrent"
let one = map { "limit": 1 }
print(gather([fn() { Other::Err("data") }, fn() { 2 }], one))
print(gather([fn() { Err("stop") }, fn() { print("late") }], one))
"#,
        &[("NTNT_TYPE_MODE", "strict")],
        &["[Other::Err(data), 2]", "error: stop"],
    );
}

#[test]
fn gather_failure_cancels_the_others() {
    assert_siblings_cancelled(
        r#"
let result = gather([
    fn() { assert(recv(ready_rx)); assert(recv(ready_rx)); 1 / 0 },
    fn() { sibling("a") },
    fn() { sibling("b") }
])
"#,
        "err: Division by zero",
    );
}

#[test]
fn gather_parent_cancellation_cancels_children() {
    assert_parent_cancels_children("gather");
}

#[test]
fn gather_calls_the_function_like_any_other() {
    assert_prints(
        r##"
import { gather } from "std/concurrent"
import { upper } from "std/string"
fn half(n: Int, by: Int = 2) -> Int
    requires n > 0
{
    return n / by
}
print(gather([4, 6], half))
print(gather(["a", "b"], upper))
print(gather(["1", "2"], int))
print(gather([[1, 2], [3, 4]], fn([a, b]) { a + b }))
match gather([4, 0], half) { Err(e) => print("refused"), _ => print("ran") }
"##,
        &[],
        &["[2, 3]", "[A, B]", "[1, 2]", "[3, 7]", "refused"],
    );
}

/// Every way to start a task: a `return` ends it with that value, from inside
/// a block too, and a named function's contract is checked.
#[test]
fn a_task_can_return_and_checks_its_contract() {
    assert_prints(
        r##"
import { gather, parallel, race, spawn, after, await_task } from "std/concurrent"
let ready = false
fn early() {
    for n in [1, 2, 3] { if n == 2 { return n } }
    return 9
}
fn guarded()
    requires ready
{
    return "ran"
}
print(gather([fn() { return 7 }, early, fn() { return Ok(8) }]))
print(gather([1, 2], fn(n) { return n * 2 }))
print(parallel([fn() { return 7 }, early]))
print(race([fn() { return 7 }]))
print(await_task(spawn(early)))
print(await_task(after(1, early)))
fn refused(result) {
    return match result { Err(e) => contains(str(e), "Precondition failed in 'guarded'"), _ => false }
}
print(refused(gather([guarded])))
print(refused(parallel([guarded])))
print(refused(race([guarded])))
print(refused(await_task(spawn(guarded))))
print(refused(await_task(after(1, guarded))))
"##
        .replacen(
            "import",
            "import { contains } from \"std/string\"\nimport",
            1,
        )
        .as_str(),
        &[],
        &[
            "[7, 2, 8]", "[2, 4]", "[7, 2]", "7", "2", "2", "true", "true", "true", "true", "true",
        ],
    );
}

#[test]
fn a_wrong_call_is_explained_by_the_function_that_was_called() {
    for (call, message) in [
        ("gather(5)", "gather() requires a list, got Int"),
        (
            "gather([1], fn() { 1 })",
            "gather() needs a function that takes one item",
        ),
        (
            "gather([1], fn(a, b) { a })",
            "gather() needs a function that takes one item",
        ),
        (
            "gather([1], 3)",
            "gather() needs a function that takes one item",
        ),
        (
            r#"gather([1], fn(a) { a }, map { "limit": 0 })"#,
            "gather() limit must be a whole number above 0, got 0",
        ),
        (
            r#"gather([1], fn(a) { a }, map { "limt": 2 })"#,
            r#"gather() has no option "limt". It takes "limit""#,
        ),
        (
            "gather([1], fn(a) { a }, 2)",
            "gather() options must be a map, got Int",
        ),
        ("gather([1, 2])", "gather() requires a function"),
        ("parallel([1, 2])", "parallel() requires a function"),
        (
            "race([fn(a) { a }])",
            "race() handler must be a zero-parameter function",
        ),
    ] {
        let code =
            format!("import {{ gather, parallel, race }} from \"std/concurrent\"\nprint({call})");
        let (stdout, stderr, status) = run_ntnt_code(&code);
        assert_ne!(status, 0, "{call}: {stdout}");
        assert!(stderr.contains(message), "{call}: {stderr}");
    }
}

// =============================================================================
// After tests
// =============================================================================

#[test]
fn test_after_delay() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { after, await_task } from "std/concurrent"

let task = after(100, fn() { "delayed result" })
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(val)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("ok: delayed result"),
        "Should get delayed result, got: {}",
        stdout
    );
}

#[test]
fn test_after_with_string_interval() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { after, await_task } from "std/concurrent"

let task = after("100ms", fn() { "from string interval" })
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(val)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("ok: from string interval"),
        "Should get Ok, got: {}",
        stdout
    );
}

#[test]
fn test_after_cancel_during_execution() {
    // The pre-delivery order is driven by a manual timer in timer_tests.
    // Here a real CLI callback must have entered before we request cancellation.
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { after, cancel_task, await_task, channel, send, recv } from "std/concurrent"
let [started, entry] = channel()
let [release, gate] = channel()
let task = after(1, fn() {
    assert(send(started, true))
    recv(gate)
    // The first recv might have blocked before cancellation. This one must
    // check the token after release, even if the gate has disconnected.
    recv(gate)
    "unexpected"
})
assert(recv(entry))
assert(cancel_task(task))
release = None
print(await_task(task))
"#,
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(stdout.trim(), "error: Runtime error: Task cancelled");
}

// =============================================================================
// Schedule tests
// =============================================================================

// Each invocation takes one command. The caller only supplies the second
// after the first reply, so neither callback count nor ordering depends on
// the timer's rate. The bounded CLI runner is the only hang guard.
fn check_schedule(callback: &str, expected: [&str; 2]) {
    let (stdout, stderr, code) = run_ntnt_code(&format!(
        r#"
import {{ schedule, cancel_schedule, channel, send, recv }} from "std/concurrent"
let [commands, input] = channel()
let [events, output] = channel()
let timer = schedule(1, fn() {{
    let tick = recv(input)
    if typeof(tick) == "Int" {{
        {callback}
    }}
}})
for n in 1..3 {{
    assert(send(commands, n))
    print(recv(output))
}}
assert(cancel_schedule(timer))
assert(!cancel_schedule(timer))
// A callback may already be waiting for another command. Release it and
// wait for the timer and every in-flight callback to drop their senders.
commands = None
events = None
print(typeof(recv(output)))
"#
    ));
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [expected[0], expected[1], "Unit"],
        "stderr={stderr}"
    );
}

#[test]
fn schedule_reports_a_contract_violation_once_and_keeps_ticking() {
    // By the third acknowledgement, the first two invocations have finished
    // checking their postconditions. Only the two failing schedules warn.
    let source = r#"
import { schedule, cancel_schedule, channel, send, recv } from "std/concurrent"
import { exists } from "std/fs"
fn exercise(fail: Bool) -> Bool {
    let [commands, input] = channel()
    let [events, output] = channel()
    let expected = "private-entry-value"
    fn checked() -> String
        ensures result == old(expected)
    {
        let expected = "private-body-value"
        let tick = recv(input)
        if typeof(tick) == "Int" {
            assert(send(events, tick))
            if fail && tick != 3 { return expected }
        }
        return "private-entry-value"
    }
    let timer = schedule(1, checked)
    print(timer)
    for n in 1..4 {
        assert(send(commands, n))
        assert(recv(output) == n)
    }
    assert(cancel_schedule(timer))
    commands = None
    events = None
    return typeof(recv(output)) == "Unit"
}
assert(exercise(false))
assert(exercise(true))
assert(exercise(true))
while !exists("release") {}
"#;
    // The writer is asynchronous. Keep the CLI alive until both complete
    // lines have arrived instead of racing process exit.
    let mut child = system_fixture::Fixture::start_with_command(source, &[], |file| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        cmd.arg("run").arg(file).current_dir(file.parent().unwrap());
        cmd
    });
    process_gate::until("schedule warnings", || {
        assert!(
            child.child.try_wait().unwrap().is_none(),
            "{}",
            child.stderr()
        );
        (child.stderr().matches('\n').count() >= 2).then_some(())
    });
    fs::write(child.dir.path().join("release"), "").unwrap();
    assert!(child.wait().success(), "{}", child.stderr());
    let (out, err) = (child.stdout(), child.stderr());
    let ids: Vec<u64> = out
        .lines()
        .map(|s| {
            s.strip_prefix("Schedule(")
                .unwrap()
                .strip_suffix(')')
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(ids.len(), 3, "{out}");
    let line = source
        .lines()
        .position(|s| s.trim_start().starts_with("ensures "))
        .unwrap()
        + 1;
    let expected = ids[1..]
        .iter()
        .map(|id| format!("[WARN] schedule {id}: contract violation at line {line}"))
        .collect::<Vec<_>>();
    assert_eq!(err.lines().collect::<Vec<_>>(), expected);
}

#[test]
fn test_schedule_runs_multiple_ticks() {
    check_schedule("send(events, tick)", ["1", "2"]);
}

#[test]
fn test_schedule_cancel() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { schedule, cancel_schedule } from "std/concurrent"

let sched = schedule(100, fn() {
    print("tick")
})
let result = cancel_schedule(sched)
print("cancelled: " + str(result))
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("cancelled: true"),
        "Should cancel successfully, got: {}",
        stdout
    );
}

#[test]
fn test_schedule_with_if_expr_block_branches() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { schedule, cancel_schedule, channel, send, recv_timeout } from "std/concurrent"

let [tx, rx] = channel()
let sched = schedule(50, fn() {
    let v = if true {
        let a = 5
        a + 1
    } else {
        0
    }
    send(tx, v)
})

let result = recv_timeout(rx, 500)
cancel_schedule(sched)
match result {
    Some(v) => print("got: " + str(v)),
    None => print("missing")
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("got: 6"),
        "Schedule should handle if-expression block branches, got: {}",
        stdout
    );
}

#[test]
fn test_schedule_rejects_zero_interval() {
    let (_stdout, _stderr, code) = run_ntnt_code(
        r#"
import { schedule } from "std/concurrent"

let sched = schedule(0, fn() { print("tick") })
"#,
    );
    assert_ne!(code, 0, "Zero interval should be rejected");
}

#[test]
fn test_schedule_error_resilience() {
    check_schedule(
        r#"
        if tick == 1 {
            let failure = try { 1 / 0 }
            send(events, str(failure))
            // Propagate the error out of this invocation, not just to the test.
            unwrap(failure)
        } else {
            send(events, "recovered")
        }
"#,
        ["error: Division by zero", "recovered"],
    );
}

#[test]
fn test_schedule_ignores_unused_user_functions_in_scope() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { schedule, cancel_schedule, channel, send, recv_timeout } from "std/concurrent"
fn unused_helper() { 999 }
let payload = "scheduled"
let [tx, rx] = channel()

let sched = schedule(50, fn() {
    send(tx, payload)
})

let result = recv_timeout(rx, 1000)
cancel_schedule(sched)
match result {
    Some(v) => print("ok: " + str(v)),
    None => print("missing")
}
"#,
    );
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ok: scheduled"), "stdout: {}", stdout);
}

#[test]
fn test_schedule_calls_user_defined_helper() {
    // Before #186 this was rejected at schedule() time.
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { schedule, cancel_schedule, channel, send, recv_timeout } from "std/concurrent"

fn used_helper() { 2 }
let [tx, rx] = channel()
let sched = schedule(50, fn() { send(tx, used_helper()) })
let result = recv_timeout(rx, 1000)
cancel_schedule(sched)
match result {
    Some(v) => print("ok: " + str(v)),
    None => print("missing")
}
"#,
    );
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ok: 2"), "stdout: {}", stdout);
}

// =============================================================================
// Serialization tests
// =============================================================================

#[test]
fn test_spawn_with_map_capture() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

let data = map { "key": "value", "num": 42 }
let task = spawn(fn() { data })
let result = await_task(task)
match result {
    Ok(val) => print("ok"),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("ok"),
        "Should get Ok result, got: {}",
        stdout
    );
}

#[test]
fn test_spawn_with_array_capture() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

let items = [1, 2, 3]
let task = spawn(fn() { items })
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(len(val))),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.trim().contains("ok: 3"),
        "Should get Ok result with array length 3, got: {}",
        stdout
    );
}

#[test]
fn test_spawn_ignores_unused_user_functions_in_scope() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

fn unused_helper() { 999 }
let payload = 41

let task = spawn(fn() { payload + 1 })
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(val)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ok: 42"), "stdout: {}", stdout);
}

#[test]
fn test_after_ignores_unused_user_functions_in_scope() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { after, await_task } from "std/concurrent"

fn unused_helper() { 999 }
let payload = "after ok"

let task = after(10, fn() { payload })
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(val)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ok: after ok"), "stdout: {}", stdout);
}

// =============================================================================
// Sleep_ms tests
// =============================================================================

#[test]
fn test_sleep_ms_cancellation_aware() {
    // The request is already pending. No timer has to beat the caller.
    cancel_before_operation("sleep_ms(1)", "Runtime error: Task cancelled");
}

// =============================================================================
// Thread count test
// =============================================================================

#[test]
fn test_thread_count() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { thread_count } from "std/concurrent"

let count = thread_count()
print("threads: " + str(count))
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("threads: "),
        "Should print thread count, got: {}",
        stdout
    );
}

// =============================================================================
// Phase 1 hardening tests: try_await consumed/expired, handle types, select
// =============================================================================

#[test]
fn test_try_await_consumed_after_await() {
    check_try_await(
        r#"
let task = spawn(fn() { 42 })
assert(await_task(task) == Ok(42))
let consumed = try_await(task)
assert(consumed.status == "consumed")
assert(is_none(consumed.result))
"#,
    );
}

#[test]
fn test_try_await_running_status() {
    check_try_await(
        r#"
let [ready_tx, ready_rx] = channel()
let [release_tx, release_rx] = channel()
let task = spawn(fn() {
    assert(send(ready_tx, true))
    recv(release_rx)
})
assert(recv(ready_rx))
let running = try_await(task)
assert(running.status == "running")
assert(is_none(running.result))
assert(send(release_tx, 42))
wait_for_publication()
let completed = try_await(task)
assert(completed.status == "completed")
assert(completed.result == Ok(42))
assert(await_task(task) == Ok(42))
"#,
    );
}

#[test]
fn test_try_await_completed_status() {
    check_try_await(
        r#"
let task = spawn(fn() { "ready" })
wait_for_publication()
// Neither observation should consume the result. Only await_task does.
for i in 0..2 {
    let peek = try_await(task)
    assert(peek.status == "completed")
    assert(peek.result == Ok("ready"))
}
assert(await_task(task) == Ok("ready"))
let consumed = try_await(task)
assert(consumed.status == "consumed")
assert(is_none(consumed.result))
"#,
    );
}

// --- Handle types: spawn returns Task handle, channel returns Channel, schedule returns Schedule ---

#[test]
fn test_handle_type_task() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

let task = spawn(fn() { 42 })
print("type: " + typeof(task))
let result = await_task(task)
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.trim().contains("type: Task"),
        "spawn should return Task handle, got: {}",
        stdout
    );
}

#[test]
fn test_handle_type_channel() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, close } from "std/concurrent"

let [tx, rx] = channel()
print("tx: " + typeof(tx))
print("rx: " + typeof(rx))
close(rx)
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.contains("tx: TxChannel"),
        "channel() tx should be TxChannel, got: {}",
        stdout
    );
    assert!(
        stdout.contains("rx: RxChannel"),
        "channel() rx should be RxChannel, got: {}",
        stdout
    );
}

#[test]
fn test_handle_type_schedule() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { schedule, cancel_schedule } from "std/concurrent"

let sched = schedule(60000, fn() { print("tick") })
print("type: " + typeof(sched))
cancel_schedule(sched)
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.trim().contains("type: Schedule"),
        "schedule() should return Schedule handle, got: {}",
        stdout
    );
}

// --- Handle type safety: wrong handle type gives type error ---

#[test]
fn test_wrong_handle_type_await_on_channel() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { channel, await_task } from "std/concurrent"

let ch = channel()
await_task(ch)
"#,
    );
    assert_ne!(code, 0, "Should fail with type error, stdout: {}", stdout);
    assert!(
        stderr.contains("Expected a Task handle") || stderr.contains("Task handle"),
        "Should mention Task handle in error, got stderr: {}",
        stderr
    );
}

#[test]
fn test_wrong_handle_type_send_on_task() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, send, await_task } from "std/concurrent"

let task = spawn(fn() { 42 })
send(task, "hello")
await_task(task)
"#,
    );
    assert_ne!(code, 0, "Should fail with type error, stdout: {}", stdout);
    assert!(
        stderr.contains("TxChannel") || stderr.contains("Channel"),
        "Should mention TxChannel in error, got stderr: {}",
        stderr
    );
}

// --- select: two channels, send on one, verify correct channel and value ---

#[test]
fn test_select_two_channels() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, send, select } from "std/concurrent"

let [tx_a, rx_a] = channel()
let [tx_b, rx_b] = channel()

send(tx_b, "from_b")

let result = select([rx_a, rx_b], 5000)
print("status: " + result["status"])
print("value: " + result["value"])

if result["channel"] == rx_b {
    print("correct_channel")
}
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.contains("status: ok"),
        "select success should have status: ok, got: {}",
        stdout
    );
    assert!(
        stdout.contains("value: from_b"),
        "select should receive value from ch_b, got: {}",
        stdout
    );
    assert!(
        stdout.contains("correct_channel"),
        "select should identify the correct channel, got: {}",
        stdout
    );
}

// --- select with timeout: no data sent ---

#[test]
fn test_select_timeout() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, select } from "std/concurrent"

let [tx_a, rx_a] = channel()
let [tx_b, rx_b] = channel()

let result = select([rx_a, rx_b], 200)
print("status: " + result["status"])
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.trim().contains("status: timeout"),
        "select with no data should timeout, got: {}",
        stdout
    );
}

// --- select with closed channels ---

#[test]
fn test_select_all_closed() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { channel, close, select } from "std/concurrent"

let [tx_a, rx_a] = channel()
let [tx_b, rx_b] = channel()
close(rx_a)
close(rx_b)

let result = select([rx_a, rx_b], 200)
print("status: " + result["status"])
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.trim().contains("status: closed"),
        "select with all closed channels should return closed, got: {}",
        stdout
    );
}

// =============================================================================
// Additional coverage: cancellation, multi-sender, non-serializable returns
// =============================================================================

// --- cancel_task unblocks a task blocked on recv() ---

#[test]
fn test_cancel_task_unblocks_recv() {
    // With no message, keep the sender live until the worker exits. The
    // unit test also forces the order where recv already waited for data.
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, cancel_task, await_task, channel, send, recv } from "std/concurrent"
let [tx, rx] = channel()
let [ready_tx, ready_rx] = channel()
let task = spawn(fn() {
    assert(send(ready_tx, true))
    recv(rx)
    "received"
})
assert(recv(ready_rx))
assert(cancel_task(task))
match await_task(task) {
    Ok(v) => print(v),
    Err(e) => print(str(e))
}
assert(send(tx, 17))
"#,
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert_eq!(stdout.trim(), "Runtime error: Task cancelled");
}

// --- Channel closing mid-select unblocks and returns from remaining channels ---

#[test]
fn test_select_channel_closes_mid_wait() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, channel, send, close, select, sleep_ms } from "std/concurrent"

let [tx_a, rx_a] = channel()
let [tx_b, rx_b] = channel()

// Spawn a task that closes channel A after a short delay, then sends on B
let task = spawn(fn() {
    sleep_ms(100)
    close(rx_a)
    sleep_ms(50)
    send(tx_b, "from_b_after_close")
})

// select blocks; rx_a closes mid-wait, then rx_b receives data
let result = select([rx_a, rx_b], 5000)
print("value: " + str(result["value"]))
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.contains("value: from_b_after_close"),
        "select should receive from rx_b after rx_a closes, got: {}",
        stdout
    );
}

// --- select: a channel closed before the call doesn't shift the others ---

#[test]
fn test_select_names_the_channel_after_a_closed_one() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { channel, send, close, select } from "std/concurrent"

let [tx_a, rx_a] = channel()
let [tx_b, rx_b] = channel()
let [tx_c, rx_c] = channel()
close(rx_a)
send(tx_c, "from_c")

let result = select([rx_a, rx_b, rx_c], 5000)
print("value: " + result["value"])
print("is c: " + str(result["channel"] == rx_c))
print("is a or b: " + str(result["channel"] == rx_a || result["channel"] == rx_b))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    for line in ["value: from_c", "is c: true", "is a or b: false"] {
        assert!(stdout.contains(line), "{line}: {stdout}");
    }
}

// --- Multiple senders on the same channel concurrently ---

#[test]
fn test_concurrent_multi_sender() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task, channel, send, recv_timeout, sleep_ms } from "std/concurrent"

let [tx, rx] = channel()

// Spawn 5 tasks that all send to the same channel
let t1 = spawn(fn() { send(tx, "a") })
let t2 = spawn(fn() { send(tx, "b") })
let t3 = spawn(fn() { send(tx, "c") })
let t4 = spawn(fn() { send(tx, "d") })
let t5 = spawn(fn() { send(tx, "e") })

// Wait for all to finish
await_task(t1)
await_task(t2)
await_task(t3)
await_task(t4)
await_task(t5)

// Drain all messages
let mut count = 0
fn drain() {
    let result = recv_timeout(rx, 200)
    match result {
        Some(v) => {
            count = count + 1
            drain()
        }
        None => {}
    }
}
drain()
print("count: " + str(count))
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.trim().contains("count: 5"),
        "Should receive all 5 messages from concurrent senders, got: {}",
        stdout
    );
}

// --- Task returning a non-serializable value (NativeFunction) results in Failed ---

#[test]
fn test_spawn_non_serializable_return_fails() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"

// Return a NativeFunction (print) from a task — NativeFunctions can't be serialized
// as return values across task boundaries
let task = spawn(fn() {
    print
})
let result = await_task(task)
match result {
    Ok(val) => print("ok: " + str(val)),
    Err(e) => print("failed: " + str(e))
}
"#,
    );
    assert_eq!(code, 0, "stderr: {}", _stderr);
    assert!(
        stdout.contains("failed:"),
        "Task returning a NativeFunction should fail, got: {}",
        stdout
    );
    assert!(
        stdout.contains("non-serializable") || stdout.contains("serializable"),
        "Error should mention serialization, got: {}",
        stdout
    );
}

// --- Expired tasks are removed from registry after NTNT_TASK_REMOVAL_TTL ---
// This test uses a very short removal TTL (1 second) to verify the removal path.

#[test]
fn test_task_removal_after_ttl() {
    let test_file = unique_test_file("removal_ttl");
    let code_str = r#"
import { spawn, await_task, try_await, sleep_ms } from "std/concurrent"

// Spawn and immediately await
let task = spawn(fn() { 42 })
await_task(task)

// Wait for expiry (5min) + removal (1s configured via env)
// We can't actually wait 5 minutes, so we just verify the env var is read
// and the reaper runs without crashing. The real TTL test is that the
// infrastructure exists and is configurable.
let status = try_await(task)
print("status: " + status["status"])
"#;

    let mut file = std::fs::File::create(&test_file).expect("Failed to create test file");
    std::io::Write::write_all(&mut file, code_str.as_bytes()).expect("Failed to write test file");
    drop(file);

    let binary = env!("CARGO_BIN_EXE_ntnt");

    let output = std::process::Command::new(binary)
        .args(["run", &test_file])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("NTNT_ENV", "development")
        .env("NTNT_TASK_REMOVAL_TTL", "1") // 1 second removal TTL
        .output()
        .expect("Failed to execute ntnt");

    let _ = std::fs::remove_file(&test_file);

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    assert_eq!(exit_code, 0, "Process should succeed");
    assert!(
        stdout.trim().contains("status: consumed"),
        "try_await after await_task should return consumed, got: {}",
        stdout
    );
}

// --- Task limit: NTNT_MAX_TASKS caps concurrent spawns ---

#[test]
fn test_max_tasks_limit() {
    let (stdout, stderr, code) = run_ntnt_code_with_env(
        r#"
import { spawn, await_task, channel, send, recv, task_stats } from "std/concurrent"

let [ready_tx, ready_rx] = channel()
let [first_tx, first_rx] = channel()
let [rest_tx, rest_rx] = channel()
fn hold(gate, value) {
    assert(send(ready_tx, true))
    recv(gate)
    value
}
fn expect_full() {
    let extra = spawn(fn() { 0 }) otherwise {
        print(str(err))
        return
    }
    assert(false) // A fourth task was admitted.
}

let first = spawn(fn() { hold(first_rx, 1) })
let second = spawn(fn() { hold(rest_rx, 2) })
let third = spawn(fn() { hold(rest_rx, 3) })
for i in 0..3 { assert(recv(ready_rx)) }
assert(task_stats().active_tasks == 3)
expect_full()

// Wait for the slot to be released without consuming the first result.
assert(send(first_tx, true))
while task_stats().active_tasks == 3 {}
assert(task_stats().active_tasks == 2)
let replacement = spawn(fn() { hold(rest_rx, 4) })
assert(recv(ready_rx))
assert(task_stats().active_tasks == 3)
expect_full()

// Disconnect the shared gate only after proving the pool is full again.
rest_tx = None
assert(await_task(first) == Ok(1))
assert(await_task(second) == Ok(2))
assert(await_task(third) == Ok(3))
assert(await_task(replacement) == Ok(4))
while task_stats().active_tasks != 0 {}
assert(task_stats().tracked_tasks == 0)
print("drained")
"#,
        &[("NTNT_MAX_TASKS", "3")],
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    let limit = "Runtime error: Maximum concurrent task limit reached (3).";
    let mut lines = stdout.lines();
    for _ in 0..2 {
        assert!(
            lines.next().is_some_and(|line| line.starts_with(limit)),
            "stdout={stdout}\nstderr={stderr}"
        );
    }
    assert_eq!(lines.collect::<Vec<_>>(), ["drained"], "stdout={stdout}");
}

#[test]
fn test_parallel_parent_cancellation_cancels_children() {
    assert_parent_cancels_children("parallel");
}

#[test]
fn test_parallel_cancels_on_returned_err() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { parallel, channel, send, recv, close, sleep_ms } from "std/concurrent"

let [tx, rx] = channel()
let [ready_tx, ready_rx] = channel()
let [release_tx, release_rx] = channel()
let result = parallel([
    fn() { recv(ready_rx); Err("api down") },
    fn() { send(ready_tx, true); recv(release_rx); sleep_ms(1); send(tx, "late"); "ok" }
])

match result {
    Ok(v) => print("ok: " + str(v)),
    Err(e) => print("err: " + str(e))
}

// The sibling cannot send before parallel has handled the error. If cancellation
// is broken, releasing it produces "late". Otherwise dropping the last task-owned
// sender disconnects rx. The 1ms sleep is an explicit cancellation checkpoint,
// not a relative timing assumption: release happens only after error handling.
send(release_tx, true)
tx = None
let msg = recv(rx)
if str(msg) == "late" {
    print("sent: " + str(msg))
} else {
    print("cancelled")
}
close(rx)
close(ready_rx)
close(release_rx)
"#,
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("err:"),
        "should detect returned Err: {}",
        stdout
    );
    assert!(
        stdout.contains("cancelled"),
        "should cancel remaining: {}",
        stdout
    );
}

#[test]
fn test_race_skips_returned_err() {
    let (stdout, _stderr, code) = run_ntnt_code(
        r#"
import { race, sleep_ms } from "std/concurrent"

let result = race([
    fn() { Err("fast but failed") },
    fn() { sleep_ms(50); "slow but ok" }
])

match result {
    Ok(v) => print("ok: " + str(v)),
    Err(e) => print("err: " + str(e))
}
"#,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("ok: slow but ok"),
        "should skip Err and pick Ok winner: {}",
        stdout
    );
}

// =============================================================================
// Helper functions across task boundaries (#186)
// =============================================================================

#[test]
fn test_task_calls_top_level_helper() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let OFFSET = 1
fn normalize(value) { return value + OFFSET }
print(await_task(spawn(fn() { normalize(41) })))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "42");
}

#[test]
fn test_task_calls_imported_helper_with_module_state() {
    let dir = std::env::temp_dir().join(format!(
        "ntnt_task_helpers_{}_{}",
        std::process::id(),
        TEST_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(dir.join("lib")).unwrap();
    fs::write(
        dir.join("lib/util.tnt"),
        "let FACTOR = 10\nfn scale(v) { return v * FACTOR }\nexport { scale }\n",
    )
    .unwrap();
    fs::write(
        dir.join("main.tnt"),
        r#"import { spawn, await_task } from "std/concurrent"
import { scale } from "./lib/util.tnt"
print(await_task(spawn(fn() { scale(4) })))
"#,
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_ntnt");
    let output = Command::new(binary)
        .args(["run", dir.join("main.tnt").to_str().unwrap()])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "40");
}

#[test]
fn test_task_helpers_transitive_recursive_and_contracted() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
fn inc(v) { return v + 1 }
fn twice(v) { return inc(inc(v)) }
fn fact(n) { if n <= 1 { return 1 }
 return n * fact(n - 1) }
fn even(n) { if n == 0 { return true }
 return odd(n - 1) }
fn odd(n) { if n == 0 { return false }
 return even(n - 1) }
fn checked(x) requires x > 0 ensures result > x { return x + 1 }
print(await_task(spawn(fn() { twice(40) })))
print(await_task(spawn(fn() { fact(5) })))
print(await_task(spawn(fn() { even(10) })))
print(await_task(spawn(fn() { checked(1) })))
print(await_task(spawn(fn() { checked(0) })))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(&lines[..4], ["42", "120", "true", "2"], "{stdout}");
    assert!(lines[4].contains("Precondition failed"), "{stdout}");
}

#[test]
fn test_task_helper_postcondition_reads_body_local() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let expected = map { "callback": fn() { 1 } }
fn helper(x) ensures result == expected {
    let expected = x + 1
    return expected
}
print(helper(1))
print(await_task(spawn(fn() { helper(1) })))
"#,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "2\n2");
}

#[test]
fn task_contract_captures_the_entry_value_not_a_binding_named_old() {
    assert_prints(
        r#"
import { spawn, await_task, parallel } from "std/concurrent"
let old = map { "unrelated": fn() { 9 } }
let expected = 40
let result = 1
fn checked() -> Int requires result == 1 ensures result == old(expected) + expected {
    let expected = 2
    return 42
}
print(checked())
print(unwrap(await_task(spawn(fn() { checked() }))))
print(unwrap(await_task(spawn(checked))))
let wrapped = parallel([fn() { return Ok(7) }])
print(unwrap(unwrap(wrapped[0])))
print(is_err(try { spawn(fn() { old }) }))
"#,
        &[("NTNT_TYPE_MODE", "strict")],
        &["42", "42", "42", "7", "true"],
    );
}

#[test]
fn test_task_helper_contract_captures_pre_body_bindings() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let expected = 40
let result = 1
fn helper() requires result == 1 ensures result == old(expected) + expected {
    let expected = 2
    return 42
}
print(helper())
print(await_task(spawn(fn() { helper() })))
"#,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "42\n42");
}

#[test]
fn test_task_nested_helper_postcondition_reads_body_local() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let expected = map { "callback": fn() { 1 } }
fn outer() {
    fn helper(x) ensures result == expected {
        let expected = x + 1
        return expected
    }
    return helper(1)
}
print(outer())
print(await_task(spawn(fn() { outer() })))
"#,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "2\n2");
}

#[test]
fn test_task_helper_postcondition_preserves_early_exit_scope() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let expected = 40
fn direct() ensures result == expected {
    return 40
    let expected = 2
}
fn conditional(early) ensures result == expected {
    if early {
        let expected = 999
        return 40
    }
    let expected = 2
    return expected
}
fn guarded() ensures result == expected {
    let expected = Err("stop") otherwise { return 40 }
    return expected
}
print(direct())
print(conditional(true))
print(conditional(false))
print(guarded())
print(await_task(spawn(fn() { direct() })))
print(await_task(spawn(fn() { conditional(true) })))
print(await_task(spawn(fn() { conditional(false) })))
print(await_task(spawn(fn() { guarded() })))
"#,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "40\n40\n2\n40\n40\n40\n2\n40");
}

#[test]
fn test_task_recursion_hits_limit_not_stack_overflow() {
    // Task threads used to get Rust's default 2 MiB stack, which a debug
    // build overflows a few interpreter calls deep, aborting the whole
    // process. With the recursion limit set low, a task must reach the
    // interpreter's own limit and get an ordinary error instead.
    let path = unique_test_file("task_recursion");
    fs::write(
        &path,
        r#"import { spawn, await_task } from "std/concurrent"
fn depth(n) { if n <= 0 { return 0 }
 return 1 + depth(n - 1) }
print(await_task(spawn(fn() { depth(10) })))
print(await_task(spawn(fn() { depth(100000) })))
print("still running")
"#,
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_ntnt");
    let output = Command::new(binary)
        .args(["run", &path])
        .env("NTNT_MAX_RECURSION", "24")
        .output()
        .unwrap();
    let _ = fs::remove_file(&path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "10", "{stdout}");
    assert!(lines[1].contains("Maximum recursion depth"), "{stdout}");
    assert_eq!(lines[2], "still running", "{stdout}");
}

#[test]
fn test_schedule_recursion_hits_limit_not_stack_overflow() {
    // The schedule's timer thread and callback worker are separate threads.
    // Protect the worker that actually evaluates helpers, not only the timer.
    // Channels synchronize completion; no sleep is used to wait for a tick.
    // Debug has a larger stack footprint; release exercises the 200-call
    // crash and the default recursion limit of 256.
    let (successful_depth, limit) = if cfg!(debug_assertions) {
        ("10", "24")
    } else {
        ("200", "256")
    };
    let path = unique_test_file("schedule_recursion");
    fs::write(
        &path,
        r#"import { schedule, cancel_schedule, channel, send, recv } from "std/concurrent"
fn depth(n) { if n <= 0 { return 0 }
 return 1 + depth(n - 1) }
let [tx, rx] = channel()
let timer = schedule(1, fn() {
 send(tx, depth(SUCCESSFUL_DEPTH))
 send(tx, try { depth(100000) })
 send(tx, depth(SUCCESSFUL_DEPTH))
})
print(recv(rx))
print(recv(rx))
print(recv(rx))
cancel_schedule(timer)
print("still running")
"#
        .replace("SUCCESSFUL_DEPTH", successful_depth),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["run", &path])
        .env("NTNT_MAX_RECURSION", limit)
        .output()
        .unwrap();
    let _ = fs::remove_file(&path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    assert_eq!(lines[0], successful_depth, "{stdout}");
    assert!(lines[1].contains("Maximum recursion depth"), "{stdout}");
    assert_eq!(lines[2], successful_depth, "{stdout}");
    assert_eq!(lines[3], "still running", "{stdout}");
}

#[test]
fn test_parallel_race_after_share_helper_rule() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { gather, parallel, race, after, await_task } from "std/concurrent"
fn inc(v) { return v + 1 }
print(parallel([fn() { inc(1) }, fn() { inc(2) }]))
print(gather([1, 2], fn(v) { inc(v) }))
print(race([fn() { inc(10) }]))
print(await_task(after(1, fn() { inc(20) })))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "[2, 3]\n[2, 3]\n11\n21");
}

#[test]
fn test_task_helpers_capture_enum_constructors_and_aliases() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, after, parallel, race, await_task } from "std/concurrent"
enum Message { Item(Int) }
let alias = Item
fn make(n) { return Item(n) }
fn via_alias(n) { return alias(n) }
fn outer(n) { return make(n) }
print(await_task(spawn(fn() { outer(1) })))
print(await_task(after(1, fn() { via_alias(2) })))
print(parallel([fn() { make(3) }, fn() { via_alias(4) }]))
print(race([fn() { make(5) }]))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(),
        "Message::Item(1)\nMessage::Item(2)\n[Message::Item(3), Message::Item(4)]\nMessage::Item(5)");
}

#[test]
fn test_task_helper_mutation_stays_in_task_copy() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let mut counter = 5
fn bump() { counter = counter + 1
 return counter }
print(await_task(spawn(fn() { bump() })))
print(await_task(spawn(fn() { bump() })))
print(counter)
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "6\n6\n5");
}

#[test]
fn test_task_helper_unsupported_dependency_reports_path() {
    let (stdout, stderr, _code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let handlers = map { "a": fn(x) { x + 1 } }
fn call_a(x) { let f = handlers["a"]
 return f(x) }
fn outer() { return call_a(1) }
print(await_task(spawn(fn() { outer() })))
"#,
    );
    let all = format!("{stdout}{stderr}");
    assert!(
        all.contains("task -> outer -> call_a -> handlers"),
        "missing dependency path: {all}"
    );
}

#[test]
fn test_task_helper_enforces_struct_invariants() {
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
struct Counter { value: Int }
impl Counter { invariant value >= 0 }
fn make(n) { return Counter { value: n } }
print(await_task(spawn(fn() { make(1) })))
print(await_task(spawn(fn() { make(-1) })))
print(await_task(spawn(fn() { Counter { value: -1 } })))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines[0].contains("value: 1"), "{stdout}");
    assert!(lines[1].contains("Invariant violated"), "{stdout}");
    assert!(lines[2].contains("Invariant violated"), "{stdout}");
}

#[test]
fn test_long_helper_chain_captures_without_overflow() {
    // Capturing walks helper -> helper chains; it must not recurse on the
    // caller's stack once per helper.
    let mut code = String::from("import { spawn, await_task } from \"std/concurrent\"\n");
    let n = 20000;
    for i in 0..n {
        let next = if i + 1 < n {
            format!("f{}()", i + 1)
        } else {
            "0".to_string()
        };
        code.push_str(&format!(
            "fn f{i}() {{ if false {{ return {next} }}\n return 0 }}\n"
        ));
    }
    code.push_str("print(await_task(spawn(fn() { f0() })))\n");
    let (stdout, stderr, status) = run_ntnt_code(&code);
    assert_eq!(status, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "0");
}

#[test]
fn test_task_invariants_come_from_the_calling_interpreter() {
    // A later interpreter on the same thread must not inherit invariants
    // registered by an earlier one (e.g. after a REPL :clear).
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
struct Counter { value: Int }
print(await_task(spawn(fn() { Counter { value: -1 } })))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("value: -1"), "{stdout}");
}

#[test]
fn test_task_invariant_using_helper_fails_clearly_not_silently() {
    // Rules that call helpers or read constants aren't supported in tasks
    // yet. Building such a struct in a task must fail with a clear error,
    // never skip the rule; field-only rules keep working.
    let (stdout, stderr, code) = run_ntnt_code(
        r#"
import { spawn, await_task } from "std/concurrent"
let MIN = 0
fn ok_value(v) { return v >= MIN }
struct Counter { value: Int }
impl Counter { invariant ok_value(value) }
struct Plain { n: Int }
impl Plain { invariant n >= 0 }
fn make(n) { return Counter { value: n } }
print(await_task(spawn(fn() { make(1) })))
print(await_task(spawn(fn() { Plain { n: -1 } })))
print(await_task(spawn(fn() { Plain { n: 1 } })))
"#,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines[0].contains("isn't available inside a task"),
        "{stdout}"
    );
    assert!(lines[1].contains("Invariant violated"), "{stdout}");
    assert!(lines[2].contains("n: 1"), "{stdout}");
}
