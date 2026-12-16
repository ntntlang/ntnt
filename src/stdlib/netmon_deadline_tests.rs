//! SNMP retry and deadline tests on controlled clocks.
//!
//! Every request and reply crosses a real loopback UDP socket. The agent runs
//! on the calling thread at SNMP's own checkpoints: the last setup step before
//! a GET is sent and each receive. Only the clocks are controlled: the
//! completion clock behind `timeout_ms` and the admission clock behind the start
//! deadlines. A silent attempt still waits on the real OS receive timer, and the
//! completion clock then advances by exactly the timeout SNMP gave the socket. A
//! queued reply is read without that timer, so only the completion clock
//! decides whether the reply was in time. A paused runner changes neither.

use super::*;
use crate::interpreter::SecretValue;
use crate::system_fixture::HANG_GUARD;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

/// What the agent did at a receive checkpoint.
enum Delivery {
    /// A reply is already on its way to SNMP's socket.
    Queued,
    /// Nothing will arrive; the attempt runs out on the OS timer.
    Silent,
}

type Checkpoint = Box<dyn FnMut()>;
type ReceiveCheckpoint = Box<dyn FnMut(Duration) -> Delivery>;

struct Fixture {
    start: Instant,
    now: Cell<Instant>,
    hang_guard: Instant,
    admission: Arc<AtomicI64>,
    read_timeout: Cell<Option<Duration>>,
    sends: Cell<usize>,
    setups: Cell<usize>,
    at_setup: RefCell<Checkpoint>,
    at_receive: RefCell<ReceiveCheckpoint>,
}

tokio::task_local! {
    static FIXTURE: Fixture;
}

/// SNMP's clock for every completion deadline and its reported duration.
pub(super) fn now() -> Instant {
    FIXTURE
        .try_with(|fixture| {
            // A frozen clock cannot end a loop by itself; bound a stuck fixture.
            assert!(Instant::now() < fixture.hang_guard, "stalled SNMP fixture");
            fixture.now.get()
        })
        .unwrap_or_else(|_| Instant::now())
}

/// Put the start deadlines parsed by `snmp_get` on the admission clock.
pub(super) fn attach_admission_clock(mut guard: SendDeadline) -> SendDeadline {
    if let Ok(clock) = FIXTURE.try_with(|fixture| fixture.admission.clone()) {
        guard.test_now_ms = Some(clock);
    }
    guard
}

/// The last setup step of a GET attempt, just before the start deadlines are
/// checked and the datagram is sent.
pub(super) fn before_get_send() {
    let _ = FIXTURE.try_with(|fixture| {
        fixture.setups.set(fixture.setups.get() + 1);
        (fixture.at_setup.borrow_mut())();
    });
}

/// Count the send call itself, whether or not the datagram is delivered.
pub(super) fn send(socket: &UdpSocket, datagram: &[u8]) -> std::io::Result<usize> {
    let _ = FIXTURE.try_with(|fixture| fixture.sends.set(fixture.sends.get() + 1));
    socket.send(datagram)
}

/// Record the exact receive budget: the socket may round it when read back.
pub(super) fn set_read_timeout(socket: &UdpSocket, timeout: Duration) -> std::io::Result<()> {
    let _ = FIXTURE.try_with(|fixture| fixture.read_timeout.set(Some(timeout)));
    socket.set_read_timeout(Some(timeout))
}

/// Let the agent act at the receive checkpoint, then read as SNMP would.
pub(super) fn receive(socket: &UdpSocket, buffer: &mut [u8]) -> std::io::Result<usize> {
    let Ok((timeout, delivery)) = FIXTURE.try_with(|fixture| {
        let timeout = fixture
            .read_timeout
            .take()
            .expect("SNMP sets a receive budget before every read");
        (timeout, (fixture.at_receive.borrow_mut())(timeout))
    }) else {
        return socket.recv(buffer);
    };
    match delivery {
        Delivery::Queued => {
            // SNMP's OS timer would race loopback delivery. Wait for the queued
            // reply instead; SNMP then checks it against the completion clock.
            socket.set_read_timeout(Some(HANG_GUARD))?;
            socket.recv(buffer)
        }
        Delivery::Silent => {
            let received = socket.recv(buffer);
            let timed_out = received.as_ref().is_err_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
            });
            if timed_out {
                // The OS waited out the whole argument; so does the clock.
                advance(timeout);
            }
            received
        }
    }
}

fn advance(by: Duration) {
    FIXTURE.with(|fixture| fixture.now.set(fixture.now.get() + by));
}

fn set_admission(ms: i64) {
    FIXTURE.with(|fixture| fixture.admission.store(ms, Ordering::SeqCst));
}

struct Run<T> {
    value: T,
    sends: usize,
    setups: usize,
    /// How far the completion clock moved.
    advanced: Duration,
}

fn controlled<T>(
    admission_ms: i64,
    at_setup: impl FnMut() + 'static,
    at_receive: impl FnMut(Duration) -> Delivery + 'static,
    call: impl FnOnce() -> T,
) -> Run<T> {
    let start = Instant::now();
    let fixture = Fixture {
        start,
        now: Cell::new(start),
        hang_guard: start + HANG_GUARD,
        admission: Arc::new(AtomicI64::new(admission_ms)),
        read_timeout: Cell::new(None),
        sends: Cell::new(0),
        setups: Cell::new(0),
        at_setup: RefCell::new(Box::new(at_setup)),
        at_receive: RefCell::new(Box::new(at_receive)),
    };
    FIXTURE.sync_scope(fixture, || {
        let value = call();
        FIXTURE.with(|fixture| Run {
            value,
            sends: fixture.sends.get(),
            setups: fixture.setups.get(),
            advanced: fixture.now.get() - fixture.start,
        })
    })
}

/// A loopback agent driven from SNMP's checkpoints on the same thread.
struct Agent {
    socket: UdpSocket,
}

struct Request {
    bytes: Vec<u8>,
    peer: SocketAddr,
}

impl Agent {
    fn bind() -> Rc<Self> {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(HANG_GUARD)).unwrap();
        Rc::new(Self { socket })
    }

    fn port(&self) -> i64 {
        self.socket.local_addr().unwrap().port().into()
    }

    /// SNMP sends before its receive checkpoint, so this waits for an event.
    fn request(&self) -> Request {
        let mut buffer = [0u8; 2048];
        let (length, peer) = self
            .socket
            .recv_from(&mut buffer)
            .expect("SNMP request within the hang guard");
        Request {
            bytes: buffer[..length].to_vec(),
            peer,
        }
    }

    fn reply(&self, request: &Request) -> Delivery {
        let response = request.response();
        let sent = self.socket.send_to(&response, request.peer).unwrap();
        assert_eq!(sent, response.len());
        Delivery::Queued
    }

    /// SNMP has returned on this thread, so every send call has finished.
    fn assert_drained(&self) {
        self.socket.set_nonblocking(true).unwrap();
        let mut buffer = [0u8; 2048];
        let received = self.socket.recv_from(&mut buffer);
        assert!(
            matches!(&received, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "unexpected datagram: {received:?}"
        );
    }
}

impl Request {
    /// Offset of the PDU tag. Fixture requests stay below 128 bytes, so each
    /// length before the PDU uses the short form.
    fn pdu(&self) -> usize {
        let bytes = &self.bytes;
        assert!(bytes[0] == 0x30 && bytes[1] < 128, "{bytes:02x?}");
        let mut at = 2;
        for _ in 0..2 {
            assert!(bytes[at + 1] < 128, "{bytes:02x?}");
            at += 2 + usize::from(bytes[at + 1]);
        }
        assert!(bytes[at + 1] < 128, "{bytes:02x?}");
        at
    }

    fn pdu_tag(&self) -> u8 {
        self.bytes[self.pdu()]
    }

    /// Error status, error index and varbinds: everything after the request ID.
    fn fields_after_id(&self) -> &[u8] {
        let at = self.pdu() + 2;
        assert_eq!(self.bytes[at], 0x02, "request id must be an INTEGER");
        &self.bytes[at + 2 + usize::from(self.bytes[at + 1])..]
    }

    /// The same request as a GetResponse: its NULL varbinds are valid values.
    fn response(&self) -> Vec<u8> {
        let mut response = self.bytes.clone();
        let pdu = self.pdu();
        assert_eq!(response[pdu], 0xa0, "the fixture answers GetRequest only");
        response[pdu] = 0xa2;
        response
    }
}

const SECRET_CANARY: &str = "netmon-community-canary-never-render";
const OID: &str = "1.3.6.1.2.1.1.1.0";
const START_DEADLINE: i64 = 1_000_000;

fn auth() -> HashMap<String, Value> {
    HashMap::from([
        ("version".into(), Value::String("2c".into())),
        (
            "community".into(),
            Value::Secret(SecretValue::new("SNMP_COMMUNITY", "fixture").unwrap()),
        ),
    ])
}

fn options(agent: &Agent, timeout_ms: i64, retries: i64) -> HashMap<String, Value> {
    HashMap::from([
        ("port".into(), Value::Int(agent.port())),
        ("timeout_ms".into(), Value::Int(timeout_ms)),
        ("allow_private".into(), Value::Bool(true)),
        ("retries".into(), Value::Int(retries)),
    ])
}

fn get(opts: &HashMap<String, Value>) -> std::result::Result<HashMap<String, Value>, String> {
    snmp_get(
        "127.0.0.1",
        &auth(),
        &[Value::String(OID.into())],
        Some(opts),
    )
}

/// Run the named test again in a child: only it sees the opt-in policy flags.
fn isolated(name: &str, test: impl FnOnce()) {
    const CHILD: &str = "NTNT_SNMP_DEADLINE_FIXTURE_CHILD";
    if env::var_os(CHILD).is_some() {
        return test();
    }
    let name = format!("stdlib::netmon::deadline_tests::{name}");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture"])
        .env(CHILD, "1")
        // The fixture's environment secret provider is development-only.
        .env("NTNT_ENV", "development")
        .env("NTNT_SECRETS_PROVIDER", "env")
        .env("SNMP_TEST_COMMUNITY", SECRET_CANARY)
        .env("NTNT_NETMON_ENABLE", "1")
        .env("NTNT_NET_ALLOW_PRIVATE", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(SECRET_CANARY));
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Admission expires exactly at the last setup step: nothing is sent and no
/// retry reopens it. One millisecond earlier, the same step sends once.
#[test]
fn snmp_start_deadline_get_expiry_escapes_retries() {
    isolated("snmp_start_deadline_get_expiry_escapes_retries", || {
        for (retries, key) in [
            (0, "start_deadline_ms"),
            (3, "start_deadline_ms"),
            (0, "start_monotonic_deadline_ms"),
        ] {
            let agent = Agent::bind();
            let mut opts = options(&agent, 1_000, retries);
            opts.insert(key.into(), Value::Int(START_DEADLINE));
            let run = controlled(
                START_DEADLINE - 1,
                // Setup finishes with admission still open; expire it there.
                || set_admission(START_DEADLINE),
                |_| panic!("an expired start deadline reached the socket"),
                || get(&opts),
            );
            assert_eq!(run.value.unwrap_err(), "start_deadline_expired", "{key}");
            assert_eq!(run.setups, 1, "{key}: expiry must not be retried");
            // snmp_get returned on this thread: every sender has finished.
            assert_eq!(run.sends, 0, "{key}");
            agent.assert_drained();
        }

        // One millisecond earlier, the same boundary admits exactly one send.
        let agent = Agent::bind();
        let mut opts = options(&agent, 1_000, 3);
        opts.insert("start_deadline_ms".into(), Value::Int(START_DEADLINE));
        let replier = agent.clone();
        let run = controlled(
            START_DEADLINE - 2,
            || set_admission(START_DEADLINE - 1),
            move |_| replier.reply(&replier.request()),
            || get(&opts),
        );
        let result = run.value.unwrap();
        assert!(matches!(result.get("attempts"), Some(Value::Int(1))));
        assert_eq!((run.setups, run.sends), (1, 1));
        agent.assert_drained();

        // Malformed guards fail closed before any setup.
        for key in ["start_deadline_ms", "start_monotonic_deadline_ms"] {
            let agent = Agent::bind();
            let mut opts = options(&agent, 1_000, 0);
            opts.insert(key.into(), Value::String("bad".into()));
            let run = controlled(
                0,
                || panic!("a malformed start deadline reached setup"),
                |_| panic!("a malformed start deadline reached the socket"),
                || get(&opts),
            );
            let error = run.value.unwrap_err();
            assert!(error.contains(key), "{error}");
            assert_eq!((run.setups, run.sends), (0, 0));
            agent.assert_drained();
        }
    });
}

/// Once a request is sent, only `timeout_ms` bounds its completion, with or
/// without a start deadline that has since expired.
#[test]
fn snmp_start_deadline_in_budget_get_completes_later() {
    isolated("snmp_start_deadline_in_budget_get_completes_later", || {
        // Guarded, absent and explicit None callers keep the completion deadline.
        let guards: [&[(&str, Value)]; 4] = [
            &[("start_deadline_ms", Value::Int(START_DEADLINE))],
            &[("start_monotonic_deadline_ms", Value::Int(START_DEADLINE))],
            &[],
            &[
                ("start_deadline_ms", Value::none()),
                ("start_monotonic_deadline_ms", Value::none()),
            ],
        ];
        for guard in guards {
            // The reply lands one millisecond inside the budget, then exactly at its end.
            for (offset_ms, accepted) in [(999, true), (1_000, false)] {
                let agent = Agent::bind();
                let mut opts = options(&agent, 1_000, 0);
                opts.extend(
                    guard
                        .iter()
                        .map(|(key, value)| (key.to_string(), value.clone())),
                );
                let budgets = Rc::new(RefCell::new(Vec::new()));
                let (replier, seen) = (agent.clone(), budgets.clone());
                let run = controlled(
                    START_DEADLINE - 1,
                    || {},
                    move |budget| {
                        seen.borrow_mut().push(budget);
                        // Hold the datagram here: admission has already passed.
                        let request = replier.request();
                        // Expire admission and move completion separately.
                        set_admission(START_DEADLINE + 1);
                        advance(Duration::from_millis(offset_ms));
                        replier.reply(&request)
                    },
                    || get(&opts),
                );
                assert_eq!(
                    *budgets.borrow(),
                    [Duration::from_millis(1_000)],
                    "{guard:?}"
                );
                assert_eq!((run.setups, run.sends), (1, 1), "{guard:?}");
                assert_eq!(run.advanced, Duration::from_millis(offset_ms));
                agent.assert_drained();
                if accepted {
                    let result = run.value.unwrap();
                    assert!(matches!(result.get("attempts"), Some(Value::Int(1))));
                    assert!(matches!(result.get("duration_ms"), Some(Value::Int(999))));
                    let Some(Value::Array(values)) = result.get("values") else {
                        panic!("{result:?}");
                    };
                    assert_eq!(values.len(), 1);
                } else {
                    assert_eq!(
                        run.value.unwrap_err(),
                        "SNMP request failed after 1 bounded attempt(s): \
                         SNMP attempt timeout expired while receiving response",
                        "{guard:?}"
                    );
                }
            }
        }
    });
}

/// Acknowledge each attempt at its receive checkpoint and stay silent. Each
/// timeout moves the one shared clock by exactly the budget SNMP gave it.
fn silent_attempts<T>(
    agent: &Rc<Agent>,
    call: impl FnOnce() -> T,
) -> (Run<T>, Vec<(Duration, Request)>) {
    let attempts = Rc::new(RefCell::new(Vec::new()));
    let (listener, seen) = (agent.clone(), attempts.clone());
    let run = controlled(
        0,
        || {},
        move |budget| {
            seen.borrow_mut().push((budget, listener.request()));
            Delivery::Silent
        },
        call,
    );
    agent.assert_drained();
    (run, attempts.take())
}

/// A silent agent receives every attempt, and the attempts split one budget.
#[test]
fn snmp_get_silent_agent_uses_exact_attempts_inside_one_budget() {
    isolated(
        "snmp_get_silent_agent_uses_exact_attempts_inside_one_budget",
        || {
            let agent = Agent::bind();
            let opts = options(&agent, 200, 3);
            let (run, attempts) = silent_attempts(&agent, || get(&opts));
            let budgets: Vec<_> = attempts.iter().map(|(budget, _)| *budget).collect();
            assert_eq!(budgets, [Duration::from_millis(50); 4]);
            assert!(attempts
                .iter()
                .all(|(_, request)| request.pdu_tag() == 0xa0));
            assert_eq!((run.setups, run.sends), (4, 4));
            assert_eq!(run.advanced, Duration::from_millis(200));
            let error = run.value.unwrap_err();
            assert!(
                error.starts_with(
                    "SNMP request failed after 4 bounded attempt(s): SNMP UDP receive failed: "
                ),
                "{error}"
            );
        },
    );
}

/// The dropped first request spends only its share of the budget, so the
/// answered retry still completes inside the same 500 ms.
#[test]
fn snmp_get_retries_within_one_global_deadline() {
    isolated("snmp_get_retries_within_one_global_deadline", || {
        let agent = Agent::bind();
        let opts = options(&agent, 500, 1);
        let budgets = Rc::new(RefCell::new(Vec::new()));
        let (replier, seen) = (agent.clone(), budgets.clone());
        let run = controlled(
            0,
            || {},
            move |budget| {
                let request = replier.request();
                seen.borrow_mut().push(budget);
                // Drop the first request; answer the retry.
                if seen.borrow().len() == 1 {
                    Delivery::Silent
                } else {
                    replier.reply(&request)
                }
            },
            || get(&opts),
        );
        assert_eq!(*budgets.borrow(), [Duration::from_millis(250); 2]);
        assert_eq!((run.setups, run.sends), (2, 2));
        assert_eq!(run.advanced, Duration::from_millis(250));
        agent.assert_drained();
        let result = run.value.unwrap();
        assert!(matches!(result.get("attempts"), Some(Value::Int(2))));
        assert!(matches!(result.get("duration_ms"), Some(Value::Int(250))));
    });
}

const ROOT_CURSOR: &[u8] = &[
    0x02, 0x01, 0x00, 0x02, 0x01, 0x00, 0x30, 0x0d, 0x30, 0x0b, 0x06, 0x07, 0x2b, 0x06, 0x01, 0x02,
    0x01, 0x02, 0x02, 0x05, 0x00,
];

/// Both GETNEXT attempts for the root cursor spend exactly one global deadline.
#[test]
fn snmp_walk_retry_budget_remains_inside_one_global_deadline() {
    isolated(
        "snmp_walk_retry_budget_remains_inside_one_global_deadline",
        || {
            let agent = Agent::bind();
            let mut opts = options(&agent, 150, 1);
            opts.insert("max_results".into(), Value::Int(10));
            let (run, attempts) = silent_attempts(&agent, || {
                snmp_walk("127.0.0.1", &auth(), "1.3.6.1.2.1.2.2", Some(&opts))
            });
            let budgets: Vec<_> = attempts.iter().map(|(budget, _)| *budget).collect();
            assert_eq!(budgets, [Duration::from_millis(75); 2]);
            // Both are GETNEXT for the root cursor: 1.3.6.1.2.1.2.2 with a NULL value.
            for (_, request) in &attempts {
                assert_eq!(request.pdu_tag(), 0xa1);
                assert_eq!(request.fields_after_id(), ROOT_CURSOR);
            }
            assert_eq!(run.sends, 2);
            assert_eq!(run.advanced, Duration::from_millis(150));
            let error = run.value.unwrap_err();
            assert!(
                error.starts_with(
                    "SNMP WALK request failed after 2 bounded attempt(s): SNMP UDP receive failed: "
                ),
                "{error}"
            );
        },
    );
}

// These NTNT programs used to race a separate CLI's per-attempt timeout. Run
// the interpreter on the controlled thread instead, keeping the real secret,
// codec and UDP socket. The CLI smoke cases still live in tests/std_netmon*.
#[derive(Clone, Copy)]
enum Replies {
    RetrySucceeds,
    WrongId,
    WrongCommunity,
}

fn rejected_replies(case: Replies) {
    let attempts = match case {
        Replies::RetrySucceeds | Replies::WrongCommunity => 2,
        Replies::WrongId => 4,
    };
    let walk = matches!(case, Replies::WrongCommunity);
    let agent = Agent::bind();
    let (function, target) = if walk {
        ("snmp_walk", r#""1.3.6.1.2.1.2.2""#)
    } else {
        ("snmp_get", r#"["1.3.6.1.2.1.1.1.0", "1.3.6.1.2.1.1.5.0"]"#)
    };
    let source = format!(
        r#"
import {{ require_secret }} from "std/secrets"
import {{ {function} }} from "std/netmon"
let auth = map {{ "version": "2c", "community": require_secret("SNMP_TEST_COMMUNITY") }}
let result = {function}("127.0.0.1", auth, {target}, map {{
  "port": {}, "timeout_ms": 500, "allow_private": true, "retries": {}
}})
let message = match result {{
    Ok(data) => data["attempts"],
    Err(error) => "ERR: " + error
}}
print(message)
message
"#,
        agent.port(),
        attempts - 1
    );
    let program = crate::parser::Parser::new(crate::lexer::Lexer::new(&source).collect())
        .parse()
        .unwrap();
    let last_id = Rc::new(Cell::new(None));
    let seen = last_id.clone();
    let peer = agent.clone();
    let mut count = 0;
    let run = controlled(
        0,
        || {},
        move |_| {
            let request = peer.request();
            count += 1;
            assert!(count <= attempts);
            let pdu = request.pdu();
            let mut response = request.bytes.clone();
            assert!(response[..pdu].ends_with(SECRET_CANARY.as_bytes()));
            if walk {
                assert_eq!(request.pdu_tag(), 0xa1);
                assert_eq!(request.fields_after_id(), ROOT_CURSOR);
                // Reject the community without changing the length of the message.
                response[pdu - 1] ^= 1;
            } else {
                assert_eq!(request.pdu_tag(), 0xa0);
                if !matches!(case, Replies::RetrySucceeds) || count != attempts {
                    // Flip just the low bit of the non-negative request ID. The
                    // returned error must identify the last request, not an earlier one.
                    let start = pdu + 4;
                    let end = start + usize::from(response[start - 1]);
                    let id = response[start..end]
                        .iter()
                        .fold(0_i64, |id, b| (id << 8) | i64::from(*b));
                    seen.set(Some(id));
                    response[end - 1] ^= 1;
                }
            }
            response[pdu] = 0xa2;
            let sent = peer.socket.send_to(&response, request.peer).unwrap();
            assert_eq!(sent, response.len());
            Delivery::Queued
        },
        || {
            crate::interpreter::Interpreter::new()
                .eval(&program)
                .unwrap()
        },
    );
    assert_eq!(run.sends, attempts);
    agent.assert_drained();
    let expected = if matches!(case, Replies::RetrySucceeds) {
        attempts.to_string()
    } else if walk {
        "ERR: SNMP WALK request failed after 2 bounded attempt(s): SNMP response community mismatch"
            .into()
    } else {
        let expected = last_id.get().unwrap();
        format!("ERR: SNMP request failed after 4 bounded attempt(s): SNMP response request id mismatch: expected {expected}, got {}", expected ^ 1)
    };
    assert_eq!(run.value.to_string(), expected);
}

#[test]
fn snmp_get_reports_a_retry_after_a_rejected_reply() {
    isolated("snmp_get_reports_a_retry_after_a_rejected_reply", || {
        rejected_replies(Replies::RetrySucceeds)
    });
}

#[test]
fn snmp_get_reports_every_rejected_attempt() {
    isolated("snmp_get_reports_every_rejected_attempt", || {
        rejected_replies(Replies::WrongId)
    });
}

#[test]
fn snmp_walk_retries_the_same_cursor_after_rejected_replies() {
    isolated(
        "snmp_walk_retries_the_same_cursor_after_rejected_replies",
        || rejected_replies(Replies::WrongCommunity),
    );
}
