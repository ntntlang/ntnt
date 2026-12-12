//! One buffered, origin-form HTTP request. Connect to the fixture directly:
//! no URL normalization, proxy, redirect following or retry of writes.
use axum::body::{to_bytes, Body};
use hyper::{header, Request, Response};
use hyper_util::rt::TokioIo;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

#[doc(hidden)]
pub fn fixture_request(
    port: u16,
    method: &str,
    path: &str,
    body: &str,
) -> Result<Response<String>, &'static str> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let run = || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "HTTP test runtime unavailable")?;
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(15), send(addr, method, path, body))
                .await
                .map_err(|_| "HTTP test request timed out")?
        })
    };
    // Studio and Rust callers may already be executing inside a Tokio runtime.
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(run)
                .join()
                .map_err(|_| "HTTP test client panicked")?
        })
    } else {
        run()
    }
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
) -> Result<Response<String>, &'static str> {
    let path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "close");
    if !body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request = request
        .body(Body::from(body.to_owned()))
        .map_err(|_| "Invalid HTTP test request")?;
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|_| "Connection failed")?;
    // Hyper defaults to 100 headers. Even a 16 KiB registration of short
    // response defaults can exceed that, before runtime headers are added.
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_headers(4096)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_| "HTTP handshake failed")?;
    let _driver = tokio::spawn(connection);
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| "HTTP request failed")?;
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(Body::new(body), crate::stdlib::http::max_response_size())
        .await
        .map_err(|_| "Incomplete or oversized HTTP test response")?;
    Ok(Response::from_parts(
        parts,
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}
