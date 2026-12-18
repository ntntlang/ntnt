//! Real worker-process loss and restart against persistent SQLite.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[path = "support/process_gate.rs"]
mod process_gate;

struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn command(file: &Path, mode: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ntnt"));
    c.current_dir(file.parent().unwrap())
        .env_remove("NTNT_STRICT")
        .env("CLAIM_FIXTURE_MODE", mode)
        .env("CLAIM_FIXTURE_GROUP", uuid::Uuid::new_v4().to_string())
        .arg("run")
        .arg(file);
    c
}
fn wait(mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(25);
    while !condition() {
        assert!(Instant::now() < until, "recovery fixture deadline exceeded");
        std::thread::sleep(Duration::from_millis(25));
    }
}
fn record(conn: &rusqlite::Connection, id: &str) -> serde_json::Value {
    let raw: String = conn
        .query_row(
            "SELECT value FROM _kv WHERE key=?",
            [format!("jobs:data:{id}")],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}
fn fixture(dir: &Path, pause_after_effect: bool) -> (PathBuf, PathBuf, PathBuf) {
    fixture_store(dir, pause_after_effect, None)
}
fn fixture_store(
    dir: &Path,
    pause_after_effect: bool,
    store: Option<&str>,
) -> (PathBuf, PathBuf, PathBuf) {
    let file = dir.join("app.tnt");
    let db = dir.join("jobs.db");
    let effect = dir.join("effect.txt");
    let id = dir.join("id.txt");
    let quote = |p: &Path| serde_json::to_string(p.to_str().unwrap()).unwrap();
    let scope = quote(dir);
    // Worker-group control is Unix-only; Windows still runs the crash cases.
    let worker_group = if cfg!(unix) {
        r#", "worker_group": unwrap(get_env("CLAIM_FIXTURE_GROUP"))"#
    } else {
        ""
    };
    // Hold the job after its durable effect until the test kills the
    // process: nothing ever sends on a channel whose sender stays open.
    let pause = if pause_after_effect {
        "let [open, held] = channel()\n recv(held)"
    } else {
        "1"
    };
    let source = format!(
        r#"
import {{ configure_queue, enqueue, work_jobs }} from "std/jobs"
import {{ write_file, append_file }} from "std/fs"
import {{ get_env }} from "std/env"
import {{ channel, recv }} from "std/concurrent"
unwrap(configure_queue(map {{ "store": {}, "lease_seconds": 10 }}))
job Once on default (retry: 0, unique: 3600, concurrency: 1) {{
 perform() {{ unwrap(append_file({}, "effect\n"))
 {pause} }}
}}
if unwrap(get_env("CLAIM_FIXTURE_MODE")) == "seed" {{
 let id=unwrap(enqueue("Once",map {{ "scope": {scope} }}))
 unwrap(write_file({},id))
}} else {{ work_jobs(map {{ "concurrency": 1, "poll_interval": 50{worker_group} }}) }}
"#,
        store
            .map(|s| serde_json::to_string(s).unwrap())
            .unwrap_or_else(|| quote(&db)),
        quote(&effect),
        quote(&id)
    );
    std::fs::write(&file, source).unwrap();
    run_seed(&mut command(&file, "seed"), dir);
    (file, db, effect)
}
/// Run a seed program to completion. A seed that never exits (a store that
/// stops answering, say) fails the test instead of hanging it.
fn run_seed(seed: &mut Command, dir: &Path) {
    let log = dir.join(format!("seed-{}.log", uuid::Uuid::new_v4()));
    let mut child = Worker(
        seed.stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let status = process_gate::until("the seed program to exit", || child.0.try_wait().unwrap());
    assert!(status.success(), "{}", worker_log(&log));
}
fn start(file: &Path) -> Worker {
    Worker(
        command(file, "work")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    )
}
fn kill(worker: &mut Worker) {
    worker.0.kill().unwrap();
    worker.0.wait().unwrap();
}
/// The whole effect, not merely its file: the kill may follow at once.
fn effect_written(effect: &Path) -> bool {
    std::fs::read_to_string(effect).is_ok_and(|text| text == "effect\n")
}

#[test]
fn killed_unstarted_claim_is_recovered_and_executed_once() {
    let dir = tempfile::tempdir().unwrap();
    let (file, db, effect) = fixture(dir.path(), false);
    let id = std::fs::read_to_string(dir.path().join("id.txt")).unwrap();
    let conn = rusqlite::Connection::open(db).unwrap();
    // Keep the first process behind the execution-authorization write.
    conn.execute_batch("CREATE TRIGGER block_start BEFORE INSERT ON _kv WHEN NEW.key LIKE 'jobs:data:%' AND json_extract(NEW.value,'$.status')='active' BEGIN SELECT RAISE(ABORT,'hold before execution'); END").unwrap();
    let mut first = start(&file);
    wait(|| record(&conn, &id)["status"] == "claimed");
    let old_token = record(&conn, &id)["claim_token"].clone();
    kill(&mut first);
    assert!(!effect.exists(), "claimed phase must not execute the body");
    conn.execute_batch("DROP TRIGGER block_start").unwrap();
    let mut second = start(&file);
    wait(|| record(&conn, &id)["status"] == "completed");
    kill(&mut second);
    assert_ne!(record(&conn, &id)["claim_token"], old_token);
    assert_eq!(std::fs::read_to_string(&effect).unwrap(), "effect\n");
    // Completion still owns its independent uniqueness window after recovery.
    run_seed(&mut command(&file, "seed"), dir.path());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("id.txt")).unwrap(),
        id
    );
}

#[test]
fn killed_execution_becomes_unknown_without_replaying_effect() {
    let dir = tempfile::tempdir().unwrap();
    let (file, db, effect) = fixture(dir.path(), true);
    let id = std::fs::read_to_string(dir.path().join("id.txt")).unwrap();
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut first = start(&file);
    wait(|| effect_written(&effect));
    assert_eq!(record(&conn, &id)["status"], "active");
    kill(&mut first);
    let mut second = start(&file);
    wait(|| {
        assert!(effect_written(&effect), "recovery replayed the effect");
        record(&conn, &id)["status"] == "outcome_unknown"
    });
    kill(&mut second);
    assert_eq!(std::fs::read_to_string(&effect).unwrap(), "effect\n");
    let ttl: Option<i64> = conn
        .query_row(
            "SELECT expires_at FROM _kv WHERE key=?",
            [format!("jobs:data:{id}")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        ttl, None,
        "uncertain work must not expire as terminal history"
    );
    let out = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .env_remove("NTNT_STRICT")
        .env("CLAIM_FIXTURE_MODE", "work")
        .env("CLAIM_FIXTURE_GROUP", "inspect")
        .args(["jobs", "list"])
        .arg(&file)
        .args(["--status", "outcome_unknown", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(rows.as_array().unwrap().iter().any(|r| r["id"] == id));
}

/// One `Limited` slot. `first` records its effect, then holds the slot until
/// its worker is killed; `second` may start only after that lease is lost.
/// The lease cannot lapse on its own during a case, however long the runner
/// pauses: the test expires the killed owner's lease itself.
fn slot_fixture(dir: &Path, store: &str) -> PathBuf {
    let file = dir.join("slot.tnt");
    let quote = |p: &Path| serde_json::to_string(p.to_str().unwrap()).unwrap();
    let worker_group = if cfg!(unix) {
        r#", "worker_group": unwrap(get_env("CLAIM_FIXTURE_GROUP"))"#
    } else {
        ""
    };
    let source = format!(
        r#"
import {{ configure_queue, enqueue, work_jobs }} from "std/jobs"
import {{ write_file, append_file }} from "std/fs"
import {{ get_env }} from "std/env"
import {{ channel, recv }} from "std/concurrent"
unwrap(configure_queue(map {{ "store": {store}, "lease_seconds": 3600 }}))
job Limited on default (retry: 0, concurrency: 1) {{
 perform(name: String) {{
  unwrap(append_file({effect}, name + "\n"))
  if name == "first" {{
   let [open, held] = channel()
   recv(held)
  }}
 }}
}}
let mode = unwrap(get_env("CLAIM_FIXTURE_MODE"))
if mode == "work" {{
 work_jobs(map {{ "concurrency": 1, "poll_interval": 50{worker_group} }})
}} else {{
 unwrap(write_file({ids} + mode, unwrap(enqueue("Limited", map {{ "name": mode }}))))
}}
"#,
        store = serde_json::to_string(store).unwrap(),
        effect = quote(&dir.join("effect.txt")),
        ids = quote(&dir.join("id-")),
    );
    std::fs::write(&file, source).unwrap();
    file
}
fn seed_slot_job(file: &Path, name: &str) -> String {
    run_seed(&mut command(file, name), file.parent().unwrap());
    std::fs::read_to_string(file.parent().unwrap().join(format!("id-{name}"))).unwrap()
}
fn start_logged(file: &Path, log: &Path) -> Worker {
    Worker(
        command(file, "work")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(log).unwrap())
            .spawn()
            .unwrap(),
    )
}
fn worker_log(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned()
}
/// Job events are JSON lines on the worker's stderr, in the order one worker
/// thread emitted them.
fn event(log: &str, event: &str, id: &str) -> Option<serde_json::Value> {
    log.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|e| e["event"] == event && e["job_id"] == id)
}
fn has_event(log: &str, name: &str, id: &str) -> bool {
    event(log, name, id).is_some()
}
/// A killed worker's lease with its deadline moved into the past, as if it
/// had expired, plus its claim token and original deadline.
fn expired_lease(mut lease: serde_json::Value) -> (serde_json::Value, String, i64) {
    let token = lease["token"].as_str().unwrap().to_owned();
    let deadline = lease["deadline_ms"].as_i64().unwrap();
    lease["deadline_ms"] = 1.into();
    (lease, token, deadline)
}
fn due(deadline: i64, id: &str, token: &str) -> String {
    format!("jobs:lease_due:{deadline:020}:{id}:{token}")
}
fn expire_sqlite_lease(db: &Path, id: &str) {
    let mut conn = rusqlite::Connection::open(db).unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let key = format!("jobs:lease:{id}");
    let raw: String = tx
        .query_row("SELECT value FROM _kv WHERE key=?", [&key], |r| r.get(0))
        .unwrap();
    let (lease, token, deadline) = expired_lease(serde_json::from_str(&raw).unwrap());
    tx.execute(
        "UPDATE _kv SET value=? WHERE key=?",
        [lease.to_string(), key],
    )
    .unwrap();
    let moved = tx
        .execute(
            "UPDATE _kv SET key=? WHERE key=?",
            [due(1, id, &token), due(deadline, id, &token)],
        )
        .unwrap();
    assert_eq!(moved, 1, "no due-index entry for {id}");
    tx.commit().unwrap();
}
fn expire_redis_lease(conn: &mut redis::Connection, id: &str) {
    let key = format!("jobs:lease:{id}");
    let raw: String = redis::cmd("GET").arg(&key).query(conn).unwrap();
    let mut envelope: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let (lease, token, deadline) = expired_lease(envelope["v"].take());
    envelope["v"] = lease;
    let (_, moved, _, _): ((), i64, i64, i64) = redis::pipe()
        .atomic()
        .cmd("SET")
        .arg(&key)
        .arg(envelope.to_string())
        .cmd("ZREM")
        .arg("jobs:lease_due")
        .arg(due(deadline, id, &token))
        .cmd("ZADD")
        .arg("jobs:lease_due")
        .arg(1)
        .arg(due(1, id, &token))
        .cmd("DEL")
        .arg(format!("jobs:lease_auth:{id}"))
        .query(conn)
        .unwrap();
    assert_eq!(moved, 1, "no due-index entry for {id}");
}
/// A dead worker's slot. A live worker keeps refusing the second job while the
/// owner's lease lasts. Those refusals must not keep the slot: once its lease
/// is lost, recovery reports the owner and the second job runs. Neither job
/// runs twice, and the owner's ambiguous effect is never replayed.
fn dead_slot_owner_case(dir: &Path, store: &str, expire: impl FnOnce(&str)) -> (String, String) {
    let file = slot_fixture(dir, store);
    let effect = dir.join("effect.txt");
    let first = seed_slot_job(&file, "first");
    let mut owner = start_logged(&file, &dir.join("owner.log"));
    process_gate::until("the first job's effect", || {
        effect_written_by(&effect, "first\n").then_some(())
    });
    let second = seed_slot_job(&file, "second");
    let rival_log = dir.join("rival.log");
    // One worker thread, so its stderr is in program order.
    let mut rival = start_logged(&file, &rival_log);
    process_gate::until("a refused attempt while the owner runs", || {
        has_event(&worker_log(&rival_log), "job.concurrency_limited", &second).then_some(())
    });
    kill(&mut owner);
    // Nothing renews the killed owner's lease; expire it now rather than
    // waiting out its hour while the rival keeps retrying.
    expire(&first);
    process_gate::until("recovery of the owner and the second job", || {
        let log = worker_log(&rival_log);
        let recovered = log.find("; 1 need reconciliation");
        if let Some(at) = recovered {
            assert!(
                !has_event(&log[at..], "job.concurrency_limited", &second),
                "the dead owner's lease was recovered, but its slot still refused work:\n{log}"
            );
        }
        (recovered.is_some() && has_event(&log, "job.completed", &second)).then_some(())
    });
    kill(&mut rival);
    assert_eq!(
        std::fs::read_to_string(&effect).unwrap(),
        "first\nsecond\n",
        "the owner's effect was replayed or the second job did not run once"
    );
    (first, second)
}
/// Exactly these bytes: both jobs append to the same file.
fn effect_written_by(effect: &Path, text: &str) -> bool {
    std::fs::read_to_string(effect).is_ok_and(|written| written == text)
}

#[test]
fn dead_slot_owner_frees_capacity_after_lease_loss_without_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("jobs.db");
    let (first, second) = dead_slot_owner_case(dir.path(), db.to_str().unwrap(), |id| {
        expire_sqlite_lease(&db, id)
    });
    let conn = rusqlite::Connection::open(db).unwrap();
    let owner = record(&conn, &first);
    assert_eq!(owner["status"], "outcome_unknown");
    assert_eq!(owner["recovery_reason"], "execution_lease_expired");
    assert_eq!(record(&conn, &second)["status"], "completed");
}

/// A slot record the store cannot read holds every job of its type, and the
/// worker says why instead of requeueing them in silence.
#[test]
fn unreadable_slot_record_holds_its_jobs_and_reports_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("jobs.db");
    let file = slot_fixture(dir.path(), db.to_str().unwrap());
    let id = seed_slot_job(&file, "second");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO _kv(key,value,type) VALUES('jobs:concurrency:Limited:slots','corrupt','string')",
            [],
        )
        .unwrap();
    let log = dir.path().join("worker.log");
    let mut worker = start_logged(&file, &log);
    let reported = process_gate::until("the slot error", || {
        event(&worker_log(&log), "job.concurrency_error", &id)
    });
    kill(&mut worker);
    assert_eq!(reported["type"], "Limited");
    assert!(
        reported["error"]
            .as_str()
            .is_some_and(|error| error.contains("storage operation failed")),
        "{reported}"
    );
    assert!(
        !dir.path().join("effect.txt").exists(),
        "a job ran without a slot"
    );
}

#[test]
#[ignore = "requires dedicated NTNT_CLAIMS_TEST_REDIS"]
fn redis_dead_slot_owner_frees_capacity_after_lease_loss_without_replay() {
    let url = std::env::var("NTNT_CLAIMS_TEST_REDIS").expect("dedicated Redis required");
    let mut conn = redis::Client::open(url.as_str())
        .unwrap()
        .get_connection()
        .unwrap();
    // A dedicated database: earlier crash cases leave leases and slots behind.
    redis::cmd("FLUSHDB").query::<()>(&mut conn).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (first, second) =
        dead_slot_owner_case(dir.path(), &url, |id| expire_redis_lease(&mut conn, id));
    let mut record = |id: &str| -> serde_json::Value {
        let raw: String = redis::cmd("GET")
            .arg(format!("jobs:data:{id}"))
            .query(&mut conn)
            .unwrap();
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["v"].clone()
    };
    let owner = record(&first);
    assert_eq!(owner["status"], "outcome_unknown");
    assert_eq!(owner["recovery_reason"], "execution_lease_expired");
    assert_eq!(record(&second)["status"], "completed");
}

#[test]
#[ignore = "requires dedicated NTNT_CLAIMS_TEST_REDIS"]
fn redis_worker_crash_does_not_replay_recorded_effect() {
    let url = std::env::var("NTNT_CLAIMS_TEST_REDIS").expect("dedicated Redis required");
    let dir = tempfile::tempdir().unwrap();
    let (file, _, effect) = fixture_store(dir.path(), true, Some(&url));
    let id = std::fs::read_to_string(dir.path().join("id.txt")).unwrap();
    let client = redis::Client::open(url).unwrap();
    let mut conn = client.get_connection().unwrap();
    let mut status = || {
        let raw: String = redis::cmd("GET")
            .arg(format!("jobs:data:{id}"))
            .query(&mut conn)
            .unwrap();
        let data: serde_json::Value = serde_json::from_str(&raw).unwrap();
        data["v"]["status"].clone()
    };
    let mut first = start(&file);
    wait(|| effect_written(&effect));
    assert_eq!(status(), "active");
    kill(&mut first);
    let mut second = start(&file);
    wait(|| {
        assert!(effect_written(&effect), "recovery replayed the effect");
        status() == "outcome_unknown"
    });
    kill(&mut second);
    assert_eq!(std::fs::read_to_string(effect).unwrap(), "effect\n");
    let ttl: i64 = redis::cmd("PTTL")
        .arg(format!("jobs:data:{id}"))
        .query(&mut conn)
        .unwrap();
    assert_eq!(ttl, -1);
}

/// A sealed one-member batch whose job appends one effect line. The store
/// comes from the environment, so a later process can use other credentials.
fn batch_fixture(dir: &Path, store: &str) -> (PathBuf, String) {
    let file = dir.join("batch.tnt");
    let quote = |p: &Path| serde_json::to_string(p.to_str().unwrap()).unwrap();
    let worker_group = if cfg!(unix) {
        r#", "worker_group": unwrap(get_env("CLAIM_FIXTURE_GROUP"))"#
    } else {
        ""
    };
    let source = format!(
        r#"
import {{ batch, configure_queue, enqueue, seal, work_jobs }} from "std/jobs"
import {{ write_file, append_file }} from "std/fs"
import {{ get_env }} from "std/env"
unwrap(configure_queue(map {{ "store": unwrap(get_env("CLAIM_FIXTURE_STORE")), "lease_seconds": 3600 }}))
job Member on default (retry: 0) {{
 perform() {{ unwrap(append_file({effect}, "effect\n")) }}
}}
if unwrap(get_env("CLAIM_FIXTURE_MODE")) == "seed" {{
 let b = batch("probe")
 unwrap(enqueue(b, "Member", map {{ "n": 1 }}))
 unwrap(seal(b))
 unwrap(write_file({batch_id}, b["_batch_id"]))
}} else {{ work_jobs(map {{ "concurrency": 1, "poll_interval": 50{worker_group} }}) }}
"#,
        effect = quote(&dir.join("effect.txt")),
        batch_id = quote(&dir.join("batch-id.txt")),
    );
    std::fs::write(&file, source).unwrap();
    run_seed(
        command(&file, "seed").env("CLAIM_FIXTURE_STORE", store),
        dir,
    );
    let id = std::fs::read_to_string(dir.join("batch-id.txt")).unwrap();
    (file, id)
}
fn start_batch_worker(file: &Path, store: &str, log: &Path) -> Worker {
    Worker(
        command(file, "work")
            .env("CLAIM_FIXTURE_STORE", store)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(log).unwrap())
            .spawn()
            .unwrap(),
    )
}

/// Reads decoded values and key lists back from either store.
trait Durable {
    fn value(&mut self, key: &str) -> Option<serde_json::Value>;
    fn keys(&mut self, prefix: &str) -> Vec<String>;
}
impl Durable for rusqlite::Connection {
    fn value(&mut self, key: &str) -> Option<serde_json::Value> {
        use rusqlite::OptionalExtension;
        let raw: Option<String> = self
            .query_row("SELECT value FROM _kv WHERE key=?", [key], |r| r.get(0))
            .optional()
            .unwrap();
        raw.map(|raw| serde_json::from_str(&raw).unwrap())
    }
    fn keys(&mut self, prefix: &str) -> Vec<String> {
        let mut query = self
            .prepare("SELECT key FROM _kv WHERE substr(key,1,length(?1))=?1 ORDER BY key")
            .unwrap();
        let rows = query.query_map([prefix], |r| r.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }
}
impl Durable for redis::Connection {
    fn value(&mut self, key: &str) -> Option<serde_json::Value> {
        let raw: Option<String> = redis::cmd("GET").arg(key).query(self).unwrap();
        raw.map(|raw| serde_json::from_str::<serde_json::Value>(&raw).unwrap()["v"].clone())
    }
    fn keys(&mut self, prefix: &str) -> Vec<String> {
        let mut keys: Vec<String> = redis::cmd("KEYS")
            .arg(format!("{prefix}*"))
            .query(self)
            .unwrap();
        keys.retain(|key| !key.ends_with(":__type"));
        keys.sort();
        keys
    }
}

/// The blocked store rejects only the member's on_complete callback job.
/// The completed member keeps its result and accounting, with on_complete
/// owed. After the fault clears, a restarted worker publishes that callback
/// exactly once without running the member again.
fn owed_callback_survives_restart(
    dir: &Path,
    (file, batch): (PathBuf, String),
    (store, blocked): (&str, &str),
    durable: &mut dyn Durable,
    unblock: impl FnOnce(),
) {
    let effect = dir.join("effect.txt");
    let callback = format!("jobs:data:cb-{batch}-on_complete");
    let owed = format!("jobs:callback_owed:{batch}:on_complete");
    let root = format!("jobs:batch:{batch}");
    let member = durable
        .keys("jobs:data:")
        .into_iter()
        .find(|key| !key.starts_with("jobs:data:cb-"))
        .unwrap();
    let first_log = dir.join("first.log");
    let mut first = start_batch_worker(&file, blocked, &first_log);
    // The worker reports the rejected publication after its terminal commit.
    process_gate::until("the completed member and its owed callback", || {
        let deferred = worker_log(&first_log).contains("on_complete callback is owed");
        let done = durable
            .value(&member)
            .is_some_and(|job| job["status"] == "completed");
        (deferred && done && durable.value(&owed).is_some()).then_some(())
    });
    kill(&mut first);
    assert!(effect_written(&effect), "{}", worker_log(&first_log));
    assert_eq!(
        durable.value(&format!("{root}:counter:pending")),
        Some(0.into())
    );
    assert_eq!(durable.value(&format!("{root}:closed")), Some(true.into()));
    assert_eq!(
        durable.value(&callback),
        None,
        "on_complete ran while blocked"
    );
    assert_eq!(durable.value(&format!("{root}:fired:on_complete")), None);
    assert_eq!(
        durable.value(&owed).unwrap()["id"],
        format!("cb-{batch}-on_complete")
    );

    unblock();
    let second_log = dir.join("second.log");
    let mut second = start_batch_worker(&file, store, &second_log);
    process_gate::until("the recovered callback to run", || {
        let ran = durable
            .value(&callback)
            .is_some_and(|job| job["status"] == "completed");
        (ran && durable.value(&owed).is_none()).then_some(())
    });
    kill(&mut second);
    assert_eq!(std::fs::read_to_string(&effect).unwrap(), "effect\n");
    assert_eq!(durable.value(&member).unwrap()["status"], "completed");
    assert_eq!(
        durable.value(&format!("{root}:fired:on_complete")),
        Some(true.into())
    );
    assert!(durable.keys("jobs:callback_owed:").is_empty());
    let callbacks = durable.keys(&format!("jobs:data:cb-{batch}-"));
    assert!(
        callbacks.contains(&callback) && callbacks.len() <= 2,
        "{callbacks:?}"
    );
    let log = worker_log(&second_log);
    let fired = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|e| e["event"] == "batch.callback.fired" && e["callback_type"] == "on_complete")
        .count();
    assert_eq!(fired, 1, "{log}");
}

#[test]
fn owed_batch_callback_is_published_once_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("jobs.db");
    let store = db.to_str().unwrap();
    let seeded = batch_fixture(dir.path(), store);
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER block_callback BEFORE INSERT ON _kv
         WHEN NEW.key='jobs:data:cb-{}-on_complete'
         BEGIN SELECT RAISE(ABORT,'callback unavailable'); END",
        seeded.1
    ))
    .unwrap();
    let release = rusqlite::Connection::open(&db).unwrap();
    owed_callback_survives_restart(dir.path(), seeded, (store, store), &mut conn, || {
        release
            .execute_batch("DROP TRIGGER block_callback")
            .unwrap()
    });
}

/// A Redis connection whose replies are bounded, so a stalled server fails
/// the test instead of hanging an observation inside the hang guard.
fn bounded_redis(url: &str) -> redis::Connection {
    let conn = redis::Client::open(url).unwrap().get_connection().unwrap();
    conn.set_read_timeout(Some(process_gate::HANG_GUARD))
        .unwrap();
    conn.set_write_timeout(Some(process_gate::HANG_GUARD))
        .unwrap();
    conn
}
/// A temporary ACL user, deleted even when the test fails first.
struct AclUser(redis::Connection, String);
impl Drop for AclUser {
    fn drop(&mut self) {
        let _ = redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&self.1)
            .query::<i64>(&mut self.0);
    }
}

#[test]
#[ignore = "requires dedicated NTNT_CLAIMS_TEST_REDIS"]
fn redis_owed_batch_callback_is_published_once_after_restart() {
    let url = std::env::var("NTNT_CLAIMS_TEST_REDIS").expect("dedicated Redis required");
    let mut conn = bounded_redis(&url);
    redis::cmd("FLUSHDB").query::<()>(&mut conn).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let seeded = batch_fixture(dir.path(), &url);
    // The first worker may write anything except the on_complete callback
    // job: Redis checks every command in the commit before running any.
    let user = format!("ntnt-callback-{}", uuid::Uuid::new_v4());
    let writable = [
        "~jobs:[^d]*",
        "~jobs:data:[^c]*",
        "~jobs:data:c[^b]*",
        "~jobs:data:cb[^-]*",
        "~jobs:data:cb-*-on_s*",
        "~jobs:data:cb-*-on_d*",
        "~[^j]*",
        "~j[^o]*",
        "~jo[^b]*",
        "~job[^s]*",
        "~jobs[^:]*",
    ];
    let mut admin = AclUser(bounded_redis(&url), user.clone());
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&user)
        .arg("reset")
        .arg("on")
        .arg(">callback-fixture")
        .arg("~*")
        .arg("&*")
        .arg("+@all")
        .arg("-set")
        .arg(format!("(+set {})", writable.join(" ")))
        .query::<()>(&mut admin.0)
        .unwrap();
    let mut blocked = reqwest::Url::parse(&url).unwrap();
    blocked.set_username(&user).unwrap();
    blocked.set_password(Some("callback-fixture")).unwrap();
    // Only the first worker uses the restricted user; the restarted worker
    // connects as the original user.
    owed_callback_survives_restart(
        dir.path(),
        seeded,
        (&url, blocked.as_str()),
        &mut conn,
        || {},
    );
    // The on_success callback may still be queued; later cases share this database.
    redis::cmd("FLUSHDB").query::<()>(&mut conn).unwrap();
}
