//! Public SQLite options and real cross-process migration serialization.
#[path = "support/sqlite_busy_gate.rs"]
mod sqlite_busy_gate;
use ntnt::interpreter::{Interpreter, Value};
use ntnt::stdlib::sqlite;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

fn opts(key: &str, value: Value) -> Value {
    Value::Map(HashMap::from([(key.into(), value)]))
}
fn call(name: &str, args: &[Value]) -> Value {
    match sqlite::init().remove(name).unwrap() {
        Value::NativeFunction { func, .. } => func(args).unwrap(),
        _ => unreachable!(),
    }
}
fn ok(value: Value) -> Value {
    match value {
        Value::EnumValue {
            enum_name,
            variant,
            mut values,
        } if enum_name == "Result" && variant == "Ok" => values.remove(0),
        other => panic!("expected Ok, got {other:?}"),
    }
}
struct Db(Value);
impl Drop for Db {
    fn drop(&mut self) {
        let _ = call("close", std::slice::from_ref(&self.0));
    }
}
fn execute(db: &Db, sql: &str) {
    ok(call(
        "execute",
        &[
            db.0.clone(),
            Value::String(sql.into()),
            Value::array(vec![]),
        ],
    ));
}
fn applied(db: &Db) -> i64 {
    let row = ok(call(
        "query_one",
        &[
            db.0.clone(),
            Value::String("SELECT count(*) AS n FROM migrations".into()),
            Value::array(vec![]),
        ],
    ));
    let Value::Map(row) = row else {
        panic!("expected row")
    };
    let Value::Int(n) = row["n"] else {
        panic!("expected count")
    };
    n
}

#[test]
fn sqlite_transaction_results_match_module_docs() {
    let db = Db(ok(call("connect", &[Value::String(":memory:".into())])));
    let conn = std::slice::from_ref(&db.0);
    for name in ["commit", "rollback"] {
        ok(call("begin", conn));
        assert!(matches!(call(name, conn), Value::Bool(true)), "{name}");
        let failure = call(name, conn);
        assert!(
            matches!(&failure, Value::EnumValue { enum_name, variant, values }
                if enum_name == "Result" && variant == "Err"
                    && matches!(values.as_slice(), [Value::String(_)])),
            "{name} without an active transaction: {failure:?}"
        );
    }

    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["docs", "std/db/sqlite"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let docs = String::from_utf8(output.stdout).unwrap();
    for name in ["commit", "rollback"] {
        let signature = format!("{name}(conn: Connection) -> Bool | Err");
        assert!(docs.contains(&signature), "missing {signature} in {docs}");
    }
}

#[test]
fn sqlite_options_interpreter_and_typechecker_accept_optional_maps() {
    let source = r#"
import { connect, begin, commit, rollback, query_one, close } from "std/db/sqlite"
let old = unwrap(connect(":memory:"))
unwrap(begin(old))
rollback(old)
close(old)
let db = unwrap(connect(":memory:", map { "busy_timeout_ms": 125 }))
unwrap(begin(db, map { "mode": "immediate" }))
rollback(db)
unwrap(begin(db, map { "mode": "exclusive" }))
commit(db)
let row = unwrap(query_one(db, "PRAGMA busy_timeout", []))
close(db)
row
"#;
    let ast = ntnt::parser::Parser::new(ntnt::lexer::Lexer::new(source).collect())
        .parse()
        .unwrap();
    let errors: Vec<_> = ntnt::typechecker::check_program(&ast, source)
        .into_iter()
        .filter(|d| d.severity == ntnt::typechecker::Severity::Error)
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    let value = Interpreter::new().eval(&ast).unwrap();
    let Value::Map(row) = value else {
        panic!("expected row, got {value:?}")
    };
    assert!(
        matches!(row.get("timeout"), Some(Value::Int(125))),
        "{row:?}"
    );
}

#[test]
fn sqlite_options_typechecker_rejects_wrong_types_and_arity() {
    for call in [
        "connect()",
        "connect(12)",
        "connect(\":memory:\", 12)",
        "connect(\":memory:\", map {}, map {})",
        "begin()",
        "begin(db, \"immediate\")",
        "begin(db, map {}, map {})",
    ] {
        let source = format!("import {{ connect, begin }} from \"std/db/sqlite\"\nlet db = unwrap(connect(\":memory:\"))\n{call}");
        let ast = ntnt::parser::Parser::new(ntnt::lexer::Lexer::new(&source).collect())
            .parse()
            .unwrap();
        let errors: Vec<_> = ntnt::typechecker::check_program(&ast, &source)
            .into_iter()
            .filter(|d| d.severity == ntnt::typechecker::Severity::Error)
            .collect();
        assert!(!errors.is_empty(), "accepted {call}");
    }
}

struct Control(BufReader<TcpStream>);
impl Control {
    fn new(stream: TcpStream) -> Self {
        // Accepted sockets may inherit the nonblocking listener flag on macOS.
        // Control reads/writes use blocking I/O with explicit timeouts.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self(BufReader::new(stream))
    }
    fn send(&mut self, message: &str) {
        writeln!(self.0.get_mut(), "{message}").unwrap();
        self.0.get_mut().flush().unwrap();
    }
    fn receive(&mut self) -> std::io::Result<String> {
        let mut line = String::new();
        if self.0.read_line(&mut line)? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "worker closed control socket",
            ));
        }
        Ok(line.trim_end().into())
    }
    fn expect(&mut self, expected: &str) {
        assert_eq!(self.receive().unwrap(), expected);
    }
}
struct Process {
    child: Child,
    output: std::fs::File,
}
impl Process {
    fn start(role: &str, path: &std::path::Path, address: std::net::SocketAddr) -> Self {
        let output = tempfile::tempfile().unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sqlite_migration_process_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("NTNT_SQLITE_MIGRATION_ROLE", role)
            .env("NTNT_SQLITE_MIGRATION_PATH", path)
            .env("NTNT_SQLITE_MIGRATION_CONTROL", address.to_string())
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output.try_clone().unwrap()))
            .spawn()
            .unwrap();
        Self { child, output }
    }
    fn finish(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.output.rewind().unwrap();
                let mut output = String::new();
                self.output.read_to_string(&mut output).unwrap();
                assert!(status.success(), "worker failed: {output}");
                return;
            }
            assert!(Instant::now() < deadline, "worker failed to terminate");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn accept(listener: &TcpListener, worker: &mut Process) -> Control {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                // BSD/macOS can inherit O_NONBLOCK from the listener. Exercise
                // that accepted-socket state on every platform, including Linux.
                stream.set_nonblocking(true).unwrap();
                return Control::new(stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if worker.child.try_wait().unwrap().is_some() {
                    worker.finish();
                    panic!("worker exited before connecting");
                }
                assert!(Instant::now() < deadline, "worker never connected");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    }
}

#[test]
fn sqlite_immediate_serializes_two_process_migration_check_and_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("migrations.db");
    {
        let setup = rusqlite::Connection::open(&path).unwrap();
        setup
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE migrations (version INTEGER PRIMARY KEY)",
            )
            .unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut holder = Process::start("holder", &path, listener.local_addr().unwrap());
    let mut first = accept(&listener, &mut holder);
    first.expect("ready holder");
    let mut contender = Process::start("contender", &path, listener.local_addr().unwrap());
    let mut second = accept(&listener, &mut contender);
    second.expect("ready contender");

    first.send("begin");
    first.expect("acquired 0");
    // The contender reports from inside its busy handler: its BEGIN IMMEDIATE
    // has found the holder's write lock, and it is the only statement the
    // contender has started, so the ledger is still unread.
    second.send("begin");
    second.expect("busy BEGIN IMMEDIATE");
    first.send("commit");
    first.expect("applied");
    // Only now does the contender's busy handler try the lock again.
    second.send("release");
    second.expect("acquired 1");
    second.expect("skipped");
    holder.finish();
    contender.finish();

    let verify = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        verify
            .query_row("SELECT count(*) FROM migrations", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        verify
            .query_row("SELECT count(*) FROM migrations WHERE version=1", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        verify
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='projects'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

/// Bounds a stalled fixture; no product wait depends on it.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// The worker's control connection. The contender's busy gate uses it too, on
/// the same thread, while `begin` waits inside SQLite.
static CONTROL: OnceLock<Mutex<Control>> = OnceLock::new();
fn control() -> MutexGuard<'static, Control> {
    CONTROL.get().expect("control connection").lock().unwrap()
}

/// The SQL of each statement the worker's connection starts (SQLITE_TRACE_STMT).
static STATEMENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" fn trace_statements(
    db: *mut rusqlite::ffi::sqlite3,
    error: *mut *mut std::ffi::c_char,
    _: *const rusqlite::ffi::sqlite3_api_routines,
) -> std::ffi::c_int {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    // SAFETY: SQLite owns this handle. The callback only installs a trace
    // callback; it never closes the handle, opens another connection or
    // changes the extension registry.
    unsafe {
        rusqlite::auto_extension::init_auto_extension(db, error, |mut conn| {
            conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(|event: TraceEvent<'_>| {
                    if let TraceEvent::Stmt(_, sql) = event {
                        STATEMENTS.lock().unwrap().push(sql.to_owned());
                    }
                }),
            )
        })
    }
}

#[test]
#[ignore = "helper runs only in the two-process parent regression"]
fn sqlite_migration_process_worker() {
    let role = std::env::var("NTNT_SQLITE_MIGRATION_ROLE").expect("worker role");
    let path = std::env::var("NTNT_SQLITE_MIGRATION_PATH").expect("worker database");
    let address = std::env::var("NTNT_SQLITE_MIGRATION_CONTROL").expect("control address");
    assert!(CONTROL
        .set(Mutex::new(Control::new(
            TcpStream::connect(address).unwrap()
        )))
        .is_ok());
    if role == "contender" {
        // SAFETY: registered once, before this process opens its connection.
        unsafe { rusqlite::auto_extension::register_auto_extension(trace_statements).unwrap() };
        // Each busy-handler wait names the statements started since `begin`
        // and waits for the parent. Its connection's 5-second budget is
        // charged one short sleep per wait, never the time spent here.
        sqlite_busy_gate::install(|| {
            let started = STATEMENTS.lock().unwrap().join("; ");
            let mut control = control();
            control.send(&format!("busy {started}"));
            // The release follows the holder's commit; only a hang stops it.
            control
                .0
                .get_ref()
                .set_read_timeout(Some(HANG_GUARD))
                .unwrap();
            control.expect("release");
        });
    }
    let db = Db(ok(call(
        "connect",
        &[
            Value::String(path),
            opts("busy_timeout_ms", Value::Int(5000)),
        ],
    )));
    control().send(&format!("ready {role}"));
    control().expect("begin");
    STATEMENTS.lock().unwrap().clear();
    ok(call(
        "begin",
        &[
            db.0.clone(),
            opts("mode", Value::String("immediate".into())),
        ],
    ));
    let count = applied(&db);
    control().send(&format!("acquired {count}"));
    if role == "holder" {
        control().expect("commit");
    }
    if count == 0 {
        // No IF NOT EXISTS: a second application of this DDL must fail the test.
        execute(&db, "CREATE TABLE projects (id INTEGER PRIMARY KEY)");
        execute(&db, "INSERT INTO migrations (version) VALUES (1)");
    }
    assert!(matches!(
        call("commit", std::slice::from_ref(&db.0)),
        Value::Bool(true)
    ));
    control().send(if count == 0 { "applied" } else { "skipped" });
}
