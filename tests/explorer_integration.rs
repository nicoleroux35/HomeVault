/* =============================================================================
 * File          : explorer_integration.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 13/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Explorer integration tests: in-memory SQLite + assembled Axum router, exercising the area's endpoints end-to-end via oneshot requests.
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
//! Integration tests for the File Explorer API (`crate::handlers::explorer`):
//!
//!   - GET    /api/explorer/list                     (directory listing)
//!   - GET    /api/explorer/search                   (recursive name search)
//!   - GET    /api/explorer/disks                    (mounted filesystems)
//!   - POST   /api/explorer/mkdir                    (create directory)
//!   - POST   /api/explorer/delete                   (permanent delete)
//!   - POST   /api/explorer/rename                   (rename in place)
//!   - POST   /api/explorer/copy                     (copy file/dir)
//!   - POST   /api/explorer/move                     (move file/dir)
//!   - GET|POST /api/explorer/permissions            (get / chmod)
//!   - GET    /api/explorer/preview                  (text preview)
//!   - POST   /api/explorer/extract                  (unpack an archive)
//!   - POST   /api/explorer/compress                 (create an archive)
//!   - GET    /api/explorer/download                 (stream a file)
//!   - GET    /api/explorer/thumbnail                (image thumbnail)
//!   - POST   /api/explorer/upload                   (multipart upload)
//!   - POST   /api/explorer/trash                    (soft delete)
//!   - GET    /api/explorer/trash                    (list trash)
//!   - DELETE /api/explorer/trash                    (empty trash)
//!   - POST   /api/explorer/trash/restore            (restore one item)
//!   - DELETE /api/explorer/trash/{id}               (purge one item)
//!
//! Fresh in-memory SQLite + all migrations per test, a minimal Axum router,
//! `tower::ServiceExt` for HTTP-level testing — no real server.
//!
//! **Unlike the Shares / Storage suites, the File Explorer handlers do all
//! their work with plain filesystem calls (no `sudo`, no system services,
//! no writes under `/etc`)** — `chmod`, `tar`/`unzip` and `image` decoding
//! are the only externals and all are safe. So this suite *does* drive the
//! real success paths end to end, against files it creates inside a
//! per-test `tempfile::tempdir()`. The one thing left to the E2E suite is
//! the browser side (drag-drop upload, previews, the trash UI) and the SSE
//! progress stream for a directory copy/move job.
//!
//! `PathGuard` is scoped to the test's temp dir, so a **non-admin** session
//! is confined to it and traversal attempts (`/etc/passwd`, `..`) can be
//! asserted to fail without touching anything real.
//!
//! Run:
//!   cargo test --test explorer_integration
//!   cargo test --test explorer_integration -- --nocapture

use axum::{
    routing::{delete, get, post, put},
    Router,
};
use http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use tower::{Service, ServiceExt};

use homevault::auth::AuthService;
use homevault::config::PathGuard;
use homevault::handlers::explorer::{
    handle_explorer_checksum, handle_explorer_checksum_result, handle_explorer_compress,
    handle_explorer_copy, handle_explorer_delete, handle_explorer_disks, handle_explorer_download,
    handle_explorer_download_ticket, handle_explorer_eject, handle_explorer_extract,
    handle_explorer_favorites_add, handle_explorer_favorites_list,
    handle_explorer_favorites_remove, handle_explorer_format, handle_explorer_history,
    handle_explorer_instant_copy_get, handle_explorer_instant_copy_update, handle_explorer_list,
    handle_explorer_mkdir, handle_explorer_move, handle_explorer_network_discovery,
    handle_explorer_permissions, handle_explorer_preview, handle_explorer_recents_clear,
    handle_explorer_recents_list, handle_explorer_recents_touch, handle_explorer_rename,
    handle_explorer_roots, handle_explorer_save, handle_explorer_search, handle_explorer_snapshots,
    handle_explorer_tags_add, handle_explorer_tags_list, handle_explorer_tags_remove,
    handle_explorer_thumbnail, handle_explorer_thumbnail_ticket, handle_explorer_trash,
    handle_explorer_trash_empty, handle_explorer_trash_list, handle_explorer_trash_policy_get,
    handle_explorer_trash_policy_update, handle_explorer_trash_purge,
    handle_explorer_trash_purge_now, handle_explorer_trash_restore, handle_explorer_upload,
    handle_explorer_upload_chunk, handle_explorer_upload_complete,
    handle_explorer_upload_session_abort, handle_explorer_upload_session_start,
    handle_explorer_watch, handle_explorer_watch_ticket,
};
use homevault::handlers::terminal_pty::PtyManager;
use homevault::handlers::transfers::{handle_active_transfers, handle_transfer_history};
use homevault::handlers::{auth::handle_login, AppState};
use homevault::middleware::rate_limit::RateLimitState;
use homevault::storage::{Database, WidgetRepository};

type Req = Request<axum::body::Body>;

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct Harness {
    state: Arc<AppState>,
    /// Canonicalised temp dir the PathGuard is scoped to.
    root: PathBuf,
    _tmp: tempfile::TempDir,
    _guard: std::sync::MutexGuard<'static, ()>,
}

async fn setup() -> Harness {
    let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(tmp.path()).expect("canonicalize temp dir");
    std::env::set_var("DATA_DIRECTORY", &root);

    let db = Database::new("sqlite::memory:").await.expect("db");
    db.run_migrations().await.expect("migrations");
    let auth = AuthService::new(db.clone());
    let widgets = WidgetRepository::new(db.pool());
    let path_guard = PathGuard::new(vec![root.to_string_lossy().to_string()]);
    let admin_rate_limiter = Arc::new(RateLimitState::new(100, 60));
    let pty_manager = Arc::new(PtyManager::new());
    let downloader = Arc::new(tokio::sync::Mutex::new(
        homevault::handlers::downloader::Aria2Process::new(),
    ));
    let (ransomware_watch_tx, _) =
        tokio::sync::mpsc::unbounded_channel::<homevault::ransomware_watcher::WatchCommand>();

    let state = Arc::new(AppState {
        auth,
        widgets,
        db,
        path_guard,
        admin_rate_limiter,
        pty_manager,
        downloader,
        ransomware_watch_tx,
    });

    Harness {
        state,
        root,
        _tmp: tmp,
        _guard: guard,
    }
}

fn explorer_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/auth/login", post(handle_login))
        .route("/api/explorer/list", get(handle_explorer_list))
        .route("/api/explorer/search", get(handle_explorer_search))
        .route("/api/explorer/disks", get(handle_explorer_disks))
        .route("/api/explorer/mkdir", post(handle_explorer_mkdir))
        .route("/api/explorer/delete", post(handle_explorer_delete))
        .route("/api/explorer/rename", post(handle_explorer_rename))
        .route("/api/explorer/copy", post(handle_explorer_copy))
        .route("/api/explorer/move", post(handle_explorer_move))
        .route(
            "/api/explorer/instant-copy",
            get(handle_explorer_instant_copy_get),
        )
        .route(
            "/api/explorer/instant-copy",
            put(handle_explorer_instant_copy_update),
        )
        .route(
            "/api/explorer/permissions",
            get(handle_explorer_permissions),
        )
        .route(
            "/api/explorer/permissions",
            post(handle_explorer_permissions),
        )
        .route("/api/explorer/preview", get(handle_explorer_preview))
        .route("/api/explorer/extract", post(handle_explorer_extract))
        .route("/api/explorer/download", get(handle_explorer_download))
        .route(
            "/api/explorer/download-ticket",
            post(handle_explorer_download_ticket),
        )
        .route("/api/explorer/thumbnail", get(handle_explorer_thumbnail))
        .route(
            "/api/explorer/thumbnail-ticket",
            post(handle_explorer_thumbnail_ticket),
        )
        .route("/api/explorer/upload", post(handle_explorer_upload))
        .route(
            "/api/explorer/upload/session",
            post(handle_explorer_upload_session_start),
        )
        .route(
            "/api/explorer/upload/session",
            delete(handle_explorer_upload_session_abort),
        )
        .route(
            "/api/explorer/upload/chunk",
            post(handle_explorer_upload_chunk),
        )
        .route(
            "/api/explorer/upload/complete",
            post(handle_explorer_upload_complete),
        )
        .route("/api/explorer/checksum", post(handle_explorer_checksum))
        .route(
            "/api/explorer/checksum/result",
            get(handle_explorer_checksum_result),
        )
        .route(
            "/api/explorer/transfers/active",
            get(handle_active_transfers),
        )
        .route(
            "/api/explorer/transfers/history",
            get(handle_transfer_history),
        )
        .route("/api/explorer/compress", post(handle_explorer_compress))
        .route("/api/explorer/trash", post(handle_explorer_trash))
        .route("/api/explorer/trash", get(handle_explorer_trash_list))
        .route("/api/explorer/trash", delete(handle_explorer_trash_empty))
        .route(
            "/api/explorer/trash/restore",
            post(handle_explorer_trash_restore),
        )
        .route(
            "/api/explorer/trash/{id}",
            delete(handle_explorer_trash_purge),
        )
        .route(
            "/api/explorer/trash/policy",
            get(handle_explorer_trash_policy_get).put(handle_explorer_trash_policy_update),
        )
        .route(
            "/api/explorer/trash/purge-now",
            post(handle_explorer_trash_purge_now),
        )
        .route("/api/explorer/roots", get(handle_explorer_roots))
        .route("/api/explorer/save", post(handle_explorer_save))
        .route("/api/explorer/eject", post(handle_explorer_eject))
        .route("/api/explorer/snapshots", get(handle_explorer_snapshots))
        .route(
            "/api/explorer/favorites",
            get(handle_explorer_favorites_list),
        )
        .route(
            "/api/explorer/favorites",
            post(handle_explorer_favorites_add),
        )
        .route(
            "/api/explorer/favorites",
            delete(handle_explorer_favorites_remove),
        )
        .route(
            "/api/explorer/tags",
            get(handle_explorer_tags_list)
                .post(handle_explorer_tags_add)
                .delete(handle_explorer_tags_remove),
        )
        .route("/api/explorer/recents", get(handle_explorer_recents_list))
        .route("/api/explorer/recents", post(handle_explorer_recents_touch))
        .route(
            "/api/explorer/recents",
            delete(handle_explorer_recents_clear),
        )
        .route("/api/explorer/history", get(handle_explorer_history))
        .route(
            "/api/explorer/network-discovery",
            get(handle_explorer_network_discovery),
        )
        .route("/api/explorer/format", post(handle_explorer_format))
        .route("/api/explorer/watch", get(handle_explorer_watch))
        .route(
            "/api/explorer/watch/ticket",
            post(handle_explorer_watch_ticket),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            homevault::middleware::explorer_access_middleware,
        ))
        .with_state(state)
}

/// `role_id` 2 = admin, 1 = regular.
///
/// A regular test user is granted `write` on every `PathGuard` root by
/// default: the Explorer's real authorization layer is `resource_shares`, and
/// most suites exercise the success paths. Tests that need a read-only or
/// denied member use [`create_test_user_without_grant`] instead and add the
/// exact grant they mean to test.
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
    .expect("insert test user");

    if role_id == 1 {
        for root in state.path_guard.allowed_roots() {
            grant_folder(state, username, &root.to_string_lossy(), "write").await;
        }
    }
}

/// A regular user with **no** folder grant. Callers add exactly the grant the
/// scenario is about (usually a `read` one).
async fn create_test_user_without_grant(
    state: &AppState,
    username: &str,
    password: &str,
    role_id: i64,
) {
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
    .expect("insert test user");
}

/// Inserts/updates one `folder` grant directly — the Explorer suites do not
/// mount the admin `/api/shares/access` routes.
async fn grant_folder(state: &AppState, member: &str, path: &str, permission: &str) {
    sqlx::query(
        "INSERT INTO resource_shares (owner, member, kind, resource, permission)
         VALUES (?, ?, 'folder', ?, ?)
         ON CONFLICT(member, kind, resource) DO UPDATE SET
             permission = excluded.permission,
             owner = excluded.owner",
    )
    .bind(member)
    .bind(member)
    .bind(path)
    .bind(permission)
    .execute(&*state.db.pool())
    .await
    .expect("insert resource grant");
}

/// Inserts an `app` grant (used by the Explorer application gate).
async fn grant_app(state: &AppState, member: &str, app: &str, permission: &str) {
    sqlx::query(
        "INSERT INTO resource_shares (owner, member, kind, resource, permission)
         VALUES (?, ?, 'app', ?, ?)
         ON CONFLICT(member, kind, resource) DO UPDATE SET
             permission = excluded.permission,
             owner = excluded.owner",
    )
    .bind(member)
    .bind(member)
    .bind(app)
    .bind(permission)
    .execute(&*state.db.pool())
    .await
    .expect("insert app grant");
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
    let (status, bytes) = send_raw(router, method, uri, token, body).await;
    let json =
        serde_json::from_slice(&bytes).unwrap_or(json!({"raw": String::from_utf8_lossy(&bytes)}));
    (status, json)
}

async fn send_raw(
    router: &mut Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Vec<u8>) {
    send_raw_headers(router, method, uri, token, body, &[]).await
}

/// Like `send_raw` but with additional raw HTTP headers (e.g. `Range`).
async fn send_raw_headers(
    router: &mut Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("x-session-token", t);
    }
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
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
        .unwrap()
        .to_vec();
    (status, bytes)
}

/// Send a raw byte body (a chunk of a resumable upload, not JSON).
async fn send_raw_body(
    router: &mut Router,
    uri: &str,
    token: &str,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("x-session-token", token)
        .header("content-type", "application/octet-stream")
        .body(axum::body::Body::from(body))
        .unwrap();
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
    let json =
        serde_json::from_slice(&bytes).unwrap_or(json!({"raw": String::from_utf8_lossy(&bytes)}));
    (status, json)
}

/// Send a `multipart/form-data` upload with a single file field.
async fn send_upload(
    router: &mut Router,
    uri: &str,
    token: Option<&str>,
    filename: &str,
    contents: &[u8],
) -> (StatusCode, Value) {
    let boundary = "----hvtestboundary8f2a";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(contents);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mut req = Request::builder().method(Method::POST).uri(uri).header(
        "content-type",
        format!("multipart/form-data; boundary={boundary}"),
    );
    if let Some(t) = token {
        req = req.header("x-session-token", t);
    }
    let req = req.body(axum::body::Body::from(body)).unwrap();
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
    let json =
        serde_json::from_slice(&bytes).unwrap_or(json!({"raw": String::from_utf8_lossy(&bytes)}));
    (status, json)
}

fn p(root: &Path, rel: &str) -> String {
    root.join(rel).to_string_lossy().to_string()
}

/// Percent-encodes every byte that is not unreserved — enough for a path used
/// as a query value (`..`, `/`, spaces), and no dependency needed.
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{:02X}", other)),
        }
    }
    out
}

/// A handler must never 500; either it failed the auth gate or returned a
/// clean `success:false`.
fn assert_clean_rejection(status: StatusCode, body: &Value) {
    assert_ne!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "handler 500'd instead of returning a clean error: {body}"
    );
    assert_eq!(
        body["success"],
        json!(false),
        "expected success:false: {body}"
    );
}

// ===========================================================================
// 1. Auth guards
// ===========================================================================

/// Every JSON endpoint rejects a request with no session token.
#[tokio::test]
async fn test_json_endpoints_reject_missing_token() {
    let h = setup().await;
    let mut r = explorer_router(h.state.clone());

    let cases: &[(Method, &str, Option<Value>)] = &[
        (Method::GET, "/api/explorer/list?path=/tmp", None),
        (Method::GET, "/api/explorer/search?path=/tmp&query=x", None),
        (Method::GET, "/api/explorer/disks", None),
        (Method::POST, "/api/explorer/mkdir?path=/tmp/x", None),
        (Method::POST, "/api/explorer/delete?path=/tmp/x", None),
        (
            Method::POST,
            "/api/explorer/rename?path=/tmp/x&new_name=y",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/copy?source=/tmp/x&destination=/tmp/y",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/move?source=/tmp/x&destination=/tmp/y",
            None,
        ),
        (Method::GET, "/api/explorer/permissions?path=/tmp/x", None),
        (
            Method::POST,
            "/api/explorer/permissions?path=/tmp/x&mode=755",
            None,
        ),
        (Method::GET, "/api/explorer/preview?path=/tmp/x", None),
        (
            Method::POST,
            "/api/explorer/extract?path=/tmp/a.zip&destination=/tmp",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/compress",
            Some(json!({"paths":["/tmp/x"],"destination":"/tmp/a.tar.gz"})),
        ),
        (Method::POST, "/api/explorer/trash?path=/tmp/x", None),
        (Method::GET, "/api/explorer/trash", None),
        (Method::DELETE, "/api/explorer/trash", None),
        (Method::POST, "/api/explorer/trash/restore?id=abc", None),
        (Method::DELETE, "/api/explorer/trash/abc", None),
        (
            Method::POST,
            "/api/explorer/upload/session?path=/tmp/x&filename=a&size=1",
            None,
        ),
        (
            Method::DELETE,
            "/api/explorer/upload/session?session_id=abc",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/upload/chunk?session_id=abc&offset=0",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/upload/complete?session_id=abc",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/watch/ticket",
            Some(json!({"path": "/tmp/x"})),
        ),
    ];

    for (method, uri, body) in cases {
        let (status, resp) = send(&mut r, method.clone(), uri, None, body.clone()).await;
        assert_eq!(
            resp["success"],
            json!(false),
            "{method} {uri} must reject a missing token"
        );
        assert_ne!(
            status,
            StatusCode::OK,
            "{method} {uri} returned 200 unauthenticated"
        );
        assert_ne!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{method} {uri} 500'd"
        );
    }
}

/// The two binary streaming endpoints answer with a 401 status (not JSON).
#[tokio::test]
async fn test_binary_endpoints_reject_missing_token() {
    let h = setup().await;
    let mut r = explorer_router(h.state.clone());

    for uri in [
        "/api/explorer/download?path=/tmp/x",
        "/api/explorer/thumbnail?path=/tmp/x.png",
    ] {
        let (status, _) = send_raw(&mut r, Method::GET, uri, None, None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{uri} must be 401 without a token"
        );
    }
}

/// A syntactically-valid but unknown token is rejected as unauthorized.
#[tokio::test]
async fn test_endpoints_reject_bogus_token() {
    let h = setup().await;
    let mut r = explorer_router(h.state.clone());

    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", h.root.display()),
        Some("not-a-real-session-token"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["success"], json!(false));
}

// ===========================================================================
// 2. Path access control (non-admin is confined to the allowed root)
// ===========================================================================

#[tokio::test]
async fn test_non_admin_cannot_escape_allowed_root() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    // Absolute path outside the root.
    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/list?path=/etc",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        body["success"],
        json!(false),
        "listing /etc must be denied: {body}"
    );

    // Traversal out of the root.
    let escape = format!("{}/../../../../etc/passwd", h.root.display());
    let (_, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/preview?path={escape}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        body["success"],
        json!(false),
        "traversal preview must be denied: {body}"
    );

    // mkdir outside the root.
    let (_, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/mkdir?path=/etc/hv-should-not-exist",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false));
    assert!(!std::path::Path::new("/etc/hv-should-not-exist").exists());
}

#[tokio::test]
async fn test_non_admin_download_outside_root_is_forbidden() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, _) = send_raw(
        &mut r,
        Method::GET,
        "/api/explorer/download?path=/etc/passwd",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "download of /etc/passwd must be 403"
    );
}

#[tokio::test]
async fn test_admin_can_read_outside_root_but_still_no_crash() {
    let h = setup().await;
    create_test_user(&h.state, "root_admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "root_admin", "Password123!").await;

    // Admin bypasses PathGuard — listing a real system dir must succeed
    // (this is the documented admin behaviour), never 500.
    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/list?path=/etc",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], json!(true), "{body}");
}

// ===========================================================================
// 2b. Grant levels (read vs write vs full) — P0 authorization matrix
// ===========================================================================

/// A `read` grant is a read grant: every mutating endpoint must refuse it.
/// This is the regression the Explorer had before the P0 pass — only some
/// handlers consulted the grant level, so `save`, `compress`, `extract`,
/// `chmod`, the trash routes and uploads were reachable from a read-only
/// share.
#[tokio::test]
async fn test_read_only_grant_refuses_every_write_route() {
    let h = setup().await;
    create_test_user_without_grant(&h.state, "reader", "Password123!", 1).await;
    grant_folder(&h.state, "reader", &h.root.to_string_lossy(), "read").await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "reader", "Password123!").await;

    let file = h.root.join("notes.txt");
    std::fs::write(&file, b"original").unwrap();
    let file = file.to_string_lossy().to_string();

    // Reading is still allowed.
    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", h.root.display()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["permission"], json!("read"), "{body}");

    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/preview?path={file}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Every write path must be a 403 (or the JSON envelope's refusal, never a
    // 500 and never a success).
    let mut refusals: Vec<(&str, Method, String, Option<Value>)> = vec![
        (
            "mkdir",
            Method::POST,
            format!("/api/explorer/mkdir?path={}", h.root.join("nope").display()),
            None,
        ),
        (
            "rename",
            Method::POST,
            format!(
                "/api/explorer/rename?path={file}&new_name={}",
                h.root.join("renamed.txt").display()
            ),
            None,
        ),
        (
            "copy",
            Method::POST,
            format!(
                "/api/explorer/copy?source={file}&destination={}",
                h.root.join("copy.txt").display()
            ),
            None,
        ),
        (
            "move",
            Method::POST,
            format!(
                "/api/explorer/move?source={file}&destination={}",
                h.root.join("moved.txt").display()
            ),
            None,
        ),
        (
            "trash",
            Method::POST,
            format!("/api/explorer/trash?path={file}"),
            None,
        ),
        (
            "chmod",
            Method::POST,
            format!("/api/explorer/permissions?path={file}&mode=600"),
            None,
        ),
        (
            "save",
            Method::POST,
            "/api/explorer/save".to_string(),
            Some(json!({"path": file.clone(), "content": "overwritten"})),
        ),
        (
            "compress",
            Method::POST,
            "/api/explorer/compress".to_string(),
            Some(json!({
                "paths": [file.clone()],
                "destination": h.root.join("archive.tar.gz").to_string_lossy(),
                "format": "tar.gz"
            })),
        ),
        (
            "extract",
            Method::POST,
            format!(
                "/api/explorer/extract?path={file}&destination={}",
                h.root.join("out").display()
            ),
            None,
        ),
    ];
    for (name, method, uri, body) in refusals.drain(..) {
        let (status, json) = send(&mut r, method, &uri, Some(&token), body).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{name} must be 403 for a read grant: {json}"
        );
        assert_eq!(json["success"], json!(false), "{name}: {json}");
    }

    // The multipart upload is refused before the file is written.
    let (status, body) = send_upload(
        &mut r,
        &format!("/api/explorer/upload?path={}", h.root.display()),
        Some(&token),
        "uploaded.txt",
        b"nope",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!h.root.join("uploaded.txt").exists());

    // Nothing above changed the file.
    assert_eq!(
        std::fs::read(h.root.join("notes.txt")).unwrap(),
        b"original"
    );
}

/// Copying *from* a read-only folder is a read: only the destination needs
/// `write`. The old code required `write` on both sides, which made a
/// read-only share impossible to copy out of.
#[tokio::test]
async fn test_read_only_source_can_be_copied_to_a_writable_destination() {
    let h = setup().await;
    create_test_user_without_grant(&h.state, "reader", "Password123!", 1).await;
    let src = h.root.join("source");
    let dst = h.root.join("destination");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("file.txt"), b"copy me").unwrap();
    grant_folder(&h.state, "reader", &src.to_string_lossy(), "read").await;
    grant_folder(&h.state, "reader", &dst.to_string_lossy(), "write").await;

    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "reader", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}",
            src.join("file.txt").display(),
            dst.join("file.txt").display()
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(std::fs::read(dst.join("file.txt")).unwrap(), b"copy me");
}

/// The listing reports the caller's effective grant so the UI can disable the
/// actions the server would refuse (DSM's `privilege` / `readonly` fields).
#[tokio::test]
async fn test_listing_and_roots_expose_the_effective_permission() {
    let h = setup().await;
    create_test_user_without_grant(&h.state, "reader", "Password123!", 1).await;
    grant_folder(&h.state, "reader", &h.root.to_string_lossy(), "read").await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "reader", "Password123!").await;

    let (_, listing) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", h.root.display()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(listing["data"]["permission"], json!("read"), "{listing}");
    assert_eq!(
        listing["data"]["restrictions"]["disable_modification"],
        json!(false),
        "{listing}"
    );

    let (_, roots) = send(
        &mut r,
        Method::GET,
        "/api/explorer/roots",
        Some(&token),
        None,
    )
    .await;
    let root = roots["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == json!(h.root.to_string_lossy()))
        .unwrap_or_else(|| panic!("test root missing from roots: {roots}"));
    assert_eq!(root["permission"], json!("read"), "{roots}");

    // An admin sees `full` everywhere.
    create_test_user(&h.state, "admin", "Password123!", 2).await;
    let admin_token = login(&mut r, "admin", "Password123!").await;
    let (_, listing) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", h.root.display()),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(listing["data"]["permission"], json!("full"), "{listing}");
}

/// The application gate (DSM's "Application Privileges"): `app:explorer =
/// deny` refuses every `/api/explorer/*` route, including the ones that do not
/// carry a path.
#[tokio::test]
async fn test_explorer_app_deny_blocks_every_route() {
    let h = setup().await;
    create_test_user_without_grant(&h.state, "reader", "Password123!", 1).await;
    grant_folder(&h.state, "reader", &h.root.to_string_lossy(), "read").await;
    grant_app(&h.state, "reader", "explorer", "deny").await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "reader", "Password123!").await;

    for uri in [
        format!("/api/explorer/list?path={}", h.root.display()),
        "/api/explorer/roots".to_string(),
        "/api/explorer/disks".to_string(),
    ] {
        let (status, body) = send(&mut r, Method::GET, &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert_eq!(body["code"], json!("explorer_access_denied"), "{body}");
    }

    // A read-level app grant (or no row at all) re-opens the app.
    grant_app(&h.state, "reader", "explorer", "read").await;
    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", h.root.display()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ===========================================================================
// 3. Real success paths (files created inside the temp dir)
// ===========================================================================

#[tokio::test]
async fn test_mkdir_list_rename_delete_roundtrip() {
    let h = setup().await;
    // Permanent delete is admin-only now (the UI trashes instead), so this
    // round-trip runs as an admin.
    create_test_user(&h.state, "bob", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    // mkdir
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/mkdir?path={}", p(&h.root, "project")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(h.root.join("project").is_dir());

    // list shows it
    let (_, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", h.root.display()),
        Some(&token),
        None,
    )
    .await;
    let names: Vec<&str> = body["data"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"project"),
        "list missing the new dir: {names:?}"
    );

    // rename
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/rename?path={}&new_name={}",
            p(&h.root, "project"),
            p(&h.root, "renamed")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert!(h.root.join("renamed").is_dir());
    assert!(!h.root.join("project").exists());

    // permanent delete
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/delete?path={}", p(&h.root, "renamed")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert!(!h.root.join("renamed").exists());
}

#[tokio::test]
async fn test_copy_and_move_a_file() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("a.txt"), b"hello explorer").unwrap();

    // copy
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}",
            p(&h.root, "a.txt"),
            p(&h.root, "b.txt")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(
        std::fs::read(h.root.join("b.txt")).unwrap(),
        b"hello explorer"
    );
    assert!(
        h.root.join("a.txt").exists(),
        "copy must not remove the source"
    );

    // move
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/move?source={}&destination={}",
            p(&h.root, "a.txt"),
            p(&h.root, "c.txt")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(
        std::fs::read(h.root.join("c.txt")).unwrap(),
        b"hello explorer"
    );
    assert!(
        !h.root.join("a.txt").exists(),
        "move must remove the source"
    );
}

// ---------------------------------------------------------------------------
// QW-03 — instant copy (reflink) policy and per-copy reporting
// ---------------------------------------------------------------------------

/// A copy answers which strategy it used, and the answer must be true: a
/// `clone`/`kernel_clone` claim is only legal on a filesystem that really can
/// share extents, and the bytes must match either way.
#[tokio::test]
async fn test_copy_reports_the_method_it_actually_used() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let payload: Vec<u8> = (0..32 * 1024u32).map(|i| (i % 241) as u8).collect();
    std::fs::write(h.root.join("src.bin"), &payload).unwrap();

    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}",
            p(&h.root, "src.bin"),
            p(&h.root, "dst.bin")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");

    let method = body["data"]["method"]
        .as_str()
        .expect("a single-file copy must report its method");
    assert!(
        ["clone", "kernel_clone", "kernel_copy", "stream"].contains(&method),
        "unexpected method slug: {method}"
    );
    let instant = body["data"]["instant"].as_bool().unwrap();
    assert_eq!(
        instant,
        method == "clone" || method == "kernel_clone",
        "`instant` must agree with the slug"
    );
    if instant {
        assert!(
            homevault::browser::reflink::is_reflink_capable(&h.root),
            "a clone was claimed on a filesystem that cannot clone: method={method}"
        );
    }
    // Whatever happened, the bytes are exact — a clone skips the read-back
    // hash, so this is the assertion that makes that omission safe.
    assert_eq!(std::fs::read(h.root.join("dst.bin")).unwrap(), payload);
}

/// `mode=off` must copy correctly through the verified stream and never claim
/// a clone.
#[tokio::test]
async fn test_instant_copy_off_still_copies_and_never_claims_a_clone() {
    let h = setup().await;
    create_test_user(&h.state, "admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "admin", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/instant-copy",
        Some(&token),
        Some(json!({"mode": "off"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], json!("off"));

    std::fs::write(h.root.join("a.bin"), b"stream me").unwrap();
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}",
            p(&h.root, "a.bin"),
            p(&h.root, "b.bin")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(body["data"]["method"], json!("stream"), "{body}");
    assert_eq!(body["data"]["instant"], json!(false), "{body}");
    assert_eq!(std::fs::read(h.root.join("b.bin")).unwrap(), b"stream me");
}

/// A directory copy on `mode=off` builds the whole tree correctly.
#[tokio::test]
async fn test_instant_copy_off_directory_copy_is_complete() {
    let h = setup().await;
    create_test_user(&h.state, "admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "admin", "Password123!").await;

    let (_, body) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/instant-copy",
        Some(&token),
        Some(json!({"mode": "off"})),
    )
    .await;
    assert_eq!(body["data"]["mode"], json!("off"));

    let src = h.root.join("tree");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("one.txt"), b"one").unwrap();
    std::fs::write(src.join("sub/two.txt"), b"two").unwrap();

    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}",
            p(&h.root, "tree"),
            p(&h.root, "tree2")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert!(
        body["data"]["job_id"].is_string(),
        "a directory copy runs as a tracked job: {body}"
    );

    // The job is spawned on the runtime; poll the filesystem rather than the
    // SSE stream so the assertion does not depend on event timing.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if h.root.join("tree2/sub/two.txt").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        std::fs::read_to_string(h.root.join("tree2/one.txt")).unwrap(),
        "one"
    );
    assert_eq!(
        std::fs::read_to_string(h.root.join("tree2/sub/two.txt")).unwrap(),
        "two"
    );
}

/// The policy endpoints: auth required, admin required to write, and a
/// round-trip that a later GET sees.
#[tokio::test]
async fn test_instant_copy_policy_requires_auth_and_admin() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    create_test_user(&h.state, "admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());

    // Unauthenticated.
    let (status, _) = send(
        &mut r,
        Method::GET,
        "/api/explorer/instant-copy",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let bob = login(&mut r, "bob", "Password123!").await;
    let admin = login(&mut r, "admin", "Password123!").await;

    // A regular user may read the policy…
    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/instant-copy",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], json!("auto"), "the default policy");
    assert!(
        body["data"]["mounts"].is_array(),
        "the mounts are evidence for the UI: {body}"
    );

    // …but not change it.
    let (status, _) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/instant-copy",
        Some(&bob),
        Some(json!({"mode": "off"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // An admin can, and the change round-trips.
    let (status, body) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/instant-copy",
        Some(&admin),
        Some(json!({"mode": "off"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], json!("off"));

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/instant-copy",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(body["data"]["mode"], json!("off"), "the policy persisted");
}

/// A typo in the mode is rejected, not silently coerced: an admin must never
/// be told a policy was saved when it was ignored.
#[tokio::test]
async fn test_instant_copy_policy_rejects_an_unknown_mode() {
    let h = setup().await;
    create_test_user(&h.state, "admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let admin = login(&mut r, "admin", "Password123!").await;

    let (_, body) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/instant-copy",
        Some(&admin),
        Some(json!({"mode": "instant-please"})),
    )
    .await;
    assert_eq!(
        body["success"],
        json!(false),
        "an unknown mode must be refused: {body}"
    );

    // The stored policy is untouched.
    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/instant-copy",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["data"]["mode"], json!("auto"));
}

/// A move on one filesystem is an atomic rename: nothing was copied, so it
/// must report no method at all rather than a method it never used.
#[tokio::test]
async fn test_same_filesystem_move_reports_no_copy_method() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("m1.txt"), b"move me").unwrap();
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/move?source={}&destination={}",
            p(&h.root, "m1.txt"),
            p(&h.root, "m2.txt")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(
        body["data"]["method"],
        json!(null),
        "an atomic rename copied nothing: {body}"
    );
    assert_eq!(body["data"]["instant"], json!(null), "{body}");
    assert_eq!(std::fs::read(h.root.join("m2.txt")).unwrap(), b"move me");
}

#[tokio::test]
async fn test_preview_text_file() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("notes.txt"), b"line one\nline two\n").unwrap();

    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/preview?path={}", p(&h.root, "notes.txt")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], json!("line one\nline two\n"));
    assert_eq!(body["data"]["previewable"], json!(true));
}

#[tokio::test]
async fn test_search_finds_a_nested_file() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("deep/sub")).unwrap();
    std::fs::write(h.root.join("deep/sub/needle-report.log"), b"x").unwrap();

    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!(
            "/api/explorer/search?path={}&query=needle",
            h.root.display()
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["data"]["results"].as_array().unwrap();
    assert!(
        results
            .iter()
            .any(|e| e["name"].as_str().unwrap().contains("needle-report")),
        "search did not find the nested file: {body}"
    );
}

#[tokio::test]
async fn test_permissions_get_then_chmod() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    // `chmod` rewrites the ACL mask; the Explorer gates it behind `full`
    // (DSM's "Change permissions" ACE). The default test grant is `write`, so
    // this scenario needs the stronger one.
    grant_folder(&h.state, "bob", &h.root.to_string_lossy(), "full").await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let file = h.root.join("perm.txt");
    std::fs::write(&file, b"x").unwrap();

    // GET current permissions
    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/permissions?path={}", file.display()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["permissions"].is_string(), "{body}");

    // chmod 600
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/permissions?path={}&mode=600", file.display()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

/// The chmod dialog needs the *real* mode, not one rebuilt from the listing's
/// owner-triad summary (`rw-`).
///
/// Regression (2026-11-22, found live): `GET /explorer/permissions` answered
/// `{"permissions":"rw-"}` only, so the Explorer derived `006` for a 0664 file
/// and offered that as the dialog's default — applying it removed the owner's
/// own read/write. The endpoint now answers `mode` as well.
#[cfg(unix)]
#[tokio::test]
async fn test_permissions_get_reports_the_octal_mode() {
    use std::os::unix::fs::PermissionsExt;
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    grant_folder(&h.state, "bob", &h.root.to_string_lossy(), "full").await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    for (mode, octal, triad) in [(0o664u32, "664", "rw-"), (0o755u32, "755", "rwx")] {
        let file = h.root.join(format!("mode-{octal}.txt"));
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();

        let (status, body) = send(
            &mut r,
            Method::GET,
            &format!("/api/explorer/permissions?path={}", file.display()),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["permissions"], json!(triad), "{body}");
        assert_eq!(
            body["data"]["mode"],
            json!(octal),
            "the dialog must be offered the file's real mode: {body}"
        );
    }
}

#[tokio::test]
async fn test_recents_flag_a_folder_that_no_longer_exists() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    grant_folder(&h.state, "bob", &h.root.to_string_lossy(), "write").await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let alive = h.root.join("alive");
    std::fs::create_dir_all(&alive).unwrap();
    let doomed = h.root.join("doomed");
    std::fs::create_dir_all(&doomed).unwrap();

    for dir in [&alive, &doomed] {
        let (_, body) = send(
            &mut r,
            Method::POST,
            "/api/explorer/recents",
            Some(&token),
            Some(json!({ "path": dir.to_string_lossy() })),
        )
        .await;
        assert_eq!(body["success"], json!(true), "{body}");
    }
    // The folder disappears (renamed, trashed, disk ejected) — the row stays,
    // flagged, so the sidebar never offers a dead click that lands on
    // "Path not found".
    std::fs::remove_dir_all(&doomed).unwrap();

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/recents",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["data"].as_array().unwrap();
    let alive_row = rows
        .iter()
        .find(|row| row["path"] == json!(alive.to_string_lossy()))
        .expect("the surviving folder must still be listed");
    assert_eq!(alive_row["available"], json!(true), "{body}");
    let doomed_row = rows
        .iter()
        .find(|row| row["path"] == json!(doomed.to_string_lossy()))
        .expect("the vanished folder keeps its row");
    assert_eq!(
        doomed_row["available"],
        json!(false),
        "a deleted folder must be reported unavailable: {body}"
    );
}

#[tokio::test]
async fn test_permissions_rejects_a_bad_mode() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let file = h.root.join("perm2.txt");
    std::fs::write(&file, b"x").unwrap();

    for bad in ["999", "abc", "12", "77777", "0o644"] {
        let (status, body) = send(
            &mut r,
            Method::POST,
            &format!(
                "/api/explorer/permissions?path={}&mode={bad}",
                file.display()
            ),
            Some(&token),
            None,
        )
        .await;
        assert_clean_rejection(status, &body);
    }
}

#[tokio::test]
async fn test_compress_then_extract_roundtrip() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("doc1.txt"), b"first").unwrap();
    std::fs::write(h.root.join("doc2.txt"), b"second").unwrap();
    let archive = h.root.join("bundle.tar.gz");

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/compress",
        Some(&token),
        Some(json!({
            "paths": [p(&h.root, "doc1.txt"), p(&h.root, "doc2.txt")],
            "destination": archive.to_string_lossy(),
            "format": "tar.gz"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(archive.exists(), "archive was not created");

    std::fs::create_dir_all(h.root.join("out")).unwrap();
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/extract?path={}&destination={}",
            archive.to_string_lossy(),
            p(&h.root, "out")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    // tar stores the paths it was given; at minimum one of the docs lands.
    let extracted: Vec<_> = walkdir(&h.root.join("out"));
    assert!(
        extracted.iter().any(|n| n.ends_with("doc1.txt")),
        "extract produced nothing recognisable: {extracted:?}"
    );
}

fn walkdir(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                out.extend(walkdir(&path));
            } else {
                out.push(path.to_string_lossy().to_string());
            }
        }
    }
    out
}

// ===========================================================================
// 4. Download / upload
// ===========================================================================

#[tokio::test]
async fn test_download_streams_exact_bytes() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(h.root.join("blob.bin"), &payload).unwrap();

    let (status, bytes) = send_raw(
        &mut r,
        Method::GET,
        &format!("/api/explorer/download?path={}", p(&h.root, "blob.bin")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, payload, "downloaded bytes differ from the file");
}

#[tokio::test]
async fn test_download_directory_is_bad_request() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("adir")).unwrap();
    let (status, _) = send_raw(
        &mut r,
        Method::GET,
        &format!("/api/explorer/download?path={}", p(&h.root, "adir")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_download_missing_file_is_not_found() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, _) = send_raw(
        &mut r,
        Method::GET,
        &format!("/api/explorer/download?path={}", p(&h.root, "ghost.bin")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_upload_writes_the_file() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("incoming")).unwrap();
    let (status, body) = send_upload(
        &mut r,
        &format!("/api/explorer/upload?path={}", p(&h.root, "incoming")),
        Some(&token),
        "hello.txt",
        b"uploaded contents",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(
        std::fs::read(h.root.join("incoming/hello.txt")).unwrap(),
        b"uploaded contents"
    );
}

#[tokio::test]
async fn test_upload_rejects_a_traversing_filename() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("incoming")).unwrap();
    let (status, body) = send_upload(
        &mut r,
        &format!("/api/explorer/upload?path={}", p(&h.root, "incoming")),
        Some(&token),
        "../../evil.txt",
        b"pwned",
    )
    .await;
    // The handler sanitises to the basename `evil.txt` and stores it inside
    // the target dir — the important guarantee is nothing escapes.
    assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        !h.root.join("evil.txt").exists(),
        "file escaped the upload dir"
    );
    assert!(!std::path::Path::new("/tmp/evil.txt").exists());
}

#[tokio::test]
async fn test_upload_into_missing_dir_fails_cleanly() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send_upload(
        &mut r,
        &format!("/api/explorer/upload?path={}", p(&h.root, "nope")),
        Some(&token),
        "x.txt",
        b"x",
    )
    .await;
    assert_clean_rejection(status, &body);
}

// ===========================================================================
// 5. Transfer quota enforcement (Explorer is the only metered channel)
// ===========================================================================

#[tokio::test]
async fn test_download_blocked_when_quota_exceeded() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;

    // A 5-byte download cap for bob.
    homevault::storage::transfer_quota_repo::TransferQuotaRepository::new(h.state.db.pool())
        .set_limits(
            homevault::storage::transfer_quota_repo::QuotaLimits::lifetime(
                "user", "bob", false, 0, true, 5,
            ),
        )
        .await
        .expect("set quota");

    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("big.bin"), vec![0u8; 4096]).unwrap();

    let (status, _) = send_raw(
        &mut r,
        Method::GET,
        &format!("/api/explorer/download?path={}", p(&h.root, "big.bin")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "over-quota download must be 429"
    );
}

#[tokio::test]
async fn test_download_allowed_under_quota_and_records_usage() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;

    let repo =
        homevault::storage::transfer_quota_repo::TransferQuotaRepository::new(h.state.db.pool());
    repo.set_limits(
        homevault::storage::transfer_quota_repo::QuotaLimits::lifetime(
            "user", "bob", false, 0, true, 1_000_000,
        ),
    )
    .await
    .expect("set quota");

    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("ok.bin"), vec![7u8; 2048]).unwrap();

    let (status, _) = send_raw(
        &mut r,
        Method::GET,
        &format!("/api/explorer/download?path={}", p(&h.root, "ok.bin")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let q = repo.get("user", "bob").await.unwrap();
    assert_eq!(q.download_used_bytes, 2048, "usage was not recorded");
}

#[tokio::test]
async fn test_upload_blocked_when_quota_exceeded() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;

    homevault::storage::transfer_quota_repo::TransferQuotaRepository::new(h.state.db.pool())
        .set_limits(
            homevault::storage::transfer_quota_repo::QuotaLimits::lifetime(
                "user", "bob", true, 8, false, 0,
            ),
        )
        .await
        .expect("set quota");

    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("incoming")).unwrap();
    let (status, body) = send_upload(
        &mut r,
        &format!("/api/explorer/upload?path={}", p(&h.root, "incoming")),
        Some(&token),
        "toobig.txt",
        b"way over eight bytes",
    )
    .await;
    assert_clean_rejection(status, &body);
    assert!(
        !h.root.join("incoming/toobig.txt").exists(),
        "the over-quota upload must not survive"
    );
}

// ===========================================================================
// 6. Trash lifecycle
// ===========================================================================

#[tokio::test]
async fn test_trash_list_restore_then_purge() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let file = h.root.join("throwaway.txt");
    std::fs::write(&file, b"data").unwrap();

    // trash it
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/trash?path={}", file.display()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert!(
        !file.exists(),
        "trashed file must leave its original location"
    );

    // list — find its id
    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash",
        Some(&token),
        None,
    )
    .await;
    let entries = body["data"].as_array().expect("trash list is an array");
    let entry = entries
        .iter()
        .find(|e| e["name"] == json!("throwaway.txt"))
        .expect("trashed file not listed");
    let id = entry["id"].as_str().unwrap().to_string();

    // restore
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/trash/restore?id={id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"data",
        "restore did not bring the file back"
    );

    // trash again, then purge by id
    send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/trash?path={}", file.display()),
        Some(&token),
        None,
    )
    .await;
    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash",
        Some(&token),
        None,
    )
    .await;
    let id = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == json!("throwaway.txt"))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (_, body) = send(
        &mut r,
        Method::DELETE,
        &format!("/api/explorer/trash/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash",
        Some(&token),
        None,
    )
    .await;
    assert!(
        !body["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == json!("throwaway.txt")),
        "purged item still listed"
    );
}

#[tokio::test]
async fn test_empty_trash_clears_everything() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    for name in ["one.txt", "two.txt", "three.txt"] {
        let f = h.root.join(name);
        std::fs::write(&f, b"x").unwrap();
        send(
            &mut r,
            Method::POST,
            &format!("/api/explorer/trash?path={}", f.display()),
            Some(&token),
            None,
        )
        .await;
    }

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash",
        Some(&token),
        None,
    )
    .await;
    assert!(body["data"].as_array().unwrap().len() >= 3);

    let (_, body) = send(
        &mut r,
        Method::DELETE,
        "/api/explorer/trash",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        body["data"].as_array().unwrap().len(),
        0,
        "trash not emptied: {body}"
    );
}

#[tokio::test]
async fn test_restore_unknown_id_fails_cleanly() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/trash/restore?id=00000000-0000-0000-0000-000000000000",
        Some(&token),
        None,
    )
    .await;
    assert_clean_rejection(status, &body);
}

// ===========================================================================
// 6b. Trash retention policy
// ===========================================================================

#[tokio::test]
async fn test_trash_policy_defaults_are_readable_by_any_signed_in_user() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash/policy",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], json!(true), "{body}");
    // Documented defaults: a month, 10 GiB.
    assert_eq!(body["data"]["retention_days"], json!(30));
    assert_eq!(body["data"]["max_bytes"], json!(10u64 * 1024 * 1024 * 1024));
}

#[tokio::test]
async fn test_trash_policy_update_is_admin_only() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/trash/policy",
        Some(&token),
        Some(json!({"retention_days": 7, "max_bytes": 0})),
    )
    .await;
    assert_clean_rejection(status, &body);
}

#[tokio::test]
async fn test_trash_policy_admin_can_save_and_read_it_back() {
    let h = setup().await;
    create_test_user(&h.state, "root", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "root", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/trash/policy",
        Some(&token),
        Some(json!({"retention_days": 7, "max_bytes": 0})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["retention_days"], json!(7));
    assert_eq!(body["data"]["max_bytes"], json!(0));

    // Zero is a real value ("limit off"), not a rejection or a reset to the
    // default — a fresh GET must return exactly what was saved.
    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash/policy",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["data"]["retention_days"], json!(7));
    assert_eq!(body["data"]["max_bytes"], json!(0));
}

#[tokio::test]
async fn test_trash_purge_now_honours_a_disabled_policy() {
    // A policy with both limits at 0 means "keep everything": `purge-now` must
    // report a clean no-op and leave every trashed item in place. (The age and
    // size rules themselves are covered by the `browser::trash_policy_tests`
    // unit tests; this exercises the endpoint end-to-end without risking real
    // trash on the host.)
    let h = setup().await;
    create_test_user(&h.state, "root", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "root", "Password123!").await;

    let file = h.root.join("keep-me.txt");
    std::fs::write(&file, b"data").unwrap();
    send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/trash?path={}", file.display()),
        Some(&token),
        None,
    )
    .await;

    let (status, body) = send(
        &mut r,
        Method::PUT,
        "/api/explorer/trash/policy",
        Some(&token),
        Some(json!({"retention_days": 0, "max_bytes": 0})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], json!(true), "{body}");

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/trash/purge-now",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["purged"], json!(0), "{body}");
    assert_eq!(body["data"]["freed_bytes"], json!(0), "{body}");

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/trash",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1, "{body}");
}

#[tokio::test]
async fn test_trash_purge_now_is_admin_only() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/trash/purge-now",
        Some(&token),
        None,
    )
    .await;
    assert_clean_rejection(status, &body);
}

// ===========================================================================
// 7. Validation / edge cases
// ===========================================================================

#[tokio::test]
async fn test_delete_nonexistent_path_fails_cleanly() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/delete?path={}", p(&h.root, "does-not-exist")),
        Some(&token),
        None,
    )
    .await;
    assert_clean_rejection(status, &body);
}

#[tokio::test]
async fn test_thumbnail_on_non_image_is_bad_request() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("plain.txt"), b"not an image").unwrap();
    let (status, _) = send_raw(
        &mut r,
        Method::GET,
        &format!("/api/explorer/thumbnail?path={}", p(&h.root, "plain.txt")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_disks_returns_the_six_categories() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/disks",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for key in ["system", "internal", "raid", "external", "cloud", "network"] {
        assert!(
            body["data"][key].is_array(),
            "missing category {key}: {body}"
        );
    }
}

/// ROADMAP X.1 — the disk scan runs on the blocking pool, not on the runtime.
///
/// The scan reads `/proc/mounts`, stats every mount, and shells out to `lsblk`
/// and `df`; all of it used to happen straight inside the async handler, so a
/// slow disk parked a Tokio worker for the whole scan. A shim stands in for
/// `lsblk` here: the scan is started, and a second request must be served
/// **before** it finishes. On the single-threaded test runtime the old shape
/// could not serve anything until the scan returned, so the assertion pins the
/// offload rather than a timing threshold.
#[tokio::test]
async fn test_disk_scan_does_not_block_the_runtime() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    // Only the shim is on PATH: `df` is missing (usage figures fall back to 0)
    // and `lsblk` answers after a pause.
    let shim_dir = tempfile::tempdir().expect("shim dir");
    let shim = shim_dir.path().join("lsblk");
    std::fs::write(
        &shim,
        "#!/bin/sh\nPATH=/usr/bin:/bin\nsleep 2\necho 'PATH=\"/dev/sdz1\" NAME=\"sdz1\" TYPE=\"disk\"'\n",
    )
    .expect("write shim");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
            .expect("chmod shim");
    }
    let previous_path = std::env::var("PATH").ok();
    std::env::set_var("PATH", shim_dir.path());
    let scan_started = std::time::Instant::now();

    let mut disks_router = r.clone();
    let disks_token = token.clone();
    let disks = tokio::spawn(async move {
        send(
            &mut disks_router,
            Method::GET,
            "/api/explorer/disks",
            Some(&disks_token),
            None,
        )
        .await
    });

    // Let the scan reach its `lsblk` call, then serve another request.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let list_uri = format!("/api/explorer/list?path={}", h.root.to_string_lossy());
    let (status, _) = send(&mut r, Method::GET, &list_uri, Some(&token), None).await;
    let scan_still_running = !disks.is_finished();

    if let Some(path) = previous_path {
        std::env::set_var("PATH", path);
    }

    assert_eq!(status, StatusCode::OK);
    assert!(
        scan_still_running,
        "the list request was only served after the disk scan returned — the \
         scan is blocking the async runtime (ROADMAP X.1)"
    );

    let (status, body) = disks.await.expect("disk scan task");
    assert_eq!(status, StatusCode::OK, "{body}");
    for key in ["system", "internal", "raid", "external", "cloud", "network"] {
        assert!(
            body["data"][key].is_array(),
            "missing category {key}: {body}"
        );
    }
    // And the scan really went through the subprocess path (the shim slept),
    // so the offload assertion above is not passing on a no-op scan.
    assert!(
        scan_started.elapsed() >= std::time::Duration::from_millis(1500),
        "the disk scan never reached `lsblk` — the shim was not on PATH"
    );
}

#[tokio::test]
async fn test_list_defaults_to_root_for_admin() {
    let h = setup().await;
    create_test_user(&h.state, "root_admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "root_admin", "Password123!").await;

    // No `path` param → handler defaults to "/", admin may read it.
    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/list",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["path"], json!("/"));
}

// ===========================================================================
// 4. Labelled roots, inline save, safe-eject, ZFS snapshot browsing,
//    server-side favorites, and the copy/move/upload collision strategy
//    (`?strategy=`).
// ===========================================================================

/// Every new endpoint rejects a request with no session token (or a bogus
/// one) — same bar as the rest of the Explorer API.
#[tokio::test]
async fn test_new_endpoints_reject_missing_and_bogus_token() {
    let h = setup().await;
    let mut r = explorer_router(h.state.clone());

    let cases: &[(Method, &str, Option<Value>)] = &[
        (Method::GET, "/api/explorer/roots", None),
        (
            Method::POST,
            "/api/explorer/save",
            Some(json!({"path": "/tmp/x.txt", "content": "hi"})),
        ),
        (Method::POST, "/api/explorer/eject?path=/media/usb", None),
        (Method::GET, "/api/explorer/snapshots?path=/tmp", None),
        (Method::GET, "/api/explorer/favorites", None),
        (
            Method::POST,
            "/api/explorer/favorites",
            Some(json!({"path": "/tmp/x"})),
        ),
        (
            Method::DELETE,
            "/api/explorer/favorites",
            Some(json!({"path": "/tmp/x"})),
        ),
    ];

    for (method, uri, body) in cases {
        let (status, resp) = send(&mut r, method.clone(), uri, None, body.clone()).await;
        assert_ne!(status, StatusCode::OK, "{method} {uri} unauthenticated");
        assert_eq!(
            resp["success"],
            json!(false),
            "{method} {uri} missing token"
        );

        let (status, resp) = send(
            &mut r,
            method.clone(),
            uri,
            Some("not-a-real-token"),
            body.clone(),
        )
        .await;
        assert_ne!(status, StatusCode::OK, "{method} {uri} bogus token");
        assert_eq!(resp["success"], json!(false), "{method} {uri} bogus token");
    }
}

/// `GET /roots` lists the sidebar starting points: at minimum the allowed
/// root the PathGuard is scoped to, each carrying a machine `kind` key.
#[tokio::test]
async fn test_roots_lists_the_allowed_root_with_a_kind() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/roots",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let roots = body["data"].as_array().expect("data is an array");
    assert!(
        !roots.is_empty(),
        "at least the scoped root must be listed: {body}"
    );
    let root_str = h.root.to_string_lossy().to_string();
    let scoped = roots
        .iter()
        .find(|r| r["path"] == json!(root_str))
        .unwrap_or_else(|| panic!("scoped root {root_str} not in {body}"));
    assert!(
        scoped["kind"].is_string(),
        "each root carries a kind: {scoped}"
    );
    assert!(scoped["name"].is_string());
}

/// The inline editor writes a text file through an atomic temp + rename, and
/// overwrites an existing one in place.
#[tokio::test]
async fn test_save_writes_and_overwrites_a_text_file() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let target = p(&h.root, "notes.md");

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/save",
        Some(&token),
        Some(json!({"path": target, "content": "# first\n"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        std::fs::read_to_string(h.root.join("notes.md")).unwrap(),
        "# first\n"
    );

    let (status, _) = send(
        &mut r,
        Method::POST,
        "/api/explorer/save",
        Some(&token),
        Some(json!({"path": target, "content": "# second\nmore"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(h.root.join("notes.md")).unwrap(),
        "# second\nmore"
    );

    // No `.hvsave-*` temp debris left behind.
    let debris: Vec<_> = std::fs::read_dir(&h.root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("hvsave"))
        .collect();
    assert!(debris.is_empty(), "temp files left: {debris:?}");
}

#[tokio::test]
async fn test_save_rejects_a_path_outside_the_allowed_root() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/save",
        Some(&token),
        Some(json!({"path": "/etc/hv-should-not-write", "content": "x"})),
    )
    .await;
    assert_clean_rejection(status, &body);
    assert!(!std::path::Path::new("/etc/hv-should-not-write").exists());
}

#[tokio::test]
async fn test_save_rejects_a_directory_and_an_oversized_payload() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir(h.root.join("adir")).unwrap();
    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/save",
        Some(&token),
        Some(json!({"path": p(&h.root, "adir"), "content": "x"})),
    )
    .await;
    assert_clean_rejection(status, &body);

    // A payload larger than the editor's 5 MiB cap must never land on disk.
    // (Axum's own request-body limit already refuses it well before the
    // handler's `MAX_EDIT_BYTES` check — either way, no file is written and
    // nothing 500s.)
    let big = "a".repeat(5 * 1024 * 1024 + 1);
    let (status, _) = send(
        &mut r,
        Method::POST,
        "/api/explorer/save",
        Some(&token),
        Some(json!({"path": p(&h.root, "big.txt"), "content": big})),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "an oversized save must be refused");
    assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!h.root.join("big.txt").exists());
}

/// Safe-eject is admin-only, and a path that is not a real removable mount
/// point is refused before any `umount` runs.
#[tokio::test]
async fn test_eject_is_admin_only_and_refuses_a_non_mount_path() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    create_test_user(&h.state, "root_admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());

    let bob = login(&mut r, "bob", "Password123!").await;
    let (status, _) = send(
        &mut r,
        Method::POST,
        "/api/explorer/eject?path=/media/whatever",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin must be 403");

    let admin = login(&mut r, "root_admin", "Password123!").await;
    let fake_mount = p(&h.root, "not-a-mount");
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/eject?path={fake_mount}"),
        Some(&admin),
        None,
    )
    .await;
    // Never a 500: the path isn't in /proc/mounts → clean "not a mount point".
    assert_clean_rejection(status, &body);
}

/// `GET /snapshots` on a plain (non-ZFS) path returns an empty list, never
/// an error.
#[tokio::test]
async fn test_snapshots_is_empty_for_a_non_zfs_path() {
    let h = setup().await;
    create_test_user(&h.state, "root_admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "root_admin", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/snapshots?path={}", p(&h.root, "")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().map(|a| a.len()), Some(0));
}

/// Favorites round-trip through the server-side store, scoped per user.
#[tokio::test]
async fn test_favorites_add_list_remove_lifecycle() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let fav_path = p(&h.root, "project");

    let (status, _) = send(
        &mut r,
        Method::POST,
        "/api/explorer/favorites",
        Some(&token),
        Some(json!({"path": fav_path, "label": "Project"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/favorites",
        Some(&token),
        None,
    )
    .await;
    let favs = body["data"].as_array().expect("array");
    assert_eq!(favs.len(), 1);
    assert_eq!(favs[0]["path"], json!(fav_path));
    assert_eq!(favs[0]["label"], json!("Project"));

    let (status, _) = send(
        &mut r,
        Method::DELETE,
        "/api/explorer/favorites",
        Some(&token),
        Some(json!({"path": fav_path})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/favorites",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().map(|a| a.len()), Some(0));
}

#[tokio::test]
async fn test_favorites_add_rejects_an_empty_or_root_path() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    for bad in ["", "/"] {
        let (status, body) = send(
            &mut r,
            Method::POST,
            "/api/explorer/favorites",
            Some(&token),
            Some(json!({"path": bad})),
        )
        .await;
        assert_clean_rejection(status, &body);
    }
}

/// Tags are scoped to the signed-in user, confined to browsable paths and idempotent.
#[tokio::test]
async fn test_file_tags_are_private_validated_and_removable() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    create_test_user(&h.state, "alice", "Password123!", 1).await;
    let mut router = explorer_router(h.state.clone());
    let bob = login(&mut router, "bob", "Password123!").await;
    let alice = login(&mut router, "alice", "Password123!").await;
    let file = h.root.join("tagged-notes.txt");
    std::fs::write(&file, b"tagged content").unwrap();
    let file_path = file.to_string_lossy().to_string();

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/explorer/tags",
        Some(&bob),
        Some(json!({"path": file_path, "tag": "  Family  "})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = send(
        &mut router,
        Method::GET,
        &format!("/api/explorer/tags?path={}", urlencode(&file_path)),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    let (_, body) = send(
        &mut router,
        Method::GET,
        "/api/explorer/tags",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 0);

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/explorer/tags",
        Some(&bob),
        Some(json!({"path": "/etc/passwd", "tag": "private"})),
    )
    .await;
    assert_clean_rejection(status, &body);
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/explorer/tags",
        Some(&bob),
        Some(json!({"path": file_path, "tag": "../secret"})),
    )
    .await;
    assert_clean_rejection(status, &body);

    // A tag on a path that is gone must still be removable: the sidebar × is
    // how a user clears the label a deleted file left behind, and requiring
    // the file to still exist turned that button into a dead control.
    let gone = h.root.join("deleted-later.txt");
    std::fs::write(&gone, b"gone soon").unwrap();
    let gone_path = gone.to_string_lossy().to_string();
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/explorer/tags",
        Some(&bob),
        Some(json!({"path": gone_path, "tag": "Stale"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    std::fs::remove_file(&gone).unwrap();
    let (status, body) = send(
        &mut router,
        Method::DELETE,
        "/api/explorer/tags",
        Some(&bob),
        Some(json!({"path": gone_path, "tag": "Stale"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = send(
        &mut router,
        Method::GET,
        "/api/explorer/tags",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1, "{body}");

    // A tag that is not the caller's own is `NotFound` for everyone else, and
    // removing one does not require the path to be reachable.
    let (status, body) = send(
        &mut router,
        Method::DELETE,
        "/api/explorer/tags",
        Some(&alice),
        Some(json!({"path": gone_path, "tag": "Stale"})),
    )
    .await;
    assert_clean_rejection(status, &body);

    let (status, _) = send(
        &mut router,
        Method::DELETE,
        "/api/explorer/tags",
        Some(&bob),
        Some(json!({"path": file_path, "tag": "Family"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&mut router, Method::GET, "/api/explorer/tags", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// `?strategy=keep_both` must not clobber an existing destination — it
/// writes a ` (1)` sibling instead.
#[tokio::test]
async fn test_copy_keep_both_strategy_preserves_the_existing_destination() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("src.txt"), b"NEW").unwrap();
    std::fs::write(h.root.join("dst.txt"), b"ORIGINAL").unwrap();

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}&strategy=keep_both",
            p(&h.root, "src.txt"),
            p(&h.root, "dst.txt")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::fs::read(h.root.join("dst.txt")).unwrap(), b"ORIGINAL");
    assert_eq!(std::fs::read(h.root.join("dst (1).txt")).unwrap(), b"NEW");
}

/// `?strategy=skip` leaves an existing destination exactly as it was.
#[tokio::test]
async fn test_copy_skip_strategy_leaves_the_destination_untouched() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("src.txt"), b"NEW").unwrap();
    std::fs::write(h.root.join("dst.txt"), b"ORIGINAL").unwrap();

    let (status, _) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}&strategy=skip",
            p(&h.root, "src.txt"),
            p(&h.root, "dst.txt")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(std::fs::read(h.root.join("dst.txt")).unwrap(), b"ORIGINAL");
    assert!(!h.root.join("dst (1).txt").exists());
}

// ===========================================================================
// 8. Transfers v2 — HTTP ranges, short-lived tickets, resumable uploads,
//    integrity digests, and the tightened rename/delete guards.
// ===========================================================================

/// `Range: bytes=a-b` must answer 206 with exactly the requested slice, and
/// an unsatisfiable range must be 416 — this is what makes downloads
/// resumable and video seeking possible.
#[tokio::test]
async fn test_download_supports_range_requests() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(h.root.join("blob.bin"), &payload).unwrap();
    let uri = format!("/api/explorer/download?path={}", p(&h.root, "blob.bin"));

    let (status, bytes) = send_raw_headers(
        &mut r,
        Method::GET,
        &uri,
        Some(&token),
        None,
        &[("range", "bytes=100-199")],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes, payload[100..200], "range body differs");

    // Suffix form: the last 50 bytes.
    let (status, bytes) = send_raw_headers(
        &mut r,
        Method::GET,
        &uri,
        Some(&token),
        None,
        &[("range", "bytes=-50")],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes, payload[4950..]);

    // Beyond EOF → 416.
    let (status, _) = send_raw_headers(
        &mut r,
        Method::GET,
        &uri,
        Some(&token),
        None,
        &[("range", "bytes=999999-")],
    )
    .await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
}

/// A small download carries an `X-Content-Sha256` header matching the file.
#[tokio::test]
async fn test_download_sends_integrity_digest() {
    use sha2::{Digest, Sha256};
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let payload = b"digest me".to_vec();
    std::fs::write(h.root.join("d.bin"), &payload).unwrap();

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!(
            "/api/explorer/download?path={}",
            p(&h.root, "d.bin")
        ))
        .header("x-session-token", &token)
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = ServiceExt::<Req>::ready(&mut r)
        .await
        .unwrap()
        .call(req)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let digest = resp
        .headers()
        .get("x-content-sha256")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .expect("X-Content-Sha256 header missing");
    let expected: String = Sha256::digest(&payload)
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    assert_eq!(digest, expected);
}

/// The download-ticket flow: mint a ticket with a session, then download with
/// no session header at all; the ticket is single-use.
#[tokio::test]
async fn test_download_ticket_is_single_use_and_session_free() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let payload: Vec<u8> = (0..1000u32).map(|i| (i % 97) as u8).collect();
    std::fs::write(h.root.join("t.bin"), &payload).unwrap();

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/download-ticket?path={}", p(&h.root, "t.bin")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ticket = body["data"]["ticket"].as_str().expect("ticket").to_string();
    let uri = format!(
        "/api/explorer/download?path={}&ticket={}",
        p(&h.root, "t.bin"),
        ticket
    );

    // No session header — the ticket is the authorisation.
    let (status, bytes) = send_raw_headers(&mut r, Method::GET, &uri, None, None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, payload);

    // Single-use: the same ticket cannot be replayed.
    let (status, _) = send_raw_headers(&mut r, Method::GET, &uri, None, None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// A thumbnail ticket authorises `<img>` requests without the session token in
/// the URL; an invalid ticket is rejected.
#[tokio::test]
async fn test_thumbnail_ticket_authenticates_without_session() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("plain.txt"), b"not an image").unwrap();

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/thumbnail-ticket?path={}", h.root.display()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ticket = body["data"]["ticket"].as_str().expect("ticket").to_string();

    // With the ticket and no session, auth passes and we reach the image
    // gate → 400 (not 401).
    let uri = format!(
        "/api/explorer/thumbnail?path={}&ticket={}",
        p(&h.root, "plain.txt"),
        ticket
    );
    let (status, _) = send_raw_headers(&mut r, Method::GET, &uri, None, None, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A garbage ticket is unauthorised.
    let (status, _) = send_raw_headers(
        &mut r,
        Method::GET,
        &format!(
            "/api/explorer/thumbnail?path={}&ticket=deadbeef",
            p(&h.root, "plain.txt")
        ),
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// Sends one raw binary chunk to the resumable-upload endpoint.
async fn send_chunk(
    router: &mut Router,
    session_id: &str,
    offset: usize,
    bytes: &[u8],
    token: Option<&str>,
) -> (StatusCode, Value) {
    let uri = format!("/api/explorer/upload/chunk?session_id={session_id}&offset={offset}");
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/octet-stream");
    if let Some(t) = token {
        req = req.header("x-session-token", t);
    }
    let req = req.body(axum::body::Body::from(bytes.to_vec())).unwrap();
    let resp = ServiceExt::<Req>::ready(router)
        .await
        .unwrap()
        .call(req)
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json =
        serde_json::from_slice(&body).unwrap_or(json!({"raw": String::from_utf8_lossy(&body)}));
    (status, json)
}

/// A file uploaded in chunks is byte-identical, reports a checksum, and
/// leaves no temp debris.
#[tokio::test]
async fn test_chunked_upload_roundtrip() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("incoming")).unwrap();
    let payload: Vec<u8> = (0..20000u32).map(|i| (i % 251) as u8).collect();

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=chunked.bin&size={}",
            p(&h.root, "incoming"),
            payload.len()
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sid = body["data"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let chunk = 8192usize;
    let mut offset = 0usize;
    while offset < payload.len() {
        let end = (offset + chunk).min(payload.len());
        let (status, body) =
            send_chunk(&mut r, &sid, offset, &payload[offset..end], Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["offset"].as_u64(), Some(end as u64));
        offset = end;
    }

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/upload/complete?session_id={sid}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["checksum"].is_string(), "{body}");
    assert_eq!(
        std::fs::read(h.root.join("incoming/chunked.bin")).unwrap(),
        payload
    );

    let debris: Vec<_> = std::fs::read_dir(h.root.join("incoming"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("hvupl"))
        .collect();
    assert!(debris.is_empty(), "temp upload debris left: {debris:?}");
}

/// An out-of-order chunk is rejected with the server's authoritative offset,
/// so the client can resume from there.
#[tokio::test]
async fn test_chunked_upload_offset_mismatch_reports_offset() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;
    std::fs::create_dir_all(h.root.join("incoming")).unwrap();

    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=x.bin&size=10",
            p(&h.root, "incoming")
        ),
        Some(&token),
        None,
    )
    .await;
    let sid = body["data"]["session_id"].as_str().unwrap().to_string();

    let (status, body) = send_chunk(&mut r, &sid, 5, b"hello", Some(&token)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["offset"].as_u64(),
        Some(0),
        "must report the real offset"
    );
}

/// Aborting a resumable upload removes its partial temp file.
#[tokio::test]
async fn test_chunked_upload_abort_removes_temp() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;
    std::fs::create_dir_all(h.root.join("incoming")).unwrap();

    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=abort.bin&size=100",
            p(&h.root, "incoming")
        ),
        Some(&token),
        None,
    )
    .await;
    let sid = body["data"]["session_id"].as_str().unwrap().to_string();
    send_chunk(&mut r, &sid, 0, b"partial", Some(&token)).await;

    let (status, body) = send(
        &mut r,
        Method::DELETE,
        &format!("/api/explorer/upload/session?session_id={sid}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let leftovers: Vec<_> = std::fs::read_dir(h.root.join("incoming"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("hvupl"))
        .collect();
    assert!(leftovers.is_empty(), "abort left temp files: {leftovers:?}");
    assert!(!h.root.join("incoming/abort.bin").exists());
}

/// A non-admin cannot rename a file out of the allowed root (the destination
/// was never validated before).
#[tokio::test]
async fn test_rename_outside_allowed_root_is_rejected() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("move-me.txt"), b"x").unwrap();
    let escape = "/etc/hv-rename-escape.txt";
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/rename?path={}&new_name={}",
            p(&h.root, "move-me.txt"),
            escape
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        body["success"],
        json!(false),
        "rename escape must be denied: {body}"
    );
    assert!(h.root.join("move-me.txt").exists(), "source must stay put");
    assert!(
        !std::path::Path::new(escape).exists(),
        "nothing must escape"
    );
}

/// Permanent delete is admin-only; a regular user is forbidden.
#[tokio::test]
async fn test_permanent_delete_is_admin_only() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("keep.txt"), b"x").unwrap();
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/delete?path={}", p(&h.root, "keep.txt")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(h.root.join("keep.txt").exists(), "file must not be deleted");
}

// ===========================================================================
// 5. Recents, fuzzy search, file history, network discovery, drive format.
// ===========================================================================

/// Recents lifecycle: touch → list (newest first) → clear, scoped per user.
#[tokio::test]
async fn test_recents_touch_list_clear_lifecycle() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("docs")).unwrap();
    let docs = p(&h.root, "docs");

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/recents",
        Some(&token),
        Some(json!({"path": docs})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(true));

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/recents",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let recents = body["data"].as_array().expect("data is an array");
    assert_eq!(recents.len(), 1);
    assert_eq!(recents[0]["path"], json!(docs));

    let (status, body) = send(
        &mut r,
        Method::DELETE,
        "/api/explorer/recents",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/recents",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().unwrap().len(), 0);
}

/// A recent outside the user's allowed roots is rejected, and recents never
/// leak across users.
#[tokio::test]
async fn test_recents_reject_outside_root_and_isolate_users() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    create_test_user(&h.state, "alice", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let bob = login(&mut r, "bob", "Password123!").await;
    let alice = login(&mut r, "alice", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/recents",
        Some(&bob),
        Some(json!({"path": "/etc"})),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(false), "outside-root touch denied");

    std::fs::create_dir_all(h.root.join("shared")).unwrap();
    let shared = p(&h.root, "shared");
    let (status, _) = send(
        &mut r,
        Method::POST,
        "/api/explorer/recents",
        Some(&bob),
        Some(json!({"path": shared})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/recents",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(
        body["data"].as_array().unwrap().len(),
        0,
        "alice must not see bob's recents"
    );
}

/// `?fuzzy=true` finds a subsequence match the plain substring search misses.
#[tokio::test]
async fn test_search_fuzzy_finds_subsequence_match() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("readme.md"), b"hello").unwrap();
    let root = h.root.to_string_lossy().to_string();

    let (_, plain) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/search?path={root}&query=rdm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(plain["data"]["count"], json!(0));

    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/search?path={root}&query=rdm&fuzzy=true"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["fuzzy"], json!(true));
    let results = body["data"]["results"].as_array().expect("results array");
    assert!(
        results.iter().any(|e| e["name"] == json!("readme.md")),
        "fuzzy rdm must surface readme.md: {body}"
    );
}

/// History answers the live-file stat plus a (possibly empty) version list.
#[tokio::test]
async fn test_history_reports_current_file_and_versions() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("notes.txt"), b"v1").unwrap();
    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/history?path={}", p(&h.root, "notes.txt")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["current"]["exists"], json!(true));
    assert!(body["data"]["versions"].is_array());
}

/// Network discovery is best-effort: authenticated callers always get a
/// shaped answer, even with no discovery tools on the box.
#[tokio::test]
async fn test_network_discovery_returns_shaped_answer() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let (status, unauth) = send(
        &mut r,
        Method::GET,
        "/api/explorer/network-discovery",
        None,
        None,
    )
    .await;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(unauth["success"], json!(false));

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/network-discovery",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["count"].is_number());
    assert!(body["data"]["neighbours"].is_array());
    // ...and it says whether the host can look at all: an empty list on a box
    // without `smbtree`/`avahi-browse` used to read as "no NAS on this LAN".
    assert!(
        body["data"]["tools"]["smbtree"].is_boolean(),
        "the answer must report whether smbtree exists: {body}"
    );
    assert!(body["data"]["tools"]["avahi"].is_boolean(), "{body}");
}

/// Drive formatting is admin-only and validates before touching anything.
#[tokio::test]
async fn test_format_is_admin_only_and_validates() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    create_test_user(&h.state, "root2", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let user = login(&mut r, "bob", "Password123!").await;
    let admin = login(&mut r, "root2", "Password123!").await;

    let (status, _) = send(
        &mut r,
        Method::POST,
        "/api/explorer/format",
        Some(&user),
        Some(json!({"device": "/dev/sdz1", "fstype": "ext4"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    for bad in [
        json!({"device": "/etc/passwd", "fstype": "ext4"}),
        json!({"device": "/dev/sdz1", "fstype": "ntfs"}),
        json!({"device": "/dev/sdz1", "fstype": "exfat", "label": "WAY-TOO-LONG-LABEL"}),
    ] {
        let (status, body) = send(
            &mut r,
            Method::POST,
            "/api/explorer/format",
            Some(&admin),
            Some(bad),
        )
        .await;
        assert_ne!(status, StatusCode::OK, "{body}");
        assert_eq!(body["success"], json!(false), "{body}");
    }
}

// ===========================================================================
// 10. ROADMAP item 10 — extraction safety, watcher tickets, upload ownership,
//     the admin delete guard
// ===========================================================================

/// An item whose name starts with `-` must not be swallowed as a flag by the
/// compression tools (`--` separator) and the archive must really contain it.
#[tokio::test]
async fn test_compress_survives_dash_named_files() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::write(h.root.join("-dash-name.txt"), b"dash").unwrap();
    let archive = h.root.join("bundle-dash.tar.gz");

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/compress",
        Some(&token),
        Some(json!({
            "paths": [p(&h.root, "-dash-name.txt")],
            "destination": archive.to_string_lossy(),
            "format": "tar.gz"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(true), "{body}");
    assert!(archive.exists());
}

/// POST delete is admin-only and (ROADMAP 10.4) an admin — who has no root
/// confinement anywhere else — still deletes through the PathGuard here, is
/// refused for a *browsing root itself*, and is refused outside the roots
/// unless the target is appliance scratch (`/tmp`, `$TMPDIR`, `/var/tmp`).
#[tokio::test]
async fn test_admin_delete_confined_by_path_guard_and_refuses_roots() {
    let h = setup().await;
    create_test_user(&h.state, "admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "admin", "Password123!").await;

    // Deleting the browsing root itself is refused, and the root survives.
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/delete?path={}", h.root.to_string_lossy()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("browsing root"),
        "{body}"
    );
    assert!(h.root.is_dir(), "the browsing root must survive");

    // Doctrine test (deliberately a non-existent absolute path): a regression
    // back to the unguarded delete would answer "not found"; the guard
    // rejects it before any filesystem work with the access-denied message.
    let (_, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/delete?path=/etc/does-not-exist-hv-test",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("outside allowed directory"),
        "the PathGuard must confine the admin delete: {body}"
    );

    // Normal deletes keep working inside the root.
    std::fs::write(h.root.join("doomed.txt"), b"bye").unwrap();
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/delete?path={}", p(&h.root, "doomed.txt")),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!h.root.join("doomed.txt").exists());
}

/// The scratch-area exemption on the admin delete.
///
/// Confinement alone was asymmetric: `mkdir`/upload accept any path for an
/// admin, so a folder the appliance created outside the roots (the E2E
/// suite's `/tmp/hv-fx-e2e-*`, a harness `tempdir()`) could be created but
/// never removed — which is exactly how E2E 13.1 failed. The exemption is
/// deliberately narrow: scratch areas only, never the rest of the
/// filesystem, and the browsing-root guard still wins.
#[tokio::test]
async fn test_admin_delete_allows_scratch_outside_roots_only() {
    let h = setup().await;
    create_test_user(&h.state, "admin", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "admin", "Password123!").await;

    // A directory under the OS temp dir but *outside* the PathGuard root is
    // removable — this is the `mkdir` → `delete` round-trip that used to fail.
    let scratch = std::env::temp_dir().join(format!("hv-scratch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(scratch.join("nested")).unwrap();
    std::fs::write(scratch.join("nested").join("f.txt"), b"x").unwrap();
    assert!(
        !h.root.starts_with(&scratch) && !scratch.starts_with(&h.root),
        "the probe must really sit outside the PathGuard root"
    );

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/delete?path={}", scratch.to_string_lossy()),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(true), "{body}");
    assert!(!scratch.exists(), "the scratch tree must be gone");

    // Outside the roots *and* outside scratch stays refused, whatever the
    // admin flag says.
    let (_, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/delete?path=/usr/local/does-not-exist-hv-test",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("outside allowed directory"),
        "a non-scratch path outside the roots must stay refused: {body}"
    );

    // The scratch exemption never overrides the browsing-root refusal.
    let root_str = h.root.to_string_lossy().to_string();
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/delete?path={root_str}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("browsing root"),
        "{body}"
    );
    assert!(h.root.is_dir(), "the browsing root must survive");
}

/// (ROADMAP 10.1) An archive whose member names traverse (`../…`) is refused
/// at the pre-flight listing stage — nothing is written anywhere. The evil
/// archive is written with `python3 -c` because GNU tar sanitises malicious
/// member names on the way in (a plain `tar -cf x -C d ../victim` stores
/// "victim.txt"), so the poison member must be stored by hand.
#[tokio::test]
async fn test_extract_refuses_traversal_tar_member() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let archive = h.root.join("evil.tar");
    let script = r#"
import sys, tarfile, io
t = tarfile.TarFile(name=sys.argv[1], mode="w")
info = tarfile.TarInfo("../victim.txt")
data = b"pwned"
info.size = len(data)
t.addfile(info, io.BytesIO(data))
t.close()
"#;
    assert!(craft_zip(script, &archive), "crafting an evil tar failed");
    // The archive really does carry the traversal name.
    let listing = std::process::Command::new("tar")
        .arg("-tf")
        .arg(&archive)
        .output()
        .expect("tar available");
    assert!(
        String::from_utf8_lossy(&listing.stdout).contains("../victim.txt"),
        "crafted archive lacks the traversal member: {listing:?}"
    );

    std::fs::create_dir_all(h.root.join("out")).unwrap();
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/extract?path={}&destination={}",
            archive.to_string_lossy(),
            p(&h.root, "out")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("escape the destination"),
        "{body}"
    );
    // Nothing extracted, nothing escaped.
    assert!(
        walkdir(&h.root.join("out")).is_empty(),
        "the traversal archive must not extract: {status}"
    );
    assert!(!h.root.join("victim.txt").exists());
}

/// Builds an archive with `python3 -c` when available, mirroring the
/// availability-gated pattern of the PAM suite.
fn craft_zip(script: &str, target: &Path) -> bool {
    std::process::Command::new("python3")
        .args(["-c", script, &target.to_string_lossy()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// (ROADMAP 10.1) A traversal zip (`../evil.txt` member stored in the archive)
/// is refused before anything is written.
#[tokio::test]
async fn test_extract_refuses_traversal_zip_member() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let archive = h.root.join("evil.zip");
    let script = r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as z:
    z.writestr("../evil.txt", "PWNED")
    z.writestr("ok/harmless.txt", "fine")
"#;
    assert!(craft_zip(script, &archive), "crafting an evil zip failed");

    std::fs::create_dir_all(h.root.join("out")).unwrap();
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/extract?path={}&destination={}",
            archive.to_string_lossy(),
            p(&h.root, "out")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("escape the destination"),
        "{body}"
    );
    assert!(walkdir(&h.root.join("out")).is_empty());
}

/// (ROADMAP 10.1) A zip that *contains symlink members* is refused outright:
/// the listing does not expose the targets, so they cannot be pre-verified.
#[tokio::test]
async fn test_extract_refuses_zip_containing_symlink() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let archive = h.root.join("link.zip");
    let script = r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as z:
    info = zipfile.ZipInfo("victim-link")
    info.create_system = 3
    info.external_attr = (0o120777 << 16)
    z.writestr(info, "/etc/passwd")
    z.writestr("ok.txt", "fine")
"#;
    assert!(craft_zip(script, &archive), "crafting a symlink zip failed");

    std::fs::create_dir_all(h.root.join("out")).unwrap();
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/extract?path={}&destination={}",
            archive.to_string_lossy(),
            p(&h.root, "out")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("symbolic link"),
        "{body}"
    );
    assert!(walkdir(&h.root.join("out")).is_empty());
}

/// (ROADMAP 10.1) The `.gz` single-file branch still extracts correctly — it
/// now streams decompression straight to disk instead of buffering the whole
/// payload in RAM.
#[tokio::test]
async fn test_extract_gz_streams_to_disk() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    let payload = b"stream me, do not buffer me".repeat(1024);
    std::fs::write(h.root.join("big.dat"), &payload).unwrap();
    let gz = h.root.join("big.dat.gz");
    let artefact = std::process::Command::new("gzip")
        .args(["-c", &h.root.join("big.dat").to_string_lossy()])
        .stdout(std::process::Stdio::from(
            std::fs::File::create(&gz).unwrap(),
        ))
        .output()
        .expect("gzip available");
    assert!(artefact.status.success());

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/extract?path={}&destination={}",
            gz.to_string_lossy(),
            p(&h.root, "out")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(true), "{body}");
    assert_eq!(
        std::fs::read(h.root.join("out/big.dat")).unwrap(),
        payload,
        "streamed contents differ"
    );
}

/// (ROADMAP 10.2) Watch tickets are bound to one path: they refuse a
/// different `?path=` (a valid-looking reuse for an unwatchable directory),
/// they are single-use, and with the right path they still open an SSE stream.
#[tokio::test]
async fn test_watch_ticket_is_bound_to_one_path() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;

    std::fs::create_dir_all(h.root.join("browsed")).unwrap();
    let (_, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/watch/ticket",
        Some(&token),
        Some(json!({"path": p(&h.root, "browsed")})),
    )
    .await;
    assert_eq!(body["success"], json!(true), "{body}");
    let ticket = body["data"]["ticket"].as_str().expect("ticket").to_string();

    // The ticket does NOT open any other path — sibling, child or prefix-nap.
    for other in ["browsed-other", "browsed/child", "browsedd"] {
        let (status, body) = send_raw_headers(
            &mut r,
            Method::GET,
            &format!(
                "/api/explorer/watch?ticket={}&path={}",
                ticket,
                p(&h.root, other)
            ),
            None,
            None,
            &[],
        )
        .await;
        assert_ne!(
            status,
            StatusCode::OK,
            "path {other} must be refused: {body:?}"
        );
    }

    // And the matching path does open the stream (headers-only check — the
    // body is the SSE stream itself, dropped right after the assertion).
    let uri = format!(
        "/api/explorer/watch?ticket={}&path={}",
        ticket,
        p(&h.root, "browsed")
    );
    let resp = ServiceExt::<Req>::ready(&mut r)
        .await
        .unwrap()
        .call(
            Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::OK
            && resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/event-stream")),
        "a valid ticket for the matching path must stream"
    );
    drop(resp);

    // Single use: the consumed ticket is dead, even for the original path.
    let (status, _) = send_raw_headers(
        &mut r,
        Method::GET,
        &format!(
            "/api/explorer/watch?ticket={}&path={}",
            ticket,
            p(&h.root, "browsed")
        ),
        None,
        None,
        &[],
    )
    .await;
    assert_ne!(status, StatusCode::OK);

    // A fabricated ticket is refused regardless of path.
    let (status, _) = send_raw_headers(
        &mut r,
        Method::GET,
        &format!(
            "/api/explorer/watch?ticket=forge&path={}",
            p(&h.root, "browsed")
        ),
        None,
        None,
        &[],
    )
    .await;
    assert_ne!(status, StatusCode::OK);
}

/// (ROADMAP 10.3) A resumable upload session belongs to the account that
/// opened it: another user cannot append to, finalise or abort it.
#[tokio::test]
async fn test_upload_sessions_belong_to_their_owner() {
    let h = setup().await;
    create_test_user(&h.state, "alice", "Password123!", 1).await;
    create_test_user(&h.state, "eve", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let alice = login(&mut r, "alice", "Password123!").await;
    let eve = login(&mut r, "eve", "Password123!").await;

    std::fs::create_dir_all(h.root.join("incoming")).unwrap();
    let (_, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=private.bin&size=5",
            p(&h.root, "incoming")
        ),
        Some(&alice),
        None,
    )
    .await;
    let sid = body["data"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    // Eve gets nothing — not the chunk write…
    let (status, body) = send_chunk(&mut r, &sid, 0, b"hello", Some(&eve)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        std::fs::read(h.root.join("incoming/private.bin")).unwrap_or_default(),
        b"",
        "must not write"
    );

    // …nor the finalise…
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/upload/complete?session_id={sid}"),
        Some(&eve),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // …nor the abort (session must survive Eve's fiddling).
    let (status, body) = send(
        &mut r,
        Method::DELETE,
        &format!("/api/explorer/upload/session?session_id={sid}"),
        Some(&eve),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Alice finishes her own upload in one chunk.
    let (status, body) = send_chunk(&mut r, &sid, 0, b"hello", Some(&alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/upload/complete?session_id={sid}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        std::fs::read(h.root.join("incoming/private.bin")).unwrap(),
        b"hello"
    );
}

/// (ROADMAP 10.3) Concurrent upload sessions are capped per user — a
/// client that leaks sessions cannot accumulate server state unboundedly.
#[tokio::test]
async fn test_upload_sessions_are_capped_per_user() {
    let h = setup().await;
    create_test_user(&h.state, "capped", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "capped", "Password123!").await;
    std::fs::create_dir_all(h.root.join("incoming")).unwrap();

    let mut sids = Vec::new();
    for i in 0..20 {
        let (_, body) = send(
            &mut r,
            Method::POST,
            &format!(
                "/api/explorer/upload/session?path={}&filename=c{i}.bin&size=1",
                p(&h.root, "incoming")
            ),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(body["success"], json!(true), "slot {i}: {body}");
        sids.push(body["data"]["session_id"].as_str().unwrap().to_string());
    }

    // The 21st slot is capped: the server says so AND creates no session.
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=c21.bin&size=1",
            p(&h.root, "incoming")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["success"], json!(false), "{body}");

    // Abort everything the test opened (also re-verifies ownership rules).
    for sid in &sids {
        let (status, _) = send(
            &mut r,
            Method::DELETE,
            &format!("/api/explorer/upload/session?session_id={sid}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
}

// ===========================================================================
// ROADMAP 10.5 / 10.6 — residual Explorer hardening
// ===========================================================================

/// Sends a chunk as a **stream** (several frames) rather than one buffered
/// body, which is the shape the endpoint now consumes.
async fn send_streamed_chunk(
    router: &mut Router,
    session_id: &str,
    offset: usize,
    frames: Vec<Vec<u8>>,
    token: &str,
) -> (StatusCode, Value) {
    let uri = format!("/api/explorer/upload/chunk?session_id={session_id}&offset={offset}");
    let stream = futures_util::stream::iter(
        frames
            .into_iter()
            .map(|f| Ok::<_, std::io::Error>(axum::body::Bytes::from(f))),
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/octet-stream")
        .header("x-session-token", token)
        .body(axum::body::Body::from_stream(stream))
        .unwrap();
    let resp = ServiceExt::<Req>::ready(router)
        .await
        .unwrap()
        .call(req)
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json =
        serde_json::from_slice(&body).unwrap_or(json!({"raw": String::from_utf8_lossy(&body)}));
    (status, json)
}

/// 10.6: a chunk delivered as several frames is written in order and advances
/// the offset by the total — the endpoint must not depend on the body being a
/// single in-memory buffer.
#[tokio::test]
async fn test_chunked_upload_accepts_a_streamed_body() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;
    std::fs::create_dir_all(h.root.join("incoming")).unwrap();

    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=streamed.bin&size={}",
            p(&h.root, "incoming"),
            payload.len()
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sid = body["data"]["session_id"].as_str().unwrap().to_string();

    // Three frames, none of which is the whole chunk.
    let frames = vec![
        payload[..1024].to_vec(),
        payload[1024..2048].to_vec(),
        payload[2048..].to_vec(),
    ];
    let (status, body) = send_streamed_chunk(&mut r, &sid, 0, frames, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["offset"].as_u64(), Some(4096), "{body}");

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/upload/complete?session_id={sid}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        std::fs::read(h.root.join("incoming/streamed.bin")).unwrap(),
        payload,
        "a streamed chunk must land byte for byte"
    );
}

/// 10.6: a chunk larger than the **declared** file size is `413` and advances
/// nothing — the client resumes from the offset it already had, and the temp
/// file is rolled back.
#[tokio::test]
async fn test_a_chunk_beyond_the_declared_size_is_refused_and_commits_nothing() {
    let h = setup().await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "bob", "Password123!").await;
    std::fs::create_dir_all(h.root.join("incoming")).unwrap();

    // A 10-byte file.
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=small.bin&size=10",
            p(&h.root, "incoming")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sid = body["data"]["session_id"].as_str().unwrap().to_string();

    // The first 10 bytes are accepted…
    let (status, body) = send_chunk(&mut r, &sid, 0, b"0123456789", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["offset"].as_u64(), Some(10));

    // …and a chunk past the end is a 413 that names the new offset to resume
    // at (unchanged, because nothing was committed).
    let (status, body) = send_chunk(&mut r, &sid, 10, b"overflow!", Some(&token)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["success"], json!(false), "{body}");
    assert_eq!(
        body["offset"].as_u64(),
        Some(10),
        "a refused chunk must not move the offset: {body}"
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("smaller chunk"),
        "{body}"
    );

    // The session still completes with exactly the 10 accepted bytes.
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!("/api/explorer/upload/complete?session_id={sid}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        std::fs::read(h.root.join("incoming/small.bin")).unwrap(),
        b"0123456789"
    );
}

/// 10.5: an admin path is normalised before it is used. `..` must not survive
/// into the value the handler works with — it did, on that branch, because
/// `validate_path_access` returned `PathBuf::from(path)` verbatim.
#[tokio::test]
async fn test_an_admin_path_is_normalised_not_echoed() {
    let h = setup().await;
    create_test_user(&h.state, "admin1", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "admin1", "Password123!").await;

    std::fs::create_dir_all(h.root.join("deep/nested")).unwrap();
    std::fs::write(h.root.join("deep/nested/target.txt"), b"ok").unwrap();

    // `deep/nested/../nested/target.txt` resolves to the same file; the listing
    // (and the download) must agree with the resolved path.
    let with_traversal = format!("{}/deep/nested/../nested", h.root.to_string_lossy());
    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", urlencode(&with_traversal)),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names: Vec<String> = body["data"]["entries"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| e["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        names.contains(&"target.txt".to_string()),
        "a `..` path must resolve to the real directory: {body}"
    );
}

/// 10.5: an admin still reaches outside the allowed roots — the fix normalises
/// the path, it does not confine the admin branch.
#[tokio::test]
async fn test_an_admin_path_outside_the_roots_still_works() {
    let h = setup().await;
    create_test_user(&h.state, "admin2", "Password123!", 2).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "admin2", "Password123!").await;

    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("elsewhere.txt"), b"x").unwrap();
    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!(
            "/api/explorer/list?path={}",
            urlencode(&outside.path().to_string_lossy())
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "admins are not confined to the allowed roots: {body}"
    );
}

/// 10.5: a non-admin is still confined, `..` included — the admin branch's
/// normalisation must not have loosened the confined one.
#[tokio::test]
async fn test_a_non_admin_traversal_is_still_refused() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    let escaping = format!("{}/../etc", h.root.to_string_lossy());
    let (status, body) = send(
        &mut r,
        Method::GET,
        &format!("/api/explorer/list?path={}", urlencode(&escaping)),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

// ===========================================================================
// HV-INT-01 — on-demand checksums
// ===========================================================================

/// `POST /api/explorer/checksum` on a small file answers inline with the real
/// digest (the known SHA-256 of "abc", so a swapped algorithm or a bug in the
/// read loop fails the test rather than the user).
#[tokio::test]
async fn test_checksum_inline_returns_the_real_digest() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;
    std::fs::write(h.root.join("abc.txt"), b"abc").unwrap();

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({"path": p(&h.root, "abc.txt")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["algorithm"], "sha256");
    assert_eq!(
        body["data"]["checksum"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(body["data"]["file_size"], 3);
}

#[tokio::test]
async fn test_checksum_accepts_every_supported_algorithm() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;
    std::fs::write(h.root.join("abc.txt"), b"abc").unwrap();

    let (_, sha512) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({"path": p(&h.root, "abc.txt"), "algorithm": "sha512"})),
    )
    .await;
    assert_eq!(sha512["data"]["algorithm"], "sha512");
    assert_eq!(
        sha512["data"]["checksum"].as_str().expect("digest").len(),
        128
    );

    let (_, blake3) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({"path": p(&h.root, "abc.txt"), "algorithm": "blake3"})),
    )
    .await;
    assert_eq!(blake3["data"]["algorithm"], "blake3");
    assert_eq!(
        blake3["data"]["checksum"],
        "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
    );
}

/// MD5 is what DSM offers and what this product deliberately refuses: an
/// unknown algorithm is a `400`, never a silent fallback to SHA-256.
#[tokio::test]
async fn test_checksum_refuses_an_unsupported_algorithm() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;
    std::fs::write(h.root.join("abc.txt"), b"abc").unwrap();

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({"path": p(&h.root, "abc.txt"), "algorithm": "md5"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap_or_default().contains("md5"),
        "{body}"
    );
}

/// `compare_with` is the "prove the copy is identical" case: equal files match,
/// different files do not, and the digest of both is reported.
#[tokio::test]
async fn test_checksum_compare_with_reports_match_and_mismatch() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;
    std::fs::write(h.root.join("a.txt"), b"identical").unwrap();
    std::fs::write(h.root.join("b.txt"), b"identical").unwrap();
    std::fs::write(h.root.join("c.txt"), b"different").unwrap();

    let (status, same) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({
            "path": p(&h.root, "a.txt"),
            "compare_with": p(&h.root, "b.txt")
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["data"]["match"], true);
    assert_eq!(
        same["data"]["compare_with"]["checksum"],
        same["data"]["checksum"]
    );

    let (status, different) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({
            "path": p(&h.root, "a.txt"),
            "compare_with": p(&h.root, "c.txt")
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{different}");
    assert_eq!(different["data"]["match"], false);
}

/// `async=true` hands back a job id; the digest is readable afterwards through
/// `/explorer/checksum/result` (the progress event is not enough to carry it).
#[tokio::test]
async fn test_checksum_async_job_result_is_readable_afterwards() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;
    // Larger than one read block, so the job actually reports progress.
    std::fs::write(h.root.join("big.bin"), vec![9u8; 300 * 1024]).unwrap();

    let (status, started) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({"path": p(&h.root, "big.bin"), "async": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let job_id = started["data"]["job_id"]
        .as_str()
        .expect("job id")
        .to_string();
    assert!(started["data"]["sse_url"]
        .as_str()
        .unwrap_or_default()
        .contains(&job_id));

    // The job runs on a blocking thread; poll the result endpoint briefly.
    let mut result = serde_json::json!({});
    for _ in 0..100 {
        let (status, body) = send(
            &mut r,
            Method::GET,
            &format!(
                "/api/explorer/checksum/result?job_id={}",
                urlencode(&job_id)
            ),
            Some(&token),
            None,
        )
        .await;
        if status == StatusCode::OK {
            result = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(result["data"]["state"], "complete", "{result}");
    assert_eq!(result["data"]["file_size"], 300 * 1024);
    assert_eq!(
        result["data"]["checksum"]
            .as_str()
            .unwrap_or_default()
            .len(),
        64,
        "{result}"
    );
}

/// The comparison path is confined like the subject: a checksum request cannot
/// be used to read (hash) a file outside the caller's roots.
#[tokio::test]
async fn test_checksum_refuses_an_outside_root_path() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({"path": "/etc/passwd"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    std::fs::write(h.root.join("a.txt"), b"x").unwrap();
    let (status, body) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        Some(&token),
        Some(json!({"path": p(&h.root, "a.txt"), "compare_with": "/etc/passwd"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn test_checksum_requires_a_session() {
    let h = setup().await;
    let mut r = explorer_router(h.state.clone());
    create_test_user(&h.state, "member", "Password123!", 1).await;
    std::fs::write(h.root.join("a.txt"), b"x").unwrap();
    let (status, _) = send(
        &mut r,
        Method::POST,
        "/api/explorer/checksum",
        None,
        Some(json!({"path": p(&h.root, "a.txt")})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

// ===========================================================================
// HV-ADV-02 — transfer history
// ===========================================================================

/// A single-file copy is recorded with its byte count, its method and its
/// status — the row an administrator goes looking for.
#[tokio::test]
async fn test_transfer_history_records_a_copy() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;
    std::fs::write(h.root.join("a.txt"), b"copy me").unwrap();

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}",
            urlencode(&p(&h.root, "a.txt")),
            urlencode(&p(&h.root, "b.txt"))
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, history) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history?operation=copy",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let entries = history["data"]["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 1, "{history}");
    assert_eq!(entries[0]["operation"], "copy");
    assert_eq!(entries[0]["status"], "complete");
    assert_eq!(entries[0]["bytes_total"], 7);
    assert_eq!(entries[0]["username"], "member");
    assert!(
        entries[0]["method"].as_str().is_some(),
        "a copy always reports how it was made: {history}"
    );
}

/// A failed copy is recorded too, with the reason — and the history stays
/// visible to an administrator while another user's rows do not.
#[tokio::test]
async fn test_transfer_history_scopes_rows_to_the_owner_and_the_admin() {
    let h = setup().await;
    create_test_user(&h.state, "admin1", "Password123!", 2).await;
    create_test_user(&h.state, "alice", "Password123!", 1).await;
    create_test_user(&h.state, "bob", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let alice = login(&mut r, "alice", "Password123!").await;
    let bob = login(&mut r, "bob", "Password123!").await;
    let admin = login(&mut r, "admin1", "Password123!").await;

    std::fs::write(h.root.join("a.txt"), b"alice").unwrap();
    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/copy?source={}&destination={}",
            urlencode(&p(&h.root, "a.txt")),
            urlencode(&p(&h.root, "b.txt"))
        ),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, mine) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(mine["data"]["entries"].as_array().unwrap().len(), 1);

    let (_, others) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history",
        Some(&bob),
        None,
    )
    .await;
    assert!(
        others["data"]["entries"].as_array().unwrap().is_empty(),
        "a member must never see another user's transfers: {others}"
    );

    let (_, all) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history",
        Some(&admin),
        None,
    )
    .await;
    let rows = all["data"]["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "an admin sees every user's rows: {all}");
    assert_eq!(rows[0]["username"], "alice");
}

#[tokio::test]
async fn test_transfer_history_refuses_an_unknown_filter() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history?operation=teleport",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("teleport"),
        "{body}"
    );

    let (status, body) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history?status=half-done",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// `has_more` is derived from a page fetched one row deep, so a full page does
/// not silently look like the end of the history.
#[tokio::test]
async fn test_transfer_history_pages_with_has_more() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    for i in 0..3 {
        std::fs::write(h.root.join("a.txt"), b"x").unwrap();
        let (status, body) = send(
            &mut r,
            Method::POST,
            &format!(
                "/api/explorer/copy?source={}&destination={}",
                urlencode(&p(&h.root, "a.txt")),
                urlencode(&p(&h.root, &format!("b{i}.txt")))
            ),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let (_, first) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history?limit=2",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(first["data"]["entries"].as_array().unwrap().len(), 2);
    assert_eq!(first["data"]["has_more"], true, "{first}");

    let (_, second) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history?limit=2&offset=2",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(second["data"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(second["data"]["has_more"], false, "{second}");
}

// ===========================================================================
// HV-UX-01 / HV-UX-03 — live transfers and durable upload sessions
// ===========================================================================

#[tokio::test]
async fn test_active_transfers_requires_a_session() {
    let h = setup().await;
    let mut r = explorer_router(h.state.clone());
    let (status, _) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/active",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// An open chunked upload appears in the tray with its declared size, its
/// received bytes and its zone badge — then disappears when it is aborted.
#[tokio::test]
async fn test_active_transfers_lists_and_cancels_an_upload_session() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    let (status, started) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=movie.bin&size=4096",
            urlencode(&h.root.to_string_lossy())
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let session_id = started["data"]["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    assert_eq!(started["data"]["expires_in_seconds"], 1800);

    let (_, busy) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/active",
        Some(&token),
        None,
    )
    .await;
    let uploads = busy["data"]["uploads"].as_array().expect("uploads");
    assert_eq!(uploads.len(), 1, "{busy}");
    assert_eq!(uploads[0]["session_id"], session_id);
    assert_eq!(uploads[0]["filename"], "movie.bin");
    assert_eq!(uploads[0]["bytes_received"], 0);
    assert_eq!(uploads[0]["bytes_total"], 4096);
    assert_eq!(uploads[0]["state"], "running");
    assert_eq!(busy["data"]["counts"]["uploads"], 1);

    let (status, _) = send(
        &mut r,
        Method::DELETE,
        &format!(
            "/api/explorer/upload/session?session_id={}",
            urlencode(&session_id)
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, idle) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/active",
        Some(&token),
        None,
    )
    .await;
    assert!(
        idle["data"]["uploads"].as_array().unwrap().is_empty(),
        "{idle}"
    );
    assert_eq!(idle["data"]["counts"]["uploads"], 0);
}

/// HV-UX-03: the session is a **row**, so an upload can be resumed by a process
/// that never had it in memory. Inserting the row directly is exactly what a
/// restart leaves behind — the handler must rehydrate from the database, accept
/// the chunk at the stored offset, and finalise the file.
#[tokio::test]
async fn test_upload_session_resumes_from_the_database_after_a_restart() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    let tmp_path = h.root.join(".movie.bin.hvupl-test");
    std::fs::write(&tmp_path, b"hello ").unwrap();
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO upload_sessions
            (session_id, username, dir_path, filename, tmp_path, offset, total_bytes,
             strategy, expected_sha256, created_at, last_chunk_at)
         VALUES ('resumed-1', 'member', ?, 'movie.bin', ?, 6, 11, 'overwrite', NULL, ?, ?)",
    )
    .bind(h.root.to_string_lossy().to_string())
    .bind(tmp_path.to_string_lossy().to_string())
    .bind(now)
    .bind(now)
    .execute(&*h.state.db.pool())
    .await
    .expect("insert session row");

    // The chunk is appended at the *stored* offset, from a process that has the
    // session only in the database.
    let (status, body) = send_raw_body(
        &mut r,
        "/api/explorer/upload/chunk?session_id=resumed-1&offset=6",
        &token,
        b"world".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["offset"], 11);
    assert_eq!(body["data"]["bytes_total"], 11);

    let (status, done) = send(
        &mut r,
        Method::POST,
        "/api/explorer/upload/complete?session_id=resumed-1",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(
        std::fs::read(h.root.join("movie.bin")).expect("final file"),
        b"hello world"
    );

    // The row is gone, and the upload is in the audit trail.
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM upload_sessions WHERE session_id = 'resumed-1'")
            .fetch_one(&*h.state.db.pool())
            .await
            .expect("count");
    assert_eq!(remaining, 0);

    let (_, history) = send(
        &mut r,
        Method::GET,
        "/api/explorer/transfers/history?operation=upload",
        Some(&token),
        None,
    )
    .await;
    let entries = history["data"]["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 1, "{history}");
    assert_eq!(entries[0]["bytes_total"], 11);
    assert_eq!(entries[0]["status"], "complete");
}

/// A session row whose temp file disappeared (a crashed upload, a manual
/// cleanup) is dropped rather than answered: the next chunk cannot be appended
/// to a file that is not there.
#[tokio::test]
async fn test_upload_session_with_a_missing_temp_file_is_discarded() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO upload_sessions
            (session_id, username, dir_path, filename, tmp_path, offset, total_bytes,
             strategy, expected_sha256, created_at, last_chunk_at)
         VALUES ('orphan-1', 'member', ?, 'gone.bin', ?, 0, 4, 'overwrite', NULL, ?, ?)",
    )
    .bind(h.root.to_string_lossy().to_string())
    .bind(
        h.root
            .join(".gone.bin.hvupl-missing")
            .to_string_lossy()
            .to_string(),
    )
    .bind(now)
    .bind(now)
    .execute(&*h.state.db.pool())
    .await
    .expect("insert orphan row");

    let (status, body) = send_raw_body(
        &mut r,
        "/api/explorer/upload/chunk?session_id=orphan-1&offset=0",
        &token,
        b"data".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM upload_sessions WHERE session_id = 'orphan-1'")
            .fetch_one(&*h.state.db.pool())
            .await
            .expect("count");
    assert_eq!(remaining, 0, "the orphan row is swept");
}

/// The concurrency caps are counted in the database, so a restart cannot reset
/// them while the durable sessions still hold temp files.
#[tokio::test]
async fn test_upload_session_cap_counts_durable_rows() {
    let h = setup().await;
    create_test_user(&h.state, "member", "Password123!", 1).await;
    let mut r = explorer_router(h.state.clone());
    let token = login(&mut r, "member", "Password123!").await;

    // 20 live rows for the same user = the documented per-user cap.
    let now = chrono::Utc::now().timestamp();
    for i in 0..20 {
        let tmp = h.root.join(format!(".f{i}.hvupl-cap"));
        std::fs::write(&tmp, b"").unwrap();
        sqlx::query(
            "INSERT INTO upload_sessions
                (session_id, username, dir_path, filename, tmp_path, offset, total_bytes,
                 strategy, expected_sha256, created_at, last_chunk_at)
             VALUES (?, 'member', ?, ?, ?, 0, 10, 'overwrite', NULL, ?, ?)",
        )
        .bind(format!("cap-{i}"))
        .bind(h.root.to_string_lossy().to_string())
        .bind(format!("f{i}.bin"))
        .bind(tmp.to_string_lossy().to_string())
        .bind(now)
        .bind(now)
        .execute(&*h.state.db.pool())
        .await
        .expect("insert session row");
    }

    let (status, body) = send(
        &mut r,
        Method::POST,
        &format!(
            "/api/explorer/upload/session?path={}&filename=one-too-many.bin&size=10",
            urlencode(&h.root.to_string_lossy())
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}
