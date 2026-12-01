/* =============================================================================
 * File          : api_auth.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   Session gate in front of every JSON API route. Handler-level guards remain
 *   the source of truth for roles and messages, but they run *after* the
 *   request extractors: a malformed query or body could therefore answer `400`
 *   before an anonymous caller was told `401`. This layer answers the session
 *   question first, so the documented status contract holds for every route,
 *   including one added later.
 *
 * Dependencies:
 *   - axum (>= 0.8), crate::handlers::admin_guard
 *
 * Usage:
 *   Registered on the assembled API router in `src/web/mod.rs`, before the
 *   SPA/static merges. Public and capability routes are listed below.
 * =============================================================================
 */

//! The API session gate (see `tests/api_surface_integration.rs`).
//!
//! Two kinds of route must stay reachable without a session:
//!
//! 1. **Public by design** — the OpenAPI document owns that list
//!    (`crate::openapi::PUBLIC_ROUTES`): sign-in, setup wizard, OIDC/SAML
//!    callbacks, passkey login, public settings, translations, probes.
//! 2. **Capability transports** — a one-shot download/upload ticket, an SSE
//!    stream authenticated by a query token, a WebSocket that carries the
//!    token in its URL, or a binary preview. Those handlers validate their own
//!    credential; a header-only gate would break them.
//!
//! `GET /api/health` is a third, deliberate case: it keeps its documented
//! `200 {success:false}` refusal (E2E `health` 4.1/4.2), so it is exempt from
//! the status gate and its handler performs the check.

use axum::{
    extract::{Request, State},
    http::Method,
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

use crate::handlers::{admin_guard, AppState};

/// Exact paths whose handler validates a capability instead of a session.
const SESSIONLESS_EXACT: &[&str] = &[
    "/api/health",
    "/api/avatars/preview",
    "/api/events",
    "/api/explorer/download",
    "/api/explorer/thumbnail",
    "/api/explorer/preview",
    "/api/explorer/watch",
    "/api/chat/send/stream",
    "/api/terminal/ws",
    "/api/vm/console/ws",
    "/api/vm/screen/ws",
];

/// The gate. Returns the shared `401` when no valid session proves the caller.
pub async fn api_auth_middleware(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    // CORS preflight never carries credentials by definition.
    if request.method() == Method::OPTIONS {
        return next.run(request).await;
    }

    let path = request.uri().path();
    if !path.starts_with("/api") || is_sessionless(request.method(), path) {
        return next.run(request).await;
    }

    match admin_guard::check_auth(&state, request.headers()).await {
        Ok(_) => next.run(request).await,
        Err(denial) => denial.into_response(),
    }
}

/// Whether `path` is reachable without a session. Public for the unit tests
/// and for the API-surface audit, which uses the same predicate.
pub fn is_sessionless(method: &Method, path: &str) -> bool {
    // Axum serves HEAD from the GET handler; the public list is written with
    // the GET method.
    let method = if *method == Method::HEAD {
        Method::GET
    } else {
        method.clone()
    };
    if crate::openapi::is_public_route(method.as_str(), path) {
        return true;
    }
    if SESSIONLESS_EXACT.contains(&path) {
        return true;
    }
    // `/api/progress/<job>` is an SSE stream opened by `EventSource`, which
    // cannot set a header. The JSON reads (`/jobs`, `/<job>/status`) stay
    // behind the gate.
    if let Some(job) = path.strip_prefix("/api/progress/") {
        if !job.is_empty() && !job.contains('/') && job != "jobs" {
            return true;
        }
    }
    // Per-user avatar SVGs are embedded in the sign-in and setup screens,
    // before a session exists. The path parameter is the account name, and the
    // handler serves only the generated SVG.
    if path.starts_with("/api/users/") && path.ends_with("/avatar.svg") {
        return true;
    }
    // The live log tail is opened by `EventSource`, which cannot set a
    // header: `POST …/logs/ticket` mints a 30 s single-use ticket bound to the
    // container and `GET …/logs/stream?ticket=` redeems it. Gating the stream
    // on the session header refused it with 401, so every container's live log
    // showed "Disconnected" (found in the 2026-11-20 Docker pass).
    path.starts_with("/api/docker/containers/") && path.ends_with("/logs/stream")
}

#[cfg(test)]
mod tests {
    use super::is_sessionless;
    use axum::http::Method;

    #[test]
    fn public_flows_are_sessionless() {
        for (method, path) in [
            (Method::POST, "/api/auth/login"),
            (Method::GET, "/api/auth/setup-status"),
            (Method::GET, "/api/meta"),
            (Method::GET, "/api/health/live"),
            (Method::HEAD, "/api/health/live"),
            (Method::GET, "/api/settings/public"),
            (Method::GET, "/api/translations"),
            (Method::GET, "/api/settings/email/oauth/callback"),
        ] {
            assert!(
                is_sessionless(&method, path),
                "{method} {path} must be public"
            );
        }
    }

    #[test]
    fn capability_transports_are_sessionless() {
        for (method, path) in [
            (Method::GET, "/api/explorer/download"),
            (Method::GET, "/api/explorer/thumbnail"),
            (Method::GET, "/api/explorer/preview"),
            (Method::GET, "/api/explorer/watch"),
            (Method::GET, "/api/progress/abc"),
            (Method::GET, "/api/terminal/ws"),
            (Method::GET, "/api/events"),
            (Method::GET, "/api/users/alice/avatar.svg"),
            // Ticket-based live tail: `EventSource` cannot send the session
            // header, so the handler redeems the single-use ticket itself.
            (Method::GET, "/api/docker/containers/alpha/logs/stream"),
        ] {
            assert!(
                is_sessionless(&method, path),
                "{method} {path} must stay reachable"
            );
        }
    }

    #[test]
    fn ordinary_api_routes_require_a_session() {
        for (method, path) in [
            (Method::GET, "/api/shares"),
            (Method::GET, "/api/syncthing/status"),
            (Method::GET, "/api/server/info"),
            (Method::POST, "/api/explorer/download-ticket"),
            (Method::POST, "/api/explorer/watch/ticket"),
            (Method::POST, "/api/notifications/events/ticket"),
            (Method::GET, "/api/openapi.json"),
            (Method::POST, "/api/explorer/upload"),
            (Method::POST, "/api/explorer/upload/chunk"),
            (Method::POST, "/api/terminal/ticket"),
            (Method::GET, "/api/terminal/ls"),
            (Method::GET, "/api/progress/jobs"),
            (Method::GET, "/api/progress/abc/status"),
        ] {
            assert!(
                !is_sessionless(&method, path),
                "{method} {path} must go through the session gate"
            );
        }
    }
}
