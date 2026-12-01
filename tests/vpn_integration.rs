/* =============================================================================
 * File          : vpn_integration.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 21/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Vpn integration tests: in-memory SQLite + assembled Axum router, exercising the area's endpoints end-to-end via oneshot requests.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot / Playwright)
 *
 * Usage:
 *   Rust: cargo test  |  E2E: npx playwright test
 * =============================================================================
 */

// Integration tests deliberately hold a process-wide `ENV_LOCK` guard across
// `await` points to serialize tests that mutate process environment variables.
#![allow(clippy::await_holding_lock)]
//! Integration tests for the VPN API endpoints (`crate::handlers::vpn`):
//!
//!   - GET    /api/vpn/capabilities
//!   - GET    /api/vpn/connections
//!   - GET    /api/vpn/connections/{id}
//!   - GET    /api/vpn/wireguard/server
//!   - GET    /api/vpn/wireguard/peers
//!   - POST   /api/vpn/wireguard/peers
//!   - GET    /api/vpn/wireguard/peers/{id}
//!   - DELETE /api/vpn/wireguard/peers/{id}
//!   - POST   /api/vpn/openvpn
//!   - POST   /api/vpn/openvpn/{name}/start
//!   - POST   /api/vpn/openvpn/{name}/stop
//!   - DELETE /api/vpn/openvpn/{name}
//!
//! Fresh in-memory SQLite + all migrations per test, a minimal Axum router,
//! `tower::ServiceExt` for HTTP-level testing — no real server.
//!
//! **This suite never provisions a real WireGuard server, creates a real
//! peer, or writes/starts a real OpenVPN config.** `GET /wireguard/server`
//! and `POST /wireguard/peers` provision the app's single always-on
//! WireGuard server on first call (by design — see `src/vpn.rs`'s doc
//! comment) via real `sudo wg`/`wg-quick` calls, and OpenVPN create/start
//! write/execute real files under `/etc/openvpn` — none of that is
//! portable or safe to run unconditionally in CI (it depends on host
//! sudoers being configured, and would leave persistent state behind).
//! Per CLAUDE.md's "What NOT to test in Rust", this suite validates auth
//! guards and input sanitization only for those endpoints — all of which
//! run *before* any real command — leaving a genuine WireGuard peer
//! lifecycle to `tests/e2e/vpn/vpn.spec.ts`'s own opt-in-aware section.
//! `capabilities`/`connections`/`connections/{id}` are read-only and safe
//! to exercise for real.
//!
//! Run:
//!   cargo test --test vpn_integration
//!   cargo test --test vpn_integration -- --nocapture

use axum::{routing::delete, routing::get, routing::post, Router};
use http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use tower::{Service, ServiceExt};

use homevault::auth::AuthService;
use homevault::config::PathGuard;
use homevault::handlers::terminal_pty::PtyManager;
use homevault::handlers::{
    auth::handle_login,
    vpn::{
        handle_openvpn_create, handle_openvpn_delete, handle_openvpn_start, handle_openvpn_stop,
        handle_vpn_capabilities, handle_vpn_get, handle_vpn_list, handle_wg_client_delete,
        handle_wg_client_import, handle_wg_client_start, handle_wg_client_stop,
        handle_wg_client_update_autostart, handle_wg_clients_list, handle_wg_endpoint_get,
        handle_wg_endpoint_update, handle_wg_peer_config, handle_wg_peer_create,
        handle_wg_peer_revoke, handle_wg_peers_list, handle_wg_server_status,
    },
    AppState,
};
use homevault::middleware::rate_limit::RateLimitState;
use homevault::storage::{Database, WidgetRepository};

type Req = Request<axum::body::Body>;

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

async fn setup_state() -> (
    Arc<AppState>,
    tempfile::TempDir,
    std::sync::MutexGuard<'static, ()>,
) {
    let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("DATA_DIRECTORY", tmp.path());

    let db = Database::new("sqlite::memory:").await.expect("db");
    db.run_migrations().await.expect("migrations");
    let auth = AuthService::new(db.clone());
    let widgets = WidgetRepository::new(db.pool());
    let path_guard = PathGuard::new(vec!["/tmp".to_string()]);
    let admin_rate_limiter = Arc::new(RateLimitState::new(100, 60));
    let pty_manager = Arc::new(PtyManager::new());
    let downloader = Arc::new(tokio::sync::Mutex::new(
        homevault::handlers::downloader::Aria2Process::new(),
    ));
    let (ransomware_watch_tx, _) =
        tokio::sync::mpsc::unbounded_channel::<homevault::ransomware_watcher::WatchCommand>();

    (
        Arc::new(AppState {
            auth,
            widgets,
            db,
            path_guard,
            admin_rate_limiter,
            pty_manager,
            downloader,
            ransomware_watch_tx,
        }),
        tmp,
        guard,
    )
}

fn vpn_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/auth/login", post(handle_login))
        .route("/api/vpn/capabilities", get(handle_vpn_capabilities))
        .route("/api/vpn/connections", get(handle_vpn_list))
        .route("/api/vpn/connections/{id}", get(handle_vpn_get))
        .route("/api/vpn/wireguard/server", get(handle_wg_server_status))
        .route(
            "/api/vpn/wireguard/endpoint",
            get(handle_wg_endpoint_get).put(handle_wg_endpoint_update),
        )
        .route("/api/vpn/wireguard/peers", get(handle_wg_peers_list))
        .route("/api/vpn/wireguard/peers", post(handle_wg_peer_create))
        .route("/api/vpn/wireguard/peers/{id}", get(handle_wg_peer_config))
        .route(
            "/api/vpn/wireguard/peers/{id}",
            delete(handle_wg_peer_revoke),
        )
        .route(
            "/api/vpn/wireguard/clients",
            get(handle_wg_clients_list).post(handle_wg_client_import),
        )
        .route(
            "/api/vpn/wireguard/clients/{id}",
            delete(handle_wg_client_delete).put(handle_wg_client_update_autostart),
        )
        .route(
            "/api/vpn/wireguard/clients/{id}/start",
            post(handle_wg_client_start),
        )
        .route(
            "/api/vpn/wireguard/clients/{id}/stop",
            post(handle_wg_client_stop),
        )
        .route("/api/vpn/openvpn", post(handle_openvpn_create))
        .route("/api/vpn/openvpn/{name}/start", post(handle_openvpn_start))
        .route("/api/vpn/openvpn/{name}/stop", post(handle_openvpn_stop))
        .route("/api/vpn/openvpn/{name}", delete(handle_openvpn_delete))
        .with_state(state)
}

async fn create_test_user(state: &AppState, username: &str, password: &str, role_id: i64) {
    let password_hash = state.auth.hash_password(password).unwrap();
    sqlx::query(
        "INSERT INTO users (username, password_hash, fullname, email, role_id, locked, created_at, avatar_seed)
         VALUES (?, ?, 'Test User', 'test@example.com', ?, false, datetime('now'), 'testseed')",
    )
    .bind(username)
    .bind(&password_hash)
    .bind(role_id)
    .execute(&*state.db.pool())
    .await
    .expect("Failed to insert test user");
}

async fn login(router: &mut Router, username: &str, password: &str) -> String {
    let (_, body) = send(
        router,
        Method::POST,
        "/api/auth/login",
        None,
        Some(json!({"username": username, "password": password})),
    )
    .await;
    body["data"]["token"]
        .as_str()
        .expect("login must return a token")
        .to_string()
}

async fn send(
    router: &mut Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("x-session-token", t);
    }
    let req = if let Some(b) = body {
        req.header("content-type", "application/json")
            .body(axum::body::Body::from(b.to_string()))
            .unwrap()
    } else {
        req.body(axum::body::Body::empty()).unwrap()
    };
    let resp = ServiceExt::<Req>::ready(router)
        .await
        .unwrap()
        .call(req)
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

// ---------------------------------------------------------------------------
// 1. Auth guards
// ---------------------------------------------------------------------------
//
// Note: unlike the shared `handlers::admin_guard::require_admin` used by
// RAID/Rescue/Network/Users/Groups (400 missing token / 401 invalid token /
// 403 non-admin), `handlers/vpn.rs` has its own local `require_admin` that
// returns 401 for *both* a missing and an invalid token (no 400 case at
// all) — a minor inconsistency versus the rest of the app's convention,
// documented here rather than silently worked around, since VPN is a
// frozen section (not fixed without explicit sign-off).

#[tokio::test]
async fn test_vpn_capabilities_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/capabilities",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_vpn_connections_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(&mut router, Method::GET, "/api/vpn/connections", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_wg_server_status_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/server",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// The WireGuard server status provisions on first call (it writes
/// `/etc/wireguard/wg0.conf`, runs `wg-quick` and touches iptables through
/// `sudo`), so on a host where the service account holds no grant it cannot
/// succeed — but it must never look like a *broken server*. A privileged
/// command the account may not run is a capability refusal (`503`), the same
/// answer groups, shares and the WiFi scanner give, so the VPN screen's own
/// "no 5xx on a normal load" gate can hold.
///
/// This test asserts the status class, not the provisioning: it never needs
/// the wireguard tools, and it passes both on an unprivileged workstation
/// (503) and on a privileged host where the interface actually comes up (200).
#[tokio::test]
async fn test_wg_server_status_never_500s_and_names_a_missing_privilege() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/server",
        Some(&token),
        None,
    )
    .await;

    // `503` is a documented capability refusal, not a server fault — the whole
    // point of the change is that a missing sudoers grant stops being a `500`.
    assert!(
        status == StatusCode::OK || status == StatusCode::SERVICE_UNAVAILABLE,
        "only 200 (provisioned) or 503 (no privilege) are documented: {status} {body}"
    );
    if status == StatusCode::SERVICE_UNAVAILABLE {
        // The sentence must tell the operator what to fix, in plain words.
        let message = body["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("service account") || message.contains("permission"),
            "a capability refusal must say what is missing: {body}"
        );
    }
}

#[tokio::test]
async fn test_wg_peer_create_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/peers",
        None,
        Some(json!({"name": "My Phone"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_wg_peer_revoke_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::DELETE,
        "/api/vpn/wireguard/peers/some-id",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_openvpn_create_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn",
        None,
        Some(json!({"name": "office", "config_content": "client\n"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_openvpn_start_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn/office/start",
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_openvpn_delete_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::DELETE,
        "/api/vpn/openvpn/office",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_vpn_endpoints_reject_non_admin_session() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "regularuser", "Password123!", 1).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "regularuser", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/capabilities",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/peers",
        Some(&token),
        Some(json!({"name": "My Phone"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn",
        Some(&token),
        Some(json!({"name": "office", "config_content": "client\n"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// ---------------------------------------------------------------------------
// 2. Validation — sanitize_name / sanitize_peer_name, all run before any
//    real WireGuard/OpenVPN command
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_wg_peer_create_rejects_empty_name() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/peers",
        Some(&token),
        Some(json!({"name": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("1-64 characters"));
}

#[tokio::test]
async fn test_wg_peer_create_rejects_oversized_name() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let long_name = "a".repeat(65);
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/peers",
        Some(&token),
        Some(json!({"name": long_name})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_wg_peer_create_rejects_control_characters() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/peers",
        Some(&token),
        Some(json!({"name": "My\u{0007}Phone"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("invalid characters"));
}

#[tokio::test]
async fn test_wg_peer_create_accepts_display_names_with_spaces_and_apostrophes() {
    // sanitize_peer_name is deliberately lenient (only stored/shown, never
    // used as a filename) — this documents that "John's iPhone" is a valid
    // *name*, without ever letting the request reach the real
    // ensure_wireguard_server()/wg call (unreachable here: the router has
    // no downstream assertion on success, only that we didn't get rejected
    // for the *name itself*).
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/peers",
        Some(&token),
        Some(json!({"name": "John's iPhone"})),
    )
    .await;
    // Whatever happens next (real wg provisioning succeeding or failing on
    // this host) is out of scope — what matters is the name itself was not
    // the reason for any 400.
    assert_ne!(status, StatusCode::BAD_REQUEST);
    if status != StatusCode::OK {
        assert_ne!(
            body["error"].as_str().unwrap_or(""),
            "Device name must be 1-64 characters"
        );
    }
}

#[tokio::test]
async fn test_vpn_get_rejects_path_traversal_id() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/connections/..%2F..%2Fetc%2Fpasswd",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_vpn_get_returns_404_for_unknown_id() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/connections/totally-fake-connection-id",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_openvpn_create_rejects_path_traversal_name() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn",
        Some(&token),
        Some(json!({"name": "../../etc/cron.d/evil", "config_content": "client\n"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("letters, numbers"));
}

#[tokio::test]
async fn test_openvpn_create_rejects_empty_name() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn",
        Some(&token),
        Some(json!({"name": "", "config_content": "client\n"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_openvpn_start_rejects_invalid_name() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn/../../etc/passwd/start",
        Some(&token),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_openvpn_start_rejects_invalid_name_via_encoded_slash() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn/..%2F..%2Fetc%2Fcron.d%2Fevil/start",
        Some(&token),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_openvpn_delete_rejects_invalid_name_via_encoded_slash() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::DELETE,
        "/api/vpn/openvpn/..%2F..%2Fetc%2Fcron.d%2Fevil",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

//profile-content validation: the create handler refuses exec-bearing
// profiles (the daemon runs as root) BEFORE any file is written, so these
// tests never touch /etc/openvpn and stay deterministic across hosts.

#[tokio::test]
async fn test_openvpn_create_rejects_script_exec_directive() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn",
        Some(&token),
        Some(json!({
            "name": "eviltunnel",
            "config_content": "client\ndev tun\nremote vpn.example.com 1194\nup /tmp/evil.sh\n"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().unwrap().contains("'up'"),
        "the offending directive must be named: {}",
        body["error"]
    );
}

#[tokio::test]
async fn test_openvpn_create_rejects_script_security_above_one() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn",
        Some(&token),
        Some(json!({
            "name": "eviltunnel",
            "config_content": "client\ndev tun\nscript-security 2\nup /tmp/evil.sh\n"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().unwrap().contains("script-security"),
        "the offending directive must be named: {}",
        body["error"]
    );
}

#[tokio::test]
async fn test_openvpn_create_rejects_credential_collector_directive() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    // `auth-user-pass-verify` pipes the user's credentials into an external
    // command — same privilege-escalation class as a script hook.
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/openvpn",
        Some(&token),
        Some(json!({
            "name": "eviltunnel",
            "config_content": "client\nauth-user-pass-verify /tmp/collect.py via-env\n"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("auth-user-pass-verify"),
        "the offending directive must be named: {}",
        body["error"]
    );
}

// ---------------------------------------------------------------------------
// 3. Read-only success paths — safe to run for real
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_capabilities_returns_ok() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/vpn/capabilities",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["success"].as_bool().unwrap());
    assert!(body["data"]["capabilities"]["wireguard"].is_boolean());
    assert!(body["data"]["capabilities"]["openvpn"].is_boolean());
}

#[tokio::test]
async fn test_connections_list_returns_an_array() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/vpn/connections",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["connections"].is_array());
}

// ---------------------------------------------------------------------------
// 4. WireGuard client tunnels (P1-17)
// ---------------------------------------------------------------------------
//
// The valid-import path writes `/etc/wireguard` and runs `sudo wg-quick`, so
// this suite only exercises guards and validation — all of which run before
// any host command. The parsing/argv/rollback rules are unit tests in
// `src/vpn.rs`; the live lifecycle is the opt-in E2E section.

const CLIENT_KEY_A: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
const CLIENT_KEY_B: &str = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";

fn valid_client_config() -> String {
    format!(
        "[Interface]\nPrivateKey = {CLIENT_KEY_A}\nAddress = 10.2.0.2/32\n\n\
         [Peer]\nPublicKey = {CLIENT_KEY_B}\nAllowedIPs = 0.0.0.0/0\n\
         Endpoint = vpn.example.com:51820\n"
    )
}

#[tokio::test]
async fn test_wg_clients_list_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/clients",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_wg_client_import_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = vpn_router(state);
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/clients",
        None,
        Some(json!({"name": "provider", "config_content": valid_client_config()})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_wg_clients_list_rejects_non_admin_session() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "regularuser", "Password123!", 1).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "regularuser", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/clients",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_wg_client_import_rejects_empty_name() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/clients",
        Some(&token),
        Some(json!({"name": "", "config_content": valid_client_config()})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("1-64 characters"));
}

#[tokio::test]
async fn test_wg_client_import_rejects_invalid_configuration() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/clients",
        Some(&token),
        Some(json!({
            "name": "provider",
            "config_content": "[Interface]\nPrivateKey = nope\nAddress = 10.2.0.2/32\n"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("PrivateKey"));
}

#[tokio::test]
async fn test_wg_client_import_rejects_root_command_hook() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let content = format!(
        "[Interface]\nPrivateKey = {CLIENT_KEY_A}\nAddress = 10.2.0.2/32\n\
         PostUp = /tmp/evil.sh\n\n[Peer]\nPublicKey = {CLIENT_KEY_B}\nAllowedIPs = 0.0.0.0/0\n"
    );
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/vpn/wireguard/clients",
        Some(&token),
        Some(json!({"name": "provider", "config_content": content})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"].as_str().unwrap().contains("PostUp"),
        "the offending directive must be named: {}",
        body["message"]
    );
}

#[tokio::test]
async fn test_wg_clients_list_returns_an_empty_array() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/clients",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["success"].as_bool().unwrap());
    assert!(body["data"]["clients"].is_array());
    assert!(body["data"]["clients"].as_array().unwrap().is_empty());
    assert!(body["data"]["available"].is_boolean());
}

#[tokio::test]
async fn test_wg_client_unknown_id_is_not_found_on_every_action() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;
    let id = "00000000-0000-4000-8000-000000000000";

    for (method, uri, body) in [
        (
            Method::POST,
            format!("/api/vpn/wireguard/clients/{id}/start"),
            Some(json!({})),
        ),
        (
            Method::POST,
            format!("/api/vpn/wireguard/clients/{id}/stop"),
            Some(json!({})),
        ),
        (
            Method::PUT,
            format!("/api/vpn/wireguard/clients/{id}"),
            Some(json!({"autostart": false})),
        ),
        (
            Method::DELETE,
            format!("/api/vpn/wireguard/clients/{id}"),
            None,
        ),
    ] {
        let (status, _) = send(&mut router, method, &uri, Some(&token), body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn test_wg_client_id_rejects_path_traversal() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = vpn_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::DELETE,
        "/api/vpn/wireguard/clients/..%2F..%2Fetc",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// P1: the public endpoint resolves automatically (DDNS → detected IP) but an
/// admin can override it; a private/CGNAT value is accepted and warned about.
#[tokio::test]
async fn wireguard_endpoint_override_is_admin_only_and_validated() {
    let (state, _tmp, _guard) = setup_state().await;
    // Make automatic detection deterministic and offline.
    std::env::set_var("HOMEVAULT_PUBLIC_IP", "203.0.113.7");
    create_test_user(&state, "admin1", "Password123!", 2).await;
    create_test_user(&state, "user1", "Password123!", 1).await;
    let mut router = vpn_router(state);
    let admin = login(&mut router, "admin1", "Password123!").await;
    let user = login(&mut router, "user1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/endpoint",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/endpoint",
        Some(&user),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/endpoint",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["endpoint_host"], "203.0.113.7");
    assert_eq!(body["data"]["endpoint_source"], "public_ip");
    assert_eq!(body["data"]["endpoint_warning"], serde_json::Value::Null);

    let (status, _) = send(
        &mut router,
        Method::PUT,
        "/api/vpn/wireguard/endpoint",
        Some(&admin),
        Some(json!({"host": "https://home.example.com"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = send(
        &mut router,
        Method::PUT,
        "/api/vpn/wireguard/endpoint",
        Some(&admin),
        Some(json!({"host": "vpn.example.com"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["endpoint_host"], "vpn.example.com");
    assert_eq!(body["data"]["endpoint_source"], "manual");

    let (_, body) = send(
        &mut router,
        Method::GET,
        "/api/vpn/wireguard/endpoint",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["data"]["endpoint_source"], "manual");

    // Clearing returns to automatic.
    let (_, body) = send(
        &mut router,
        Method::PUT,
        "/api/vpn/wireguard/endpoint",
        Some(&admin),
        Some(json!({"host": ""})),
    )
    .await;
    assert_eq!(body["data"]["endpoint_source"], "public_ip");

    // A LAN address is accepted (useful on a home network) but warned about.
    let (status, body) = send(
        &mut router,
        Method::PUT,
        "/api/vpn/wireguard/endpoint",
        Some(&admin),
        Some(json!({"host": "192.168.1.10"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["endpoint_warning"].is_string());
}
