//! Workers are added while the others wait. Handlers wait for a file the test
//! writes, so no step depends on how fast anything runs.
#[path = "support/system_fixture.rs"]
mod system_fixture;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Instant;
use system_fixture::{Fixture, HANG_GUARD};

const APP: &str = r#"
import { sleep_ms } from "std/concurrent"
import { append_file, exists } from "std/fs"
import { text } from "std/http/server"

append_file("setups", "x")

fn wait(req) {
    append_file("entered", "x")
    while !exists("continue") { sleep_ms(5) }
    return text("waited")
}

get("/wait", wait)
get("/quick", fn(req) { return text("quick") })
listen(0, map { "host": "127.0.0.1", "readiness": "json" })
"#;

fn send(addr: SocketAddr, path: &str) -> TcpStream {
    let mut stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    stream
}

fn answer(mut stream: TcpStream) -> String {
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

fn wait_until(what: &str, server: &Fixture, done: impl Fn() -> bool) {
    let end = Instant::now() + HANG_GUARD;
    while !done() {
        assert!(Instant::now() < end, "{what}: {}", server.stderr());
        std::thread::yield_now();
    }
}

fn marks(server: &Fixture, file: &str) -> usize {
    std::fs::read_to_string(server.dir.path().join(file)).map_or(0, |marks| marks.len())
}

fn start(env: &[(&str, &str)]) -> Fixture {
    Fixture::start_with_command(APP, env, |file| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command
            .arg("run")
            .arg(file)
            .current_dir(file.parent().unwrap());
        command
    })
}

#[test]
fn a_quick_page_answers_while_every_fixed_worker_waits() {
    let mut server = start(&[
        ("NTNT_ENV", "production"),
        ("NTNT_WORKERS", "1"),
        ("NTNT_WORKERS_MAX", "3"),
    ]);
    let addr = server.ready();
    // One waiting page per worker, up to one short of the maximum.
    let mut waiting = Vec::new();
    for entered in 1..=2 {
        waiting.push(send(addr, "/wait"));
        wait_until("a page did not reach a worker", &server, || {
            marks(&server, "entered") == entered
        });
    }
    // Both hold their worker until the test lets them go.
    let quick = answer(send(addr, "/quick"));
    assert!(quick.contains("quick"), "{quick}\n{}", server.stderr());
    assert_eq!(marks(&server, "setups"), 3, "{}", server.stderr());
    std::fs::write(server.dir.path().join("continue"), "").unwrap();
    for page in waiting {
        assert!(answer(page).contains("waited"));
    }
}

#[test]
fn a_wrong_maximum_stops_the_server_from_starting() {
    let mut server = start(&[("NTNT_ENV", "production"), ("NTNT_WORKERS_MAX", "lots")]);
    assert!(!server.wait().success());
    assert!(
        server
            .stderr()
            .contains("NTNT_WORKERS_MAX must be a whole number above 0"),
        "{}",
        server.stderr()
    );
}
