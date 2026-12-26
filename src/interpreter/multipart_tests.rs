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
