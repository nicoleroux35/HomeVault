/* =============================================================================
 * File          : api_errors_integration.rs
 * Author        : Nicolas Le Roux
 * Created       : 25/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   `middleware::api_errors` rewrites a framework refusal (a body the JSON
 *   extractor could not deserialize) into the same `{success,message}`
 *   envelope the handlers use. It reads the response body to do so, so it must
 *   sit **inside** `CompressionLayer`: with the layers the other way round the
 *   body was already gzip/brotli-encoded when it read it, and a browser asking
 *   for compression received
 *   `{"success":false,"message":"\u001b\u007f\u0000\u0000D\u{FFFD}9…"}` — no
 *   `content-encoding`, just binary smuggled through JSON. That is what a user
 *   saw on the Backup destination port field when they typed 70000 (found
 *   2026-11-25).
 *
 *   The test drives the real assembled router (`create_app`) over a real TCP
 *   listener, with the exact request a browser sends, because tower's
 *   in-process `oneshot` path does not exercise the compression body the way
 *   hyper does: the bug only shows up on a socket.
 *
 * Dependencies:
 *   - flate2 (already a direct dependency, for the SAML binding)
 *
 * Usage:
 *   cargo test --test api_errors_integration
 * =============================================================================
 */

mod common;

use std::io::Read;
use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use flate2::read::GzDecoder;
use http::{header, Request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

use homevault::web::create_app;

const DOCUMENTED_SENTENCE: &str =
    "The request body is missing a required field or has the wrong type.";

async fn serve(app: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    addr
}

/// Sends one raw request and returns `(response head, decoded body)`.
///
/// HTTP/1.0 on purpose: `Connection: close` over a protocol without chunked
/// framing means the server closes the socket after the body, so a plain
/// `read_to_end` yields the whole reply.
async fn raw_request(addr: SocketAddr, request: String) -> (String, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buf))
        .await
        .expect("the server must answer")
        .expect("read");
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response has a header block");
    let head = String::from_utf8(buf[..split].to_vec()).expect("ASCII head");
    let mut body = buf[split + 4..].to_vec();
    if head.to_ascii_lowercase().contains("content-encoding: gzip") {
        let mut decoded = Vec::new();
        GzDecoder::new(&body[..])
            .read_to_end(&mut decoded)
            .expect("a gzip body decodes");
        body = decoded;
    }
    let body = String::from_utf8(body).expect("the reply must be UTF-8 JSON");
    (head, body)
}

fn status_is(head: &str, code: u16) -> bool {
    head.starts_with("HTTP/1.") && head.contains(&format!(" {code} "))
}

/// Logs in through the real router to get a session token and its CSRF token.
async fn session(app: axum::Router) -> (String, String) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"username":"testadmin","password":"testpass123"}"#,
        ))
        .expect("request");
    let response = app.oneshot(request).await.expect("response");
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("login JSON");
    (
        json["data"]["token"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        json["data"]["csrf_token"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    )
}

/// The `Accept-Encoding` a browser always sends, on a write whose value is out
/// of range: the reply must carry a readable sentence, never compressed bytes
/// smuggled through the JSON envelope.
#[tokio::test]
async fn an_out_of_range_value_is_refused_with_a_readable_sentence() {
    let (state, _tmp) = common::setup_test_state().await;
    common::create_admin_with_token(&state).await;
    let app = create_app(state);
    let (token, csrf) = session(app.clone()).await;
    assert!(!token.is_empty(), "the seeded admin must log in");
    let addr = serve(app).await;

    let body = r#"{"enabled":false,"port":70000,"listen":"0.0.0.0"}"#;
    for encoding in ["gzip", "identity"] {
        let request = format!(
            "PUT /api/backup-target/config HTTP/1.0\r\nHost: {addr}\r\n\
             Content-Type: application/json\r\nAccept-Encoding: {encoding}\r\n\
             X-Session-Token: {token}\r\nX-CSRF-Token: {csrf}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (head, text) = raw_request(addr, request).await;
        assert!(status_is(&head, 400), "{encoding}: {head}");
        // Ordering guard: the normaliser must run *inside* `CompressionLayer`,
        // so the envelope it builds is compressed like any other reply. When it
        // ran outside, the reply came back uncompressed (it had read the
        // already-encoded body) and the sentence was lost.
        if encoding == "gzip" {
            assert!(
                head.to_ascii_lowercase().contains("content-encoding: gzip"),
                "{encoding}: the reply must be compressed after the rewrite: {head}"
            );
        }
        let json: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{encoding}: not JSON ({e}): {text:?}"));
        assert_eq!(
            json["success"],
            serde_json::Value::Bool(false),
            "{encoding}: {text}"
        );
        let message = json["message"].as_str().unwrap_or_default();
        assert_eq!(message, DOCUMENTED_SENTENCE, "{encoding}: {text:?}");
        // The old bug smuggled compressed bytes through `from_utf8_lossy`.
        assert!(
            !message.contains('\u{FFFD}'),
            "{encoding}: the message carries replacement characters: {message:?}"
        );
    }
}

/// The documented 404 for an unknown `/api/...` path still goes through the
/// same normaliser on the real router, compressed or not.
#[tokio::test]
async fn an_unknown_api_path_answers_a_json_404() {
    let (state, _tmp) = common::setup_test_state().await;
    let addr = serve(create_app(state)).await;
    let request = format!(
        "GET /api/definitely-not-a-route HTTP/1.0\r\nHost: {addr}\r\n\
         Accept-Encoding: gzip\r\nConnection: close\r\n\r\n"
    );
    let (head, text) = raw_request(addr, request).await;
    assert!(status_is(&head, 404), "{head}");
    let json: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text:?}"));
    assert_eq!(json["success"], serde_json::Value::Bool(false), "{text}");
    assert_eq!(
        json["message"].as_str().unwrap_or_default(),
        "Unknown API endpoint."
    );
}
