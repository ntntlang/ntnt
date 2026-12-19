use super::*;
use crate::interpreter::Interpreter;
use outcome::{handler, interrupted, perform, KvIssue};

#[test]
fn contract_defer_and_unwind_do_not_erase_loss_or_taint_the_next_job() {
    let _lock = tests::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    JOB_RUNTIME.reset();
    let mut worker = Interpreter::new();
    worker.define_global("marker".into(), Value::Int(0));
    for (name, func) in [
        (
            "lost",
            (|_: &[Value]| {
                interrupted(KvIssue::ReplyLost);
                Err(IntentError::runtime_error("private detail"))
            }) as fn(&[Value]) -> Result<Value>,
        ),
        ("crash", |_| panic!("test panic")),
    ] {
        worker.define_global(
            name.into(),
            Value::NativeFunction {
                name: name.into(),
                arity: 0,
                max_arity: 0,
                func,
                requires: None,
            },
        );
    }
    for src in [
        "job ContractFault on q { perform() ensures result > 1 { let r = try { lost() }\n return 0 } }",
        "job DuringUnwind on q { perform() { defer lost()\n 1 / 0 } }",
        "job ThroughResult on q { perform() { let r = try { lost() }\n unwrap(r) } }",
        "job DuringPanic on q { perform() { defer crash()\n lost() } }",
    ] {
        let def = tests::parse_job_def(src);
        let (result, reason) = perform(|| execute_in_worker(&mut worker, &def, &HashMap::new()));
        assert!(result.is_err());
        assert_eq!(reason, Some("kv_reply_lost"), "{src}");
    }
    let plain = tests::parse_job_def(
        r#"job Plain on q { perform() { unwrap(Err("kv_reply_lost")) } on_failure(error, attempt) { marker = marker + 1
 crash() } }"#,
    );
    let (result, reason) = perform(|| execute_in_worker(&mut worker, &plain, &HashMap::new()));
    assert!(result.is_err());
    assert_eq!(reason, None);
    assert_eq!(
        handler(|| execute_on_failure_in_worker(&mut worker, &plain, "failure", 1)),
        Some("on_failure_panic")
    );
    let caught = tests::parse_job_def("job Caught on q { perform() { 1 } on_failure(e, a) { let r = try { lost() }\n return r } }");
    assert_eq!(
        handler(|| execute_on_failure_in_worker(&mut worker, &caught, "failure", 1)),
        Some("on_failure_kv_reply_lost")
    );
    let (retry, reason) = perform(|| execute_in_worker(&mut worker, &plain, &HashMap::new()));
    assert!(retry.is_err());
    assert_eq!(reason, None, "handler evidence leaked into the next body");
    let normal = tests::parse_job_def("job Next on q { perform() { 41 + marker } }");
    let (result, reason) = perform(|| execute_in_worker(&mut worker, &normal, &HashMap::new()));
    assert!(
        matches!(result, Ok(Value::Int(42))),
        "handler ran once and next invocation is clean: {result:?}"
    );
    assert_eq!(reason, None);
    JOB_RUNTIME.reset();
}
