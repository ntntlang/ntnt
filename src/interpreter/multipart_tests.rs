use super::*;
use crate::{lexer::Lexer, parser::Parser, stdlib::http_bridge::BridgeRequest};

#[test]
fn multipart_route_can_read_both_arrays_and_modify_a_copy() {
    // Exercise real middleware, dispatch, parser and a native binary consumer
    // without a port, runner deadline, or process-global memory measurement.
    let source = r##"
import { text, parse_multipart } from "std/http/server"
import { hex_encode } from "std/crypto"
use_middleware(fn(req) { return req })
post("/upload", fn(req) {
    let fields = unwrap(parse_multipart(req))
    let bytes = fields["file"]["data_bytes"]
    let mut copy = bytes
    copy[0] = 17
    let original = hex_encode(bytes)
    let edited = hex_encode(copy)
    let raw = hex_encode(req["body_bytes"])
    return text("#{raw}/#{original}/#{edited}")
})
"##;
    let mut interpreter = Interpreter::new();
    let program = Parser::new(Lexer::new(source).collect()).parse().unwrap();
    interpreter.eval(&program).unwrap();
    let bytes = b"--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n\r\n\x00\xff\r\n--x--\r\n";
    let request = BridgeRequest {
        method: "POST".into(),
        path: "/upload".into(),
        url: "/upload".into(),
        query: String::new(),
        query_params: Default::default(),
        params: Default::default(),
        headers: [(
            "content-type".into(),
            "multipart/form-data; boundary=x".into(),
        )]
        .into(),
        body: String::from_utf8_lossy(bytes).into_owned(),
        body_bytes: bytes.to_vec(),
        body_file: None,
        id: "upload".into(),
        ip: "127.0.0.1".into(),
        peer_ip: "127.0.0.1".into(),
        client_ip: "127.0.0.1".into(),
        protocol: "http".into(),
    };
    let response = interpreter.process_request(request, None, None);
    assert_eq!(response.status, 200, "{}", response.body);
    let raw: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(response.body, format!("{raw}/00ff/11ff"));
}

#[test]
fn a_file_chosen_before_a_reload_is_not_served_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("list.txt");
    std::fs::write(&path, "list").unwrap();
    let mut interpreter = Interpreter::new();
    // The code this worker runs, after one reload.
    interpreter.code_generation = 1;
    for (chosen_by, status) in [(0, 503), (1, 200)] {
        let (reply_tx, reply) = tokio::sync::oneshot::channel();
        let request = crate::stdlib::http_bridge::HandlerRequest {
            request: BridgeRequest {
                method: "GET".into(),
                path: "/members/list.txt".into(),
                url: "/members/list.txt".into(),
                query: String::new(),
                query_params: Default::default(),
                params: Default::default(),
                headers: Default::default(),
                body: String::new(),
                body_bytes: Vec::new(),
                body_file: None,
                id: "list".into(),
                ip: "127.0.0.1".into(),
                peer_ip: "127.0.0.1".into(),
                client_ip: "127.0.0.1".into(),
                protocol: "http".into(),
            },
            reply_tx,
            held: None,
            before_body: None,
            queued: None,
            guarded: Some(GuardedFile::new(
                Some(path.to_string_lossy().into_owned()),
                chosen_by,
            )),
        };
        interpreter.handle_http_work(WorkerRequest::Handle(Box::new(request), None), None, None);
        let response = reply.blocking_recv().unwrap();
        assert_eq!(
            (response.status, response.file.is_some()),
            (status, status == 200)
        );
    }
}
