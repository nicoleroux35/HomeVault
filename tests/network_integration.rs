/* =============================================================================
 * File          : network_integration.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 10/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Network integration tests: in-memory SQLite + assembled Axum router, exercising the area's endpoints end-to-end via oneshot requests.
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
//! Integration tests for the Network API endpoints (`crate::handlers::network`):
//!
//!   - GET  /api/network/interfaces
//!   - GET  /api/network/interfaces/{name}
//!   - GET  /api/network/interfaces/{name}/config
//!   - PUT  /api/network/interfaces/{name}/config
//!   - PUT  /api/network/interfaces/{name}/state
//!   - POST /api/network/wifi/scan
//!   - GET  /api/network/wifi/status
//!   - POST /api/network/wifi/connect
//!   - POST /api/network/wifi/disconnect
//!   - GET|POST /api/network/bonds, DELETE /api/network/bonds/{name}
//!   - GET|POST /api/network/vlans, DELETE /api/network/vlans/{name}
//!   - GET|POST|DELETE /api/network/routes (static routes)
//!   - GET  /api/network/diagnostics
//!   - GET  /api/network/summary
//!   - GET  /api/network/services
//!   - GET  /api/network/public-ip
//!
//! Fresh in-memory SQLite + all migrations per test, a minimal Axum router,
//! `tower::ServiceExt` for HTTP-level testing — no real server.
//!
//! **This suite never applies a real config change or state flip to any
//! real network interface.** Doing so for real could disconnect the host
//! running the test (its actual active interface) or — on a real
//! deployment where sudoers grants the necessary privilege — genuinely take
//! the machine off the network. Per CLAUDE.md's "What NOT to test in Rust",
//! the mutating endpoints (`config` PUT, `state` PUT, wifi connect/
//! disconnect) are only exercised far enough to confirm they fail *cleanly*
//! (400) against invalid input or a nonexistent interface name — a genuine
//! reconfiguration against disposable hardware is `tests/e2e/network/
//! network.spec.ts`'s job, and even there it stays validation-only (see
//! that file's own header). The read-only endpoints (interfaces list/get/
//! config-get, wifi status/scan, diagnostics, summary, services, public-ip)
//! are safe to run for real — they never modify anything.
//!
//! Run:
//!   cargo test --test network_integration
//!   cargo test --test network_integration -- --nocapture

use axum::{routing::get, routing::post, routing::put, Router};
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
    network::{
        handle_network_bond_create, handle_network_bond_delete, handle_network_bonds_list,
        handle_network_diagnostics, handle_network_interface_config,
        handle_network_interface_config_update, handle_network_interface_get,
        handle_network_interface_state, handle_network_interfaces, handle_network_route_add,
        handle_network_route_delete, handle_network_routes_list, handle_network_services,
        handle_network_summary, handle_network_vlan_create, handle_network_vlan_delete,
        handle_network_vlans_list, handle_network_wifi_connect, handle_network_wifi_disconnect,
        handle_network_wifi_scan, handle_network_wifi_status, handle_public_ip,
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

fn network_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/auth/login", post(handle_login))
        .route("/api/network/interfaces", get(handle_network_interfaces))
        .route(
            "/api/network/interfaces/{name}",
            get(handle_network_interface_get),
        )
        .route(
            "/api/network/interfaces/{name}/config",
            get(handle_network_interface_config),
        )
        .route(
            "/api/network/interfaces/{name}/config",
            put(handle_network_interface_config_update),
        )
        .route(
            "/api/network/interfaces/{name}/state",
            put(handle_network_interface_state),
        )
        .route("/api/network/wifi/scan", post(handle_network_wifi_scan))
        .route("/api/network/wifi/status", get(handle_network_wifi_status))
        .route(
            "/api/network/wifi/connect",
            post(handle_network_wifi_connect),
        )
        .route(
            "/api/network/wifi/disconnect",
            post(handle_network_wifi_disconnect),
        )
        .route(
            "/api/network/bonds",
            get(handle_network_bonds_list).post(handle_network_bond_create),
        )
        .route(
            "/api/network/bonds/{name}",
            axum::routing::delete(handle_network_bond_delete),
        )
        .route(
            "/api/network/vlans",
            get(handle_network_vlans_list).post(handle_network_vlan_create),
        )
        .route(
            "/api/network/vlans/{name}",
            axum::routing::delete(handle_network_vlan_delete),
        )
        .route(
            "/api/network/routes",
            get(handle_network_routes_list)
                .post(handle_network_route_add)
                .delete(handle_network_route_delete),
        )
        .route("/api/network/diagnostics", get(handle_network_diagnostics))
        .route("/api/network/summary", get(handle_network_summary))
        .route("/api/network/services", get(handle_network_services))
        .route("/api/network/public-ip", get(handle_public_ip))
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

#[tokio::test]
async fn test_interfaces_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = network_router(state);
    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/interfaces",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_wifi_status_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = network_router(state);
    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/wifi/status",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_interface_config_update_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = network_router(state);
    let (status, _) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/eth0/config",
        None,
        Some(json!({"method": "dhcp"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_interface_state_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = network_router(state);
    let (status, _) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/eth0/state",
        None,
        Some(json!({"up": true})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_wifi_connect_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = network_router(state);
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/connect",
        None,
        Some(json!({"ssid": "SomeNetwork", "password": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_wifi_disconnect_no_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = network_router(state);
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/disconnect",
        None,
        Some(json!({"ssid": "SomeNetwork"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_network_endpoints_reject_invalid_token() {
    let (state, _tmp, _guard) = setup_state().await;
    let mut router = network_router(state);
    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/interfaces",
        Some("totally-bogus-token"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_read_endpoints_allow_any_valid_session_not_just_admin() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "regularuser", "Password123!", 1).await;
    let mut router = network_router(state);
    let token = login(&mut router, "regularuser", "Password123!").await;

    for (method, uri) in [
        (Method::GET, "/api/network/interfaces"),
        (Method::GET, "/api/network/wifi/status"),
        (Method::GET, "/api/network/summary"),
        (Method::GET, "/api/network/services"),
    ] {
        let (status, _) = send(&mut router, method, uri, Some(&token), None).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "GET {} should allow a non-admin session",
            uri
        );
    }
}

#[tokio::test]
async fn test_mutating_endpoints_reject_non_admin_session() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "regularuser", "Password123!", 1).await;
    let mut router = network_router(state);
    let token = login(&mut router, "regularuser", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/eth0/config",
        Some(&token),
        Some(json!({"method": "dhcp"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/eth0/state",
        Some(&token),
        Some(json!({"up": true})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/connect",
        Some(&token),
        Some(json!({"ssid": "x", "password": "y"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/disconnect",
        Some(&token),
        Some(json!({"ssid": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// ---------------------------------------------------------------------------
// 2. Validation — clean 400s, never touching a real interface
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_interface_config_update_rejects_invalid_method() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/definitely-not-a-real-interface/config",
        Some(&token),
        Some(json!({"method": "not-a-real-method"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("Invalid method"));
}

#[tokio::test]
async fn test_interface_config_update_rejects_nonexistent_interface_cleanly() {
    // 2026-09-05 hardening: apply_interface_config now validates `name`
    // against the real interface list before doing anything — this is the
    // regression test for that check (previously, a bogus interface name
    // reached the IPv4/IPv6 config logic with no gate at all).
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/definitely-not-a-real-interface/config",
        Some(&token),
        Some(json!({"method": "dhcp"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("Unknown network interface"));
}

/// A config change that would replace the address carrying the caller's own
/// session is refused **before** a single host command runs (found live,
/// 2026-11-26: the change ran `netplan apply`, dropped the link, rolled the
/// wire back and then had nowhere to send the answer).
///
/// The peer is injected through `ConnectInfo`, which is exactly what the real
/// server gets from the TCP socket — never from `X-Forwarded-For`.
#[tokio::test]
async fn test_interface_config_update_refuses_to_cut_the_callers_own_session() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    // Pick an interface the host really has, and the address it holds; skip on
    // a host with no routable interface (a bare CI container).
    let Some((name, addr)) = local_interface_probe() else {
        return;
    };
    let uri = format!("/api/network/interfaces/{name}/config");

    // Refused: a different static address would move the reply path.
    let (status, body) = send_from(
        &mut router,
        Method::PUT,
        &uri,
        Some(&token),
        Some(json!({
            "method": "static",
            "ip": "203.0.113.250",
            "netmask": "255.255.255.0",
        })),
        addr,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("Refused"),
        "{body}"
    );

    // Not refused: re-applying the very address the session uses is a normal
    // action, so the request goes through to the (nonexistent in this suite)
    // apply layer instead of being blocked by the session rule.
    let (status, body) = send_from(
        &mut router,
        Method::PUT,
        &uri,
        Some(&token),
        Some(json!({
            "method": "static",
            "ip": addr.to_string(),
            "netmask": "255.255.255.0",
        })),
        addr,
    )
    .await;
    if status == StatusCode::BAD_REQUEST {
        assert!(
            !body["message"]
                .as_str()
                .unwrap_or("")
                .contains("would replace"),
            "keeping the session address must not be refused: {body}"
        );
    }
}

/// The interface and address a local client would use, or `None` when the host
/// has none (a container with only a loopback).
fn local_interface_probe() -> Option<(String, std::net::IpAddr)> {
    use std::net::UdpSocket;
    let udp = UdpSocket::bind("0.0.0.0:0").ok()?;
    udp.connect("192.0.2.1:9").ok()?;
    let addr = udp.local_addr().ok()?.ip();
    // Only IPv4 carriers, and never loopback (the rule needs a real card).
    if !addr.is_ipv4() || addr.is_loopback() {
        return None;
    }
    let output = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        // `2: wlp0s20f3    inet 192.168.1.20/24 brd ...`
        let mut parts = line.split_whitespace();
        parts.next()?;
        let name = parts.next()?.trim_end_matches(':');
        if let Some(pos) = line.find(" inet ") {
            let rest = &line[pos + 6..];
            if let Some(cidr) = rest.split_whitespace().next() {
                if let Some((ip, _)) = cidr.split_once('/') {
                    if ip == addr.to_string() {
                        return Some((name.to_string(), addr));
                    }
                }
            }
        }
    }
    None
}

/// [`send`] with the peer address set, so `middleware::PeerAddr` sees it the
/// way it sees a real socket.
async fn send_from(
    router: &mut Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
    peer: std::net::IpAddr,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("x-session-token", t);
    }
    let mut req = if let Some(b) = body {
        req.header("content-type", "application/json")
            .body(axum::body::Body::from(b.to_string()))
            .unwrap()
    } else {
        req.body(axum::body::Body::empty()).unwrap()
    };
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
            peer, 54321,
        )));
    let resp = ServiceExt::<Request<axum::body::Body>>::ready(router)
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

#[tokio::test]
async fn test_interface_config_update_rejects_path_traversal_interface_name_cleanly() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/..%2F..%2F..%2Ftmp%2Fpwned/config",
        Some(&token),
        Some(json!({"method": "dhcp", "ipv6_method": "disabled"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_interface_state_rejects_missing_up_field() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::PUT,
        "/api/network/interfaces/definitely-not-a-real-interface/state",
        Some(&token),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("up"));
}

#[tokio::test]
async fn test_wifi_connect_rejects_missing_ssid() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/connect",
        Some(&token),
        Some(json!({"password": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("ssid"));
}

#[tokio::test]
async fn test_wifi_disconnect_rejects_missing_ssid() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/disconnect",
        Some(&token),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("ssid"));
}

// ---------------------------------------------------------------------------
// 3. Read-only success paths — safe to run for real
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_interfaces_list_returns_an_array() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/network/interfaces",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["interfaces"].is_array());
}

#[tokio::test]
async fn test_loopback_interface_get_and_config_are_readable() {
    // "lo" always exists on any Linux host — safe to GET (read-only), but
    // deliberately never PUT against it anywhere in this suite.
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/network/interfaces/lo",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["interface"]["name"], json!("lo"));

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/interfaces/lo/config",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_wifi_status_returns_ok_even_with_no_wifi_hardware() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/wifi/status",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_wifi_scan_returns_ok_even_with_no_wifi_hardware() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/scan",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["networks"].is_array());
}

/// "Empty list" and "the scan could not run" used to be the same answer, so the
/// screen said "no network found" when the control socket had refused the
/// service account (found live, 2026-11-26). The capability flag is what the
/// screen needs to tell a person which of the two happened.
#[tokio::test]
async fn test_wifi_scan_reports_whether_it_could_run_at_all() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/network/wifi/scan",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = &body["data"];
    assert!(data["available"].is_boolean(), "{body}");
    // Whatever the host does, the two must agree: an unavailable scan carries a
    // reason, an available one does not.
    if data["available"] == serde_json::json!(false) {
        assert!(
            data["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "an unavailable scan must explain itself: {body}"
        );
    } else {
        assert!(
            data.get("reason").is_none() || data["reason"].is_null(),
            "{body}"
        );
    }
}

#[tokio::test]
async fn test_diagnostics_returns_ok() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/diagnostics",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_summary_returns_ok() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/summary",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_services_returns_ok() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/services",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_public_ip_returns_ok_regardless_of_resolution() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/network/public-ip",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// ROADMAP X.2 — a host tool that answers *slowly* is waited out, not dropped.
///
/// `get_connection_summary` shells out to `ip route show default` for every
/// poll (twice directly, plus `determine_connection_type` asks again). Those
/// calls used to be unbounded; they are now bounded by `NET_PROBE_TIMEOUT`, and
/// the failure mode that matters is the one this test pins: a bounded call must
/// still return the tool's answer when the tool is merely slow (a busy `ip`, a
/// host under load). A shim `ip` sleeps 250 ms, so the summary must come back
/// `200` — not as an error, and not as a hang.
#[tokio::test]
async fn test_a_slow_host_tool_is_waited_out_not_dropped() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin1", "Password123!", 2).await;
    let mut router = network_router(state);
    let token = login(&mut router, "admin1", "Password123!").await;

    let shim_dir = tempfile::tempdir().expect("shim dir");
    let shim = shim_dir.path().join("ip");
    std::fs::write(
        &shim,
        "#!/bin/sh\n# A bounded call must wait for a slow tool, not kill it early.\nsleep 0.25\nexit 0\n",
    )
    .expect("write shim");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
            .expect("chmod shim");
    }
    let previous_path = std::env::var("PATH").ok();
    // Prepend, never replace: the shim is `/bin/sh` + `sleep`, so a PATH that
    // holds only the shim directory also hides `sleep` — the shim then exits at
    // once and the test reports "the probe skipped it" whatever the code did.
    let shim_path = match previous_path.as_deref() {
        Some(path) => format!("{}:{path}", shim_dir.path().display()),
        None => shim_dir.path().display().to_string(),
    };
    std::env::set_var("PATH", shim_path);

    let started = std::time::Instant::now();
    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/network/summary",
        Some(&token),
        None,
    )
    .await;
    let elapsed = started.elapsed();

    if let Some(path) = previous_path {
        std::env::set_var("PATH", path);
    }

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        elapsed >= std::time::Duration::from_millis(200),
        "the shim was never actually waited for ({elapsed:?}) — the probe skipped it"
    );
}

// ---------------------------------------------------------------------------
// Link aggregation and VLAN devices (B5 + B6)
//
// Like every other mutating endpoint of this module, these are exercised only
// as far as a *clean refusal*: creating a real bond or VLAN on the machine
// running the suite would rewrite its networking. What is asserted here is the
// contract the screen depends on — auth, validation order, and the refusal to
// touch a device that is not one of ours.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_bond_endpoints_require_session_and_admin() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", 2).await;
    create_test_user(&state, "member", "MemberPass123!", 1).await;
    let mut router = network_router(state.clone());
    let _admin = login(&mut router, "admin", "AdminPass123!").await;
    let member = login(&mut router, "member", "MemberPass123!").await;

    let (status, _) = send(&mut router, Method::GET, "/api/network/bonds", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Reading the inventory is a session-any route.
    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/network/bonds",
        Some(&member),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["bonds"].is_array(), "{body}");
    assert!(body["data"]["candidates"].is_array(), "{body}");
    // Both modes are offered, and only LACP claims to need switch setup.
    let modes = body["data"]["modes"].as_array().expect("modes");
    assert_eq!(modes.len(), 2, "{body}");
    let lacp = modes
        .iter()
        .find(|m| m["id"] == json!("802.3ad"))
        .expect("802.3ad offered");
    assert_eq!(lacp["needs_switch_configuration"], json!(true));
    let backup = modes
        .iter()
        .find(|m| m["id"] == json!("active-backup"))
        .expect("active-backup offered");
    assert_eq!(backup["needs_switch_configuration"], json!(false));

    // Creating one is admin-only — a member is refused before any validation
    // can leak which interfaces exist.
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/network/bonds",
        Some(&member),
        Some(json!({"mode": "active-backup", "members": ["eth0"]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = send(
        &mut router,
        Method::DELETE,
        "/api/network/bonds/bond0",
        Some(&member),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn test_bond_create_rejects_a_bad_mode_and_an_empty_member_list() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", 2).await;
    let mut router = network_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    // A mode the driver knows but the appliance does not offer.
    let (_, body) = send(
        &mut router,
        Method::POST,
        "/api/network/bonds",
        Some(&admin),
        Some(json!({"mode": "balance-rr", "members": ["eth0"]})),
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"].as_str().unwrap_or("").contains("802.3ad"),
        "the refusal must name the two supported modes: {body}"
    );

    // No members at all.
    let (_, body) = send(
        &mut router,
        Method::POST,
        "/api/network/bonds",
        Some(&admin),
        Some(json!({"mode": "active-backup", "members": []})),
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
}

#[tokio::test]
async fn test_vlan_endpoints_require_session_and_validate_the_id() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", 2).await;
    create_test_user(&state, "member", "MemberPass123!", 1).await;
    let mut router = network_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;
    let member = login(&mut router, "member", "MemberPass123!").await;

    let (status, _) = send(&mut router, Method::GET, "/api/network/vlans", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/network/vlans",
        Some(&member),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["max_vid"], json!(4094), "{body}");

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/network/vlans",
        Some(&member),
        Some(json!({"parent": "eth0", "vid": 42})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // 0 and 4095 are not usable VLAN ids, whatever the parent says.
    for vid in [0, 4095] {
        let (_, body) = send(
            &mut router,
            Method::POST,
            "/api/network/vlans",
            Some(&admin),
            Some(json!({"parent": "eth0", "vid": vid})),
        )
        .await;
        assert_eq!(body["success"], json!(false), "vid {vid} accepted: {body}");
        assert!(
            body["message"].as_str().unwrap_or("").contains("4094"),
            "the refusal must state the range: {body}"
        );
    }
}

#[tokio::test]
async fn test_static_route_endpoints_require_session_and_admin_and_validate() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", 2).await;
    create_test_user(&state, "member", "MemberPass123!", 1).await;
    let mut router = network_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;
    let member = login(&mut router, "member", "MemberPass123!").await;

    // Reads are session-level; mutations are admin-level.
    let (status, _) = send(&mut router, Method::GET, "/api/network/routes", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/network/routes",
        Some(&member),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["available"].is_boolean(), "{body}");
    assert!(body["data"]["routes"].is_array(), "{body}");
    // The card's interface picker is fed by the backend, so it can never offer
    // a Docker bridge or a veth — the kernel refuses a next hop it cannot reach
    // and the screen must not manufacture that refusal (2026-11-26).
    assert!(body["data"]["interfaces"].is_array(), "{body}");
    for name in body["data"]["interfaces"].as_array().unwrap() {
        let name = name.as_str().unwrap();
        assert_ne!(name, "lo", "loopback is not routable: {body}");
        assert!(!name.starts_with("veth"), "{name} cannot reach a next hop");
        assert!(
            !name.starts_with("docker"),
            "{name} cannot reach a next hop"
        );
        assert!(!name.starts_with("br-"), "{name} cannot reach a next hop");
    }

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/network/routes",
        Some(&member),
        Some(json!({
            "destination": "192.168.20.0/24",
            "via": "192.168.1.1",
            "interface": "eth0"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Everything below must be refused before `ip route` runs. Skip only on a
    // host without iproute2, where the endpoint honestly answers 503 first.
    if !homevault::static_routes::ip_available() {
        return;
    }

    for bad in [
        json!({"destination": "not-a-network", "via": "192.168.1.1", "interface": "eth0"}),
        json!({"destination": "0.0.0.0/0", "via": "192.168.1.1", "interface": "eth0"}),
        json!({"destination": "192.168.20.0/24", "via": "2001:db8::1", "interface": "eth0"}),
        json!({"destination": "192.168.20.0/24", "via": "192.168.1.1", "interface": "no-such-iface"}),
        json!({"destination": "192.168.20.0/24", "via": "192.168.1.1", "interface": "eth0", "metric": 70000}),
    ] {
        let (status, body) = send(
            &mut router,
            Method::POST,
            "/api/network/routes",
            Some(&admin),
            Some(bad.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_eq!(body["success"], false, "{bad}: {body}");
    }

    // Removing something that was never saved is a clean refusal.
    let (status, body) = send(
        &mut router,
        Method::DELETE,
        "/api/network/routes",
        Some(&admin),
        Some(json!({"destination": "192.168.20.0/24", "interface": "eth0"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["success"], false);
}

#[tokio::test]
async fn test_deleting_a_virtual_device_refuses_anything_that_is_not_one() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", 2).await;
    let mut router = network_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    // A name no bond carries: refused by the handler's own ownership check,
    // never reaching `ip link delete`.
    let (_, body) = send(
        &mut router,
        Method::DELETE,
        "/api/network/bonds/definitely-not-a-bond",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");

    let (_, body) = send(
        &mut router,
        Method::DELETE,
        "/api/network/vlans/definitely-not-a-vlan",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
}
