//! Integration tests for the first std/netmon SNMP slice.
//!
//! Retry and deadline budgets are tested on a controlled clock in
//! `src/stdlib/netmon_deadline_tests.rs`. Here the CLI runs against a real UDP
//! agent whose requests and replies are gated by the test, so each attempt ends
//! on an agent event rather than on a race with the clock.

#[path = "support/system_fixture.rs"]
mod system_fixture;

use std::fs;
use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::ops::Range;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use system_fixture::HANG_GUARD;

const SECRET_CANARY: &str = "netmon-community-canary-never-render";
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_test_file(prefix: &str) -> String {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!(
            "ntnt_std_netmon_{prefix}_{}_{}.tnt",
            std::process::id(),
            counter
        ))
        .to_string_lossy()
        .to_string()
}

fn ntnt_binary() -> &'static str {
    env!("CARGO_BIN_EXE_ntnt")
}

fn run_ntnt_code(code: &str, envs: &[(&str, &str)]) -> (String, String, i32) {
    let test_file = unique_test_file("test");
    let mut file = fs::File::create(&test_file).expect("create test source");
    writeln!(file, "{code}").expect("write test source");
    drop(file);

    let mut command = Command::new(ntnt_binary());
    command
        .args(["run", &test_file])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("NTNT_ENV", "development")
        .env("APP_ENV", "development")
        .env("NTNT_SECRETS_PROVIDER", "env")
        .env_remove("NTNT_NETMON_ENABLE")
        .env_remove("NTNT_NET_ALLOW_PRIVATE")
        .env_remove("NTNT_TYPE_MODE")
        .env_remove("NTNT_LINT_MODE")
        .env_remove("NTNT_STRICT")
        .env_remove("NTNT_OOB_MODE");
    for (key, value) in envs {
        command.env(key, value);
    }
    let output = command.output().expect("run ntnt");
    let _ = fs::remove_file(test_file);
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

fn read_ber_length(bytes: &[u8], offset: &mut usize) -> Option<usize> {
    let first = *bytes.get(*offset)?;
    *offset += 1;
    if first & 0x80 == 0 {
        return Some(usize::from(first));
    }
    let count = usize::from(first & 0x7f);
    if count == 0 || count > std::mem::size_of::<usize>() {
        return None;
    }
    let mut length = 0usize;
    for _ in 0..count {
        length = length.checked_mul(256)?;
        length = length.checked_add(usize::from(*bytes.get(*offset)?))?;
        *offset += 1;
    }
    Some(length)
}

fn read_tlv(bytes: &[u8], offset: &mut usize) -> Option<(u8, usize, Range<usize>)> {
    let tag_offset = *offset;
    let tag = *bytes.get(*offset)?;
    *offset += 1;
    let length = read_ber_length(bytes, offset)?;
    let start = *offset;
    let end = start.checked_add(length)?;
    if end > bytes.len() {
        return None;
    }
    *offset = end;
    Some((tag, tag_offset, start..end))
}

struct RequestLayout {
    pdu_tag_offset: usize,
    version_value_offset: usize,
    request_id: Range<usize>,
    error_index_value_offset: usize,
}

fn inspect_get_request(bytes: &[u8]) -> Option<RequestLayout> {
    let mut root_offset = 0;
    let (outer_tag, _, outer) = read_tlv(bytes, &mut root_offset)?;
    if outer_tag != 0x30 || root_offset != bytes.len() {
        return None;
    }

    let mut message_offset = outer.start;
    let (version_tag, _, version) = read_tlv(bytes, &mut message_offset)?;
    if version_tag != 0x02 || bytes[version.clone()] != [1] {
        return None;
    }
    let (community_tag, _, community) = read_tlv(bytes, &mut message_offset)?;
    if community_tag != 0x04 || &bytes[community] != SECRET_CANARY.as_bytes() {
        return None;
    }
    let (pdu_tag, pdu_tag_offset, pdu) = read_tlv(bytes, &mut message_offset)?;
    if pdu_tag != 0xa0 || message_offset != outer.end {
        return None;
    }

    let mut pdu_offset = pdu.start;
    let (request_id_tag, _, request_id) = read_tlv(bytes, &mut pdu_offset)?;
    let (error_status_tag, _, error_status) = read_tlv(bytes, &mut pdu_offset)?;
    let (error_index_tag, _, error_index) = read_tlv(bytes, &mut pdu_offset)?;
    let (varbind_list_tag, _, varbind_list) = read_tlv(bytes, &mut pdu_offset)?;
    if request_id_tag != 0x02
        || request_id.is_empty()
        || error_status_tag != 0x02
        || bytes[error_status] != [0]
        || error_index_tag != 0x02
        || bytes[error_index.clone()] != [0]
        || varbind_list_tag != 0x30
        || pdu_offset != pdu.end
    {
        return None;
    }

    let mut varbind_offset = varbind_list.start;
    let mut count = 0;
    while varbind_offset < varbind_list.end {
        let (varbind_tag, _, varbind) = read_tlv(bytes, &mut varbind_offset)?;
        if varbind_tag != 0x30 {
            return None;
        }
        let mut field_offset = varbind.start;
        let (oid_tag, _, oid) = read_tlv(bytes, &mut field_offset)?;
        let (value_tag, _, value) = read_tlv(bytes, &mut field_offset)?;
        if oid_tag != 0x06
            || oid.is_empty()
            || value_tag != 0x05
            || !value.is_empty()
            || field_offset != varbind.end
        {
            return None;
        }
        count += 1;
    }
    if count == 0 || varbind_offset != varbind_list.end {
        return None;
    }

    Some(RequestLayout {
        pdu_tag_offset,
        version_value_offset: version.start,
        request_id,
        error_index_value_offset: error_index.start,
    })
}

fn validated_response(request: &[u8]) -> Option<Vec<u8>> {
    let layout = inspect_get_request(request)?;
    let mut response = request.to_vec();
    response[layout.pdu_tag_offset] = 0xa2;
    Some(response)
}

fn ber_integer(bytes: &[u8]) -> i64 {
    let sign = if bytes[0] & 0x80 == 0 { 0 } else { -1 };
    bytes
        .iter()
        .fold(sign, |value, byte| (value << 8) | i64::from(*byte))
}

fn request_id(request: &[u8]) -> i64 {
    let layout = inspect_get_request(request).expect("valid GetRequest");
    ber_integer(&request[layout.request_id])
}

/// A well-formed response to another request ID, returned with that ID. SNMP
/// rejects it at once, so the attempt ends on an agent event, not on its timer.
fn stale_response(request: &[u8]) -> (Vec<u8>, i64) {
    let layout = inspect_get_request(request).expect("valid GetRequest");
    let mut response = validated_response(request).expect("valid GetRequest");
    // Flip the lowest bit of the last byte: same length, sign and minimal form.
    response[layout.request_id.end - 1] ^= 1;
    let id = ber_integer(&response[layout.request_id]);
    (response, id)
}

/// A loopback SNMP agent with request and reply gates. A request waits until
/// the test takes it, and a reply leaves only when the test sends one. Waits are
/// bounded by the shared hang guard alone, so neither a slow CLI launch nor a
/// paused runner can make the agent give up.
struct Agent {
    socket: UdpSocket,
}

struct Request {
    bytes: Vec<u8>,
    peer: SocketAddr,
}

impl Agent {
    fn bind() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind mock SNMP agent");
        socket
            .set_read_timeout(Some(HANG_GUARD))
            .expect("set agent hang guard");
        Self { socket }
    }

    fn port(&self) -> u16 {
        self.socket.local_addr().expect("agent address").port()
    }

    fn request(&self) -> Request {
        let mut buffer = [0u8; 65_535];
        loop {
            match self.socket.recv_from(&mut buffer) {
                Ok((length, peer)) => {
                    return Request {
                        bytes: buffer[..length].to_vec(),
                        peer,
                    }
                }
                // Windows reports ICMP for an earlier reply here; it is not a request.
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                Err(error) => panic!("no SNMP request within the hang guard: {error}"),
            }
        }
    }

    fn reply(&self, request: &Request, response: &[u8]) {
        let sent = self
            .socket
            .send_to(response, request.peer)
            .expect("send SNMP reply");
        assert_eq!(sent, response.len());
    }

    /// Call after the CLI has exited: fail on any request the test did not take.
    fn assert_no_other_request(&self) {
        self.socket
            .set_nonblocking(true)
            .expect("nonblocking agent");
        let mut buffer = [0u8; 65_535];
        loop {
            match self.socket.recv_from(&mut buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("unexpected SNMP request: {other:?}"),
            }
        }
    }
}

#[derive(Clone, Copy)]
enum AgentBehavior {
    Respond,
    /// The reply never leaves the agent: it is held past the CLI's deadline.
    Hold,
    MismatchedOid,
    WrongVersion,
    TrailingBytes,
    OversizedResponse,
    NonzeroSuccessIndex,
}

/// Answer one request on a thread while the test runs the CLI to completion.
fn start_mock_snmp_agent(behavior: AgentBehavior) -> (u16, std::thread::JoinHandle<usize>) {
    let agent = Agent::bind();
    let port = agent.port();
    let handle = std::thread::spawn(move || {
        let request = agent.request();
        let Some(mut response) = validated_response(&request.bytes) else {
            return 1;
        };
        match behavior {
            AgentBehavior::Hold => return 1,
            AgentBehavior::MismatchedOid => {
                let encoded_oid = [0x2b, 0x06, 0x01, 0x02, 0x01, 0x01, 0x01, 0x00];
                let Some(offset) = response
                    .windows(encoded_oid.len())
                    .position(|window| window == encoded_oid)
                else {
                    return 1;
                };
                response[offset + encoded_oid.len() - 1] = 0x01;
            }
            AgentBehavior::WrongVersion => {
                let layout = inspect_get_request(&request.bytes).expect("validated layout");
                response[layout.version_value_offset] = 0;
            }
            AgentBehavior::TrailingBytes => response.push(0),
            AgentBehavior::OversizedResponse => response = vec![0; 8 * 1024 + 1],
            AgentBehavior::NonzeroSuccessIndex => {
                let layout = inspect_get_request(&request.bytes).expect("validated layout");
                response[layout.error_index_value_offset] = 1;
            }
            AgentBehavior::Respond => {}
        }
        agent.reply(&request, &response);
        1
    });
    (port, handle)
}

/// The CLI runs on its own thread while the test drives the agent's gates.
struct Cli(mpsc::Receiver<(String, String, i32)>);

impl Cli {
    fn spawn(code: String) -> Self {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(run_ntnt_code(&code, &enabled_env()));
        });
        Self(receiver)
    }

    fn finish(self) -> (String, String, i32) {
        self.0
            .recv_timeout(HANG_GUARD)
            .expect("ntnt CLI exits within the hang guard")
    }
}

fn snmp_source(port: u16, timeout_ms: u64, retries: u64, body: &str) -> String {
    format!(
        r#"
import {{ require_secret }} from "std/secrets"
import {{ snmp_get }} from "std/netmon"

let auth = map {{
    "version": "2c",
    "community": require_secret("SNMP_TEST_COMMUNITY")
}}
match snmp_get(
    "127.0.0.1",
    auth,
    ["1.3.6.1.2.1.1.1.0", "1.3.6.1.2.1.1.5.0"],
    map {{
        "port": {port},
        "timeout_ms": {timeout_ms},
        "retries": {retries},
        "allow_private": true
    }}
) {{
    Ok(result) => {{ {body} }},
    Err(error) => print("ERR: " + error)
}}
"#
    )
}

fn enabled_env() -> [(&'static str, &'static str); 3] {
    [
        ("SNMP_TEST_COMMUNITY", SECRET_CANARY),
        ("NTNT_NETMON_ENABLE", "1"),
        ("NTNT_NET_ALLOW_PRIVATE", "1"),
    ]
}

#[test]
fn snmp_get_uses_opaque_secret_and_normalizes_a_real_udp_response() {
    let (port, agent) = start_mock_snmp_agent(AgentBehavior::Respond);
    let source = snmp_source(
        port,
        1_000,
        0,
        r#"
let values = result["values"]
print(result["target"])
print(result["address"])
print(result["version"])
print(values[0]["oid"])
print(values[0]["type"])
print(values[1]["oid"])
"#,
    );
    let (stdout, stderr, code) = run_ntnt_code(&source, &enabled_env());
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(agent.join().expect("mock agent thread"), 1);
    assert!(!stdout.contains("ERR:"), "stdout: {stdout}");
    assert!(!stdout.contains(SECRET_CANARY), "secret leaked to stdout");
    assert!(!stderr.contains(SECRET_CANARY), "secret leaked to stderr");
    let lines: Vec<_> = stdout.lines().map(str::trim).collect();
    assert_eq!(
        lines,
        [
            "127.0.0.1",
            "127.0.0.1",
            "2c",
            "1.3.6.1.2.1.1.1.0",
            "null",
            "1.3.6.1.2.1.1.5.0"
        ]
    );
}

// In both retry tests the 30 s maximum is never waited for: each attempt ends
// when the agent answers another request ID.
#[test]
fn snmp_get_reports_a_retry_after_a_rejected_reply() {
    let agent = Agent::bind();
    let cli = Cli::spawn(snmp_source(
        agent.port(),
        30_000,
        1,
        r#"print(result["attempts"])"#,
    ));
    let first = agent.request();
    agent.reply(&first, &stale_response(&first.bytes).0);
    let second = agent.request();
    let response = validated_response(&second.bytes).expect("valid retry");
    agent.reply(&second, &response);
    let (stdout, stderr, code) = cli.finish();
    agent.assert_no_other_request();
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(stdout.trim(), "2", "stdout: {stdout}");
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!stderr.contains(SECRET_CANARY));
}

#[test]
fn snmp_get_reports_every_rejected_attempt() {
    let agent = Agent::bind();
    let cli = Cli::spawn(snmp_source(
        agent.port(),
        30_000,
        3,
        r#"print("unexpected success")"#,
    ));
    let mut last = None;
    for _ in 0..4 {
        let request = agent.request();
        let (response, stale_id) = stale_response(&request.bytes);
        agent.reply(&request, &response);
        last = Some((request_id(&request.bytes), stale_id));
    }
    let (stdout, stderr, code) = cli.finish();
    agent.assert_no_other_request();
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let (expected, got) = last.expect("four requests");
    assert_eq!(
        stdout.trim(),
        format!(
            "ERR: SNMP request failed after 4 bounded attempt(s): \
             SNMP response request id mismatch: expected {expected}, got {got}"
        )
    );
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!stderr.contains(SECRET_CANARY));
}

#[test]
fn snmp_get_never_accepts_a_response_after_the_deadline() {
    let (port, agent) = start_mock_snmp_agent(AgentBehavior::Hold);
    let source = snmp_source(port, 75, 0, r#"print("unexpected success")"#);
    let (stdout, stderr, code) = run_ntnt_code(&source, &enabled_env());
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(agent.join().expect("delayed agent thread"), 1);
    assert!(stdout.contains("ERR:"), "stdout: {stdout}");
    assert!(!stdout.contains("unexpected success"));
}

#[test]
fn snmp_get_rejects_unrequested_oid_wrong_version_and_trailing_bytes() {
    for (behavior, expected) in [
        (AgentBehavior::MismatchedOid, "OID mismatch"),
        (AgentBehavior::WrongVersion, "version mismatch"),
        (AgentBehavior::TrailingBytes, "trailing byte"),
        (
            AgentBehavior::OversizedResponse,
            "response exceeds 8192 bytes",
        ),
        (
            AgentBehavior::NonzeroSuccessIndex,
            "error index must be zero",
        ),
    ] {
        let (port, agent) = start_mock_snmp_agent(behavior);
        let source = snmp_source(port, 500, 0, r#"print("unexpected success")"#);
        let (stdout, stderr, code) = run_ntnt_code(&source, &enabled_env());
        assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
        assert_eq!(agent.join().expect("adversarial agent thread"), 1);
        assert!(stdout.contains(expected), "stdout: {stdout}");
        assert!(!stdout.contains(SECRET_CANARY));
        assert!(!stderr.contains(SECRET_CANARY));
    }
}

#[test]
fn snmp_get_requires_explicit_process_enablement() {
    let source = r#"
import { require_secret } from "std/secrets"
import { snmp_get } from "std/netmon"
let auth = map { "version": "2c", "community": require_secret("SNMP_TEST_COMMUNITY") }
match snmp_get("192.0.2.1", auth, ["1.3.6.1"]) {
    Ok(_) => print("unexpected success"),
    Err(error) => print(error)
}
"#;
    let (stdout, stderr, code) = run_ntnt_code(source, &[("SNMP_TEST_COMMUNITY", SECRET_CANARY)]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("std/netmon is disabled"));
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!stderr.contains(SECRET_CANARY));
}

#[test]
fn snmp_get_private_target_requires_process_and_call_opt_in() {
    let source = r#"
import { require_secret } from "std/secrets"
import { snmp_get } from "std/netmon"
let auth = map { "version": "2c", "community": require_secret("SNMP_TEST_COMMUNITY") }
match snmp_get(
    "127.0.0.1",
    auth,
    ["1.3.6.1"],
    map { "port": 9, "timeout_ms": 50, "allow_private": true }
) {
    Ok(_) => print("unexpected success"),
    Err(error) => print(error)
}
"#;
    let (stdout, stderr, code) = run_ntnt_code(
        source,
        &[
            ("SNMP_TEST_COMMUNITY", SECRET_CANARY),
            ("NTNT_NETMON_ENABLE", "1"),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("private targets require NTNT_NET_ALLOW_PRIVATE=1"));
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!stderr.contains(SECRET_CANARY));
}

#[test]
fn snmp_get_rejects_hostname_and_plaintext_community_without_echoing_secret() {
    let plaintext_source = format!(
        r#"
import {{ snmp_get }} from "std/netmon"
let auth = map {{ "version": "2c", "community": "{SECRET_CANARY}" }}
match snmp_get("192.0.2.1", auth, ["1.3.6.1"]) {{
    Ok(_) => print("unexpected success"),
    Err(error) => print(error)
}}
"#
    );
    let (stdout, stderr, code) = run_ntnt_code(&plaintext_source, &[("NTNT_NETMON_ENABLE", "1")]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("auth.community must be Secret"));
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!stderr.contains(SECRET_CANARY));

    let hostname_source = r#"
import { require_secret } from "std/secrets"
import { snmp_get } from "std/netmon"
let auth = map { "version": "2c", "community": require_secret("SNMP_TEST_COMMUNITY") }
match snmp_get("router.example.com", auth, ["1.3.6.1"]) {
    Ok(_) => print("unexpected success"),
    Err(error) => print(error)
}
"#;
    let (stdout, stderr, code) = run_ntnt_code(
        hostname_source,
        &[
            ("NTNT_NETMON_ENABLE", "1"),
            ("SNMP_TEST_COMMUNITY", SECRET_CANARY),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("target must be an IPv4 or IPv6 literal"));
    assert!(!stdout.contains(SECRET_CANARY));
    assert!(!stderr.contains(SECRET_CANARY));
}
