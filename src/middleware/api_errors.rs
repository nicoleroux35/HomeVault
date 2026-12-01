/* =============================================================================
 * File          : api_errors.rs
 * Author        : Nicolas Le Roux
 * Created       : 20/11/2026
 *
 * Description:
 *   One shape for every `/api/...` failure. Handlers already answer the JSON
 *   envelope, but the framework itself does not: a malformed JSON body (400),
 *   an unsupported content type (415), a missing field (422), a wrong method
 *   (405) or a layer that rejects before the handler (CSRF 403) used to reach
 *   the browser as an empty or `text/plain` body. The SPA then did
 *   `await response.json()` and showed
 *   "Failed to execute 'json' on 'Response': Unexpected end of JSON input".
 *
 *   This layer runs on the merged router, so it sees those responses after
 *   every other middleware, and:
 *     * rewrites a non-JSON error body into `{success:false,message}`;
 *     * drops parser/tool details (`missing field … at line …`) in favour of a
 *       plain sentence, so an internal schema is not leaked;
 *     * maps `422 Unprocessable Entity` to `400` (the documented answer for a
 *       malformed body, docs/API.md);
 *     * answers `404` for an unknown `/api/...` path instead of the SPA's `200
 *       text/html` (which made a typo look like a successful call);
 *     * keeps `Allow` (405) and `Retry-After` (429) so clients can still act.
 *
 * Dependencies:
 *   - axum (>= 0.8)
 *
 * Usage:
 *   `.layer(axum::middleware::from_fn(crate::middleware::api_errors::normalize_api_errors))`
 *   on the fully merged router in `src/web/mod.rs`.
 * ============================================================================= */

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Largest framework error body read for rewriting. Anything bigger is
/// replaced by the status sentence instead of buffered.
const MAX_BODY: usize = 64 * 1024;

pub async fn normalize_api_errors(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let is_api = path == "/api" || path.starts_with("/api/");
    let response = next.run(request).await;
    if !is_api {
        return response;
    }

    let status = response.status();

    // A protocol switch (`101`) is a WebSocket upgrade: its **body is the
    // upgraded byte stream**, and it carries `Connection: Upgrade` /
    // `Upgrade: websocket`. Reading that body to normalise an "error" consumed
    // the socket and rebuilt the reply as JSON, so the browser dropped every
    // terminal and VM-console connection with "'Upgrade' header is missing"
    // (found 2026-11-21 on the Terminal app). Nothing about a 101 is a refusal.
    if status.is_informational() {
        return response;
    }

    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // An unknown API path has no route: it fell through to the SPA fallback and
    // came back as the HTML shell with a 200. A typo in a client must not look
    // like a successful call.
    if status == StatusCode::OK && content_type.starts_with("text/html") {
        return json_status(
            StatusCode::NOT_FOUND,
            "Unknown API endpoint.".to_string(),
            None,
        );
    }

    if status.is_success() || status == StatusCode::NOT_MODIFIED {
        return response;
    }

    // Already the envelope, or a body that must not be touched (SSE, binary).
    if content_type.starts_with("application/json")
        || content_type.starts_with("text/event-stream")
        || content_type.starts_with("application/octet-stream")
    {
        return response;
    }

    let allow = response.headers().get(header::ALLOW).cloned();
    let retry_after = response.headers().get(header::RETRY_AFTER).cloned();

    let body = axum::body::to_bytes(response.into_body(), MAX_BODY)
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .unwrap_or_default();

    let (out_status, message) = rewrite(status, &body);
    let mut resp = json_status(out_status, message, None);
    if let Some(value) = allow {
        resp.headers_mut().insert(header::ALLOW, value);
    }
    if let Some(value) = retry_after {
        resp.headers_mut().insert(header::RETRY_AFTER, value);
    }
    resp
}

/// The documented status + sentence for a framework refusal.
fn rewrite(status: StatusCode, body: &str) -> (StatusCode, String) {
    // `Json`/`Query` rejections carry the deserialiser's text, which names
    // internal struct fields and byte offsets. A person cannot act on it.
    let leaks_schema = body.contains("missing field")
        || body.contains("invalid type")
        || body.contains("expected `")
        || body.contains("at line")
        || body.contains("Failed to parse the request body")
        || body.contains("Failed to deserialize the JSON body");

    let text = body.trim();
    // A body read before the compression layer is gzip/brotli bytes, not a
    // sentence. Refusing control characters (and the replacement char that a
    // lossy UTF-8 conversion leaves) is what keeps a binary blob out of the
    // user-facing message.
    let usable = !text.is_empty() && !leaks_schema && text.len() <= 300 && is_readable_text(text);

    let fallback = match status {
        StatusCode::BAD_REQUEST => "The request is not valid.",
        StatusCode::UNAUTHORIZED => "Authentication required.",
        StatusCode::FORBIDDEN => "You do not have permission to do that.",
        StatusCode::NOT_FOUND => "Not found.",
        StatusCode::METHOD_NOT_ALLOWED => "Method not allowed for this endpoint.",
        StatusCode::PAYLOAD_TOO_LARGE => "The request is too large.",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "Unsupported content type.",
        StatusCode::UNPROCESSABLE_ENTITY => {
            "The request body is missing a required field or has the wrong type."
        }
        StatusCode::TOO_MANY_REQUESTS => "Too many requests — wait a moment and try again.",
        s if s.is_server_error() => "The server could not complete the request.",
        _ => "The request could not be completed.",
    };

    // 422 is documented as 400 ("a body the server could not understand").
    let out_status = if status == StatusCode::UNPROCESSABLE_ENTITY {
        StatusCode::BAD_REQUEST
    } else {
        status
    };

    let message = if usable {
        text.to_string()
    } else {
        fallback.to_string()
    };
    (out_status, message)
}

/// A sentence, not compressed bytes. `rewrite` runs inside the compression
/// layer (see `src/web/mod.rs`), but a future re-ordering must not turn the
/// fallback into a binary blob again: the 2026-11-25 E2E server showed
/// `{"success":false,"message":"\u001b\u007f\u0000\u0000D…"}` for a 422.
fn is_readable_text(text: &str) -> bool {
    !text
        .chars()
        .any(|c| c == '\u{FFFD}' || (c.is_control() && c != '\n' && c != '\t' && c != '\r'))
}

fn json_status(status: StatusCode, message: String, retry_after: Option<HeaderValue>) -> Response {
    let body = serde_json::json!({ "success": false, "message": message }).to_string();
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = retry_after {
        builder = builder.header(header::RETRY_AFTER, value);
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compressed_body_is_never_used_as_a_sentence() {
        // The 2026-11-25 E2E server answered a 422 with this in `message`:
        // `compression` had already run when the middleware read the body, so
        // it embedded raw brotli bytes in the JSON envelope.
        let garbage = "\u{1b}\u{7f}\u{0}\u{0}D\u{FFFD}9\u{FFFD}m\u{FFFD}\u{FFFD}O(\u{338}c";
        let (status, message) = rewrite(StatusCode::UNPROCESSABLE_ENTITY, garbage);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            message,
            "The request body is missing a required field or has the wrong type."
        );
        assert!(is_readable_text("The request is not valid."));
        assert!(is_readable_text("line one\nline two\tend"));
        assert!(!is_readable_text("NUL\0inside"));
        assert!(!is_readable_text("replacement \u{FFFD}"));
    }

    #[test]
    fn a_short_plain_sentence_is_kept() {
        let (status, message) = rewrite(StatusCode::FORBIDDEN, "CSRF token is missing");
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(message, "CSRF token is missing");
    }

    #[test]
    fn parser_details_are_replaced_by_the_documented_sentence() {
        let (status, message) = rewrite(
            StatusCode::BAD_REQUEST,
            "Failed to deserialize the JSON body into the target type: port: invalid value: integer `70000` at line 1 column 54",
        );
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(message, "The request is not valid.");
    }
}
