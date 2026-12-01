/* =============================================================================
 * File          : websocket_upgrade_integration.rs
 * Created       : 2026-11-21
 *
 * Description:
 *   The API error normaliser (`middleware::api_errors`) rewrites `/api/...`
 *   refusals into one JSON envelope. It must never touch a `101 Switching
 *   Protocols`: the body of a 101 **is** the upgraded byte stream, so reading
 *   it closed every terminal / VM-console WebSocket with "'Upgrade' header is
 *   missing" (found on the Terminal app, 2026-11-21).
 *
 *   These tests drive a real listener with a raw HTTP handshake (no browser),
 *   so they pin both halves: the upgrade survives, and ordinary refusals are
 *   still normalised.
 * ============================================================================= */

use axum::{
    extract::ws::{WebSocket, WebSocketUpgrade},
    response::Response,
    routing::get,
    Router,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn upgrade_handler(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(|_socket: WebSocket| async {})
}

async fn refusal_handler() -> (axum::http::StatusCode, &'static str) {
    (axum::http::StatusCode::IM_A_TEAPOT, "")
}

fn app() -> Router {
    Router::new()
        .route("/ws", get(upgrade_handler))
        .route("/api/refuse", get(refusal_handler))
        .layer(axum::middleware::from_fn(
            homevault::middleware::api_errors::normalize_api_errors,
        ))
}

async fn serve() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app()).await.expect("serve");
    });
    addr
}

async fn raw_request(addr: std::net::SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    // A single read is enough for the response head; an upgraded connection
    // stays open, so `read_to_end` would wait for the timeout.
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .unwrap_or(Ok(0))
        .unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).to_string()
}

#[tokio::test]
async fn a_websocket_upgrade_is_not_consumed_by_the_api_error_normaliser() {
    let addr = serve().await;
    let response = raw_request(
        addr,
        "GET /ws HTTP/1.1\r\n\
         Host: localhost\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    )
    .await;
    let head = response.to_ascii_lowercase();
    assert!(
        response.starts_with("HTTP/1.1 101"),
        "expected a 101 Switching Protocols, got:\n{response}"
    );
    assert!(
        head.contains("\r\nupgrade: websocket"),
        "the upgrade response lost its `Upgrade: websocket` header:\n{response}"
    );
    assert!(
        head.contains("\r\nconnection: upgrade"),
        "the upgrade response lost its `Connection: Upgrade` header:\n{response}"
    );
    assert!(
        head.contains("\r\nsec-websocket-accept:"),
        "the upgrade response lost its handshake accept key:\n{response}"
    );
}

#[tokio::test]
async fn an_ordinary_refusal_keeps_the_json_envelope() {
    let addr = serve().await;
    let response = raw_request(
        addr,
        "GET /api/refuse HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        response.starts_with("HTTP/1.1 418"),
        "expected the handler's status through, got:\n{response}"
    );
    let lower = response.to_ascii_lowercase();
    assert!(
        lower.contains("content-type: application/json"),
        "a refusal must keep the JSON envelope:\n{response}"
    );
    assert!(
        response.contains("\"success\":false"),
        "the envelope body is missing:\n{response}"
    );
}
