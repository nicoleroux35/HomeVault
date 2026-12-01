/* =============================================================================
 * File          : scheduled_tasks_integration.rs
 * Author        : Nicolas Le Roux
 * Created       : 13/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Scheduled-tasks integration tests: in-memory SQLite + assembled Axum
 *   router, exercising CRUD, auth guards, validation and a real run-now of
 *   a safe command via oneshot requests.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot / Playwright)
 *
 * Usage:
 *   Rust: cargo test  |  E2E: npx playwright test
 * =============================================================================
 */

#![allow(clippy::await_holding_lock)]
//! Integration tests for the scheduled-tasks API:
//!
//!   - GET    /api/scheduled-tasks            (list)
//!   - POST   /api/scheduled-tasks            (create)
//!   - PUT    /api/scheduled-tasks/{id}       (update)
//!   - DELETE /api/scheduled-tasks/{id}       (delete)
//!   - POST   /api/scheduled-tasks/{id}/run   (run now)
//!   - GET    /api/scheduled-tasks/{id}/runs  (history)

use axum::{routing::get, Router};
use http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use tower::{Service, ServiceExt};

use homevault::auth::AuthService;
use homevault::config::PathGuard;
use homevault::handlers::scheduled_tasks::{
    handle_task_create, handle_task_delete, handle_task_get, handle_task_run_now, handle_task_runs,
    handle_task_set_enabled, handle_task_update, handle_tasks_list,
};
use homevault::handlers::terminal_pty::PtyManager;
use homevault::handlers::AppState;
use homevault::middleware::rate_limit::RateLimitState;
use homevault::storage::models::{ADMIN_ROLE_ID, USER_ROLE_ID};
use homevault::storage::Database;
use homevault::storage::WidgetRepository;

type Req = Request<axum::body::Body>;

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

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

fn tasks_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/api/auth/login",
            axum::routing::post(homevault::handlers::auth::handle_login),
        )
        .route("/api/scheduled-tasks", get(handle_tasks_list))
        .route(
            "/api/scheduled-tasks",
            axum::routing::post(handle_task_create),
        )
        .route(
            "/api/scheduled-tasks/{id}",
            get(handle_task_get)
                .put(handle_task_update)
                .delete(handle_task_delete),
        )
        .route(
            "/api/scheduled-tasks/{id}/run",
            axum::routing::post(handle_task_run_now),
        )
        .route(
            "/api/scheduled-tasks/{id}/enabled",
            axum::routing::post(handle_task_set_enabled),
        )
        .route("/api/scheduled-tasks/{id}/runs", get(handle_task_runs))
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
    .expect("insert user");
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

async fn login(router: &mut Router, username: &str, password: &str) -> String {
    let (_, body) = send(
        router,
        Method::POST,
        "/api/auth/login",
        None,
        Some(json!({"username": username, "password": password})),
    )
    .await;
    body["data"]["token"].as_str().expect("token").to_string()
}

/// 12.4: "Run now" answers `202` and the execution continues on its own, so a
/// test waits for the row to leave `running` instead of reading the response.
/// Bounded, so a regression shows up as a failing assertion, not a hung suite.
async fn wait_for_run_to_finish(router: &mut Router, token: &str, id: &str) -> Value {
    for _ in 0..100 {
        let (status, body) = send(
            router,
            Method::GET,
            &format!("/api/scheduled-tasks/{id}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "task status read failed: {body}");
        let status = body["data"]["last_status"].as_str().unwrap_or_default();
        if status != "running" && !status.is_empty() {
            return body["data"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the run did not finish within 5 s");
}

fn valid_task() -> Value {
    json!({
        "name": "Nightly snapshot",
        "task_type": "snapshot",
        "cron": "0 2 * * *",
        "payload": {"pool": "tank", "recursive": false},
        "enabled": true
    })
}

#[tokio::test]
async fn crud_cycle_round_trips() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    create_test_user(&state, "user", "UserPass123!", USER_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    // Create
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(valid_task()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {body}");
    let id = body["data"]["id"].as_str().expect("id").to_string();
    assert_eq!(body["data"]["task_type"], "snapshot");
    assert!(
        body["data"]["next_run_at"].is_string(),
        "next run precomputed"
    );

    // List
    let (status, body) = send(
        &mut router,
        Method::GET,
        "/api/scheduled-tasks",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["tasks"].as_array().unwrap().len(), 1);

    // Update (disable)
    let mut edited = valid_task();
    edited["enabled"] = json!(false);
    edited["name"] = json!("Renamed");
    let (status, body) = send(
        &mut router,
        Method::PUT,
        &format!("/api/scheduled-tasks/{id}"),
        Some(&admin),
        Some(edited),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update failed: {body}");
    assert_eq!(body["data"]["enabled"], false);
    assert_eq!(body["data"]["name"], "Renamed");
    assert!(
        body["data"]["last_status"].is_null(),
        "edit resets run summary"
    );

    // Run history (empty until a run)
    let (status, body) = send(
        &mut router,
        Method::GET,
        &format!("/api/scheduled-tasks/{id}/runs"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["runs"].as_array().unwrap().len(), 0);

    // Delete
    let (status, _) = send(
        &mut router,
        Method::DELETE,
        &format!("/api/scheduled-tasks/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = send(
        &mut router,
        Method::GET,
        "/api/scheduled-tasks",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["data"]["tasks"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn service_task_round_trips_and_validates_its_payload() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(json!({
            "name": "Nightly Docker update",
            "task_type": "service",
            "cron": "0 4 * * *",
            "payload": { "service": "docker_update" },
            "enabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {body}");
    assert_eq!(body["data"]["task_type"], "service");
    let id = body["data"]["id"].as_str().expect("id").to_string();

    let (status, body) = send(
        &mut router,
        Method::GET,
        &format!("/api/scheduled-tasks/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value =
        serde_json::from_str(body["data"]["payload"].as_str().expect("payload")).unwrap();
    assert_eq!(payload["service"], "docker_update");

    // An unknown service is a 400 at creation, before any row exists.
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(json!({
            "name": "Bad service",
            "task_type": "service",
            "cron": "0 4 * * *",
            "payload": { "service": "reboot" },
            "enabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A notification without a message is refused too.
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(json!({
            "name": "Empty notification",
            "task_type": "service",
            "cron": "0 4 * * *",
            "payload": { "service": "notification" },
            "enabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn auth_guards_reject_anonymous_and_non_admin() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    create_test_user(&state, "user", "UserPass123!", USER_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;
    let user = login(&mut router, "user", "UserPass123!").await;

    for (method, uri) in [
        (Method::GET, "/api/scheduled-tasks"),
        (Method::POST, "/api/scheduled-tasks"),
    ] {
        let (status, _) = send(&mut router, method.clone(), uri, None, None).await;
        assert_ne!(
            status,
            StatusCode::OK,
            "anonymous {method} {uri} must not pass"
        );
        // POST carries a body: the Json extractor runs before the guard, so
        // a well-formed request is what reaches require_admin (and gets the
        // 403); an empty body is rejected earlier with 415 — both are
        // rejections, neither is a success.
        let body = if method == Method::POST {
            Some(valid_task())
        } else {
            None
        };
        let (status, resp) = send(&mut router, method.clone(), uri, Some(&user), body).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "non-admin must be rejected: {resp}"
        );
    }

    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/scheduled-tasks",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin must pass");
}

#[tokio::test]
async fn validation_rejects_bad_cron_payload_and_type() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    // Bad cron
    let mut bad = valid_task();
    bad["cron"] = json!("not a cron");
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("cron"), "{body}");

    // Payload/type mismatch: declared snapshot, payload is a command
    let mut bad = valid_task();
    bad["payload"] = json!({"command": "/bin/true"});
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Unknown task type
    let mut bad = valid_task();
    bad["task_type"] = json!("rm_rf");
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Command without absolute path
    let bad = json!({
        "name": "curl", "task_type": "command", "cron": "* * * * *",
        "payload": {"command": "curl", "args": []}
    });
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"].as_str().unwrap().contains("absolute"),
        "{body}"
    );

    // Non-existent executable
    let bad = json!({
        "name": "missing", "task_type": "command", "cron": "* * * * *",
        "payload": {"command": "/no/such/binary", "args": []}
    });
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"].as_str().unwrap().contains("does not exist"),
        "{body}"
    );

    // A scrub task is accepted for the three storage technologies…
    let scrub = json!({
        "name": "Weekly scrub", "task_type": "scrub", "cron": "0 3 * * 0",
        "payload": {"pool": "tank/data", "pool_type": "zfs"}
    });
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(scrub),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "scrub create failed: {body}");
    assert_eq!(body["data"]["task_type"], "scrub");

    // …and refused for a filesystem that has no consistency check.
    let bad = json!({
        "name": "Bad scrub", "task_type": "scrub", "cron": "0 3 * * 0",
        "payload": {"pool": "tank", "pool_type": "ext4"}
    });
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A restic check task is accepted with a valid subset…
    let restic = json!({
        "name": "Weekly restic check", "task_type": "restic_check", "cron": "0 4 * * 0",
        "payload": {"repo_id": "repo-1", "subset": "10%"}
    });
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(restic),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restic task create failed: {body}");
    assert_eq!(body["data"]["task_type"], "restic_check");

    // …and refused when the subset is an option-injection attempt.
    let bad = json!({
        "name": "Bad restic check", "task_type": "restic_check", "cron": "0 4 * * 0",
        "payload": {"repo_id": "repo-1", "subset": "--force"}
    });
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn run_now_answers_202_and_records_history() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    // /bin/true exists on every Linux CI runner; /bin/false fails cleanly.
    let task = json!({
        "name": "true task", "task_type": "command", "cron": "0 0 1 1 *",
        "payload": {"command": "/bin/true", "args": []}
    });
    let (_, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(task),
    )
    .await;
    let id = body["data"]["id"].as_str().expect("id").to_string();

    // 12.4: the answer is 202 with the run id, not a 200 held until the run
    // ends — the execution owns the guard on its own task.
    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/run"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "run now must accept: {body}");
    assert_eq!(body["data"]["status"], "running");
    assert_eq!(body["data"]["task_id"], id);
    assert!(
        body["data"]["run_id"]
            .as_str()
            .is_some_and(|r| !r.is_empty()),
        "the caller needs a run id to follow: {body}"
    );

    // The status endpoint reports the outcome.
    let task = wait_for_run_to_finish(&mut router, &admin, &id).await;
    assert_eq!(task["last_status"], "success");

    let (_, body) = send(
        &mut router,
        Method::GET,
        &format!("/api/scheduled-tasks/{id}/runs"),
        Some(&admin),
        None,
    )
    .await;
    let runs = body["data"]["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["status"], "success");

    // A failing command is a *run* failure, not a request failure: the start
    // is accepted and the failure lands on the row + history.
    let task = json!({
        "name": "false task", "task_type": "command", "cron": "0 0 1 1 *",
        "payload": {"command": "/bin/false", "args": []}
    });
    let (_, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(task),
    )
    .await;
    let id = body["data"]["id"].as_str().expect("id").to_string();
    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/run"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "a command that will fail still starts: {body}"
    );
    let task = wait_for_run_to_finish(&mut router, &admin, &id).await;
    assert_eq!(task["last_status"], "failed");
    assert!(
        task["last_error"]
            .as_str()
            .unwrap_or_default()
            .contains("exited with 1"),
        "the failure reason lands on the task: {task}"
    );
    let (_, body) = send(
        &mut router,
        Method::GET,
        &format!("/api/scheduled-tasks/{id}/runs"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["data"]["runs"][0]["status"], "failed");
}

#[tokio::test]
async fn run_now_is_single_flight_against_itself() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    // A command that outlives the second request by a comfortable margin.
    let task = json!({
        "name": "slow task", "task_type": "command", "cron": "0 0 1 1 *",
        "payload": {"command": "/bin/sleep", "args": ["1"]}
    });
    let (_, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(task),
    )
    .await;
    let id = body["data"]["id"].as_str().expect("id").to_string();

    // 12.4: the start returns immediately, but the claim is already taken —
    // it lives with the spawned execution, not with the response future.
    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/run"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "first start: {body}");

    // 12.1: the second start is refused — nothing runs, the row is untouched.
    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/run"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a concurrent run must be refused: {body}"
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("already running"),
        "the refusal must say why: {body}"
    );

    // One start, one run row — the refused call wrote nothing.
    let task = wait_for_run_to_finish(&mut router, &admin, &id).await;
    assert_eq!(task["last_status"], "success");
    let (_, body) = send(
        &mut router,
        Method::GET,
        &format!("/api/scheduled-tasks/{id}/runs"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        body["data"]["runs"].as_array().expect("runs").len(),
        1,
        "one start, one run row"
    );

    // The claim is released when the run ends, so the next start is accepted.
    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/run"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the claim must be released after the run: {body}"
    );
    // Drain it so the suite does not end with a run still in flight.
    wait_for_run_to_finish(&mut router, &admin, &id).await;
}

#[tokio::test]
async fn update_and_delete_of_unknown_id_fail_cleanly() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    let (status, _) = send(
        &mut router,
        Method::PUT,
        "/api/scheduled-tasks/nope",
        Some(&admin),
        Some(valid_task()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Run-now / runs of an unknown id must not panic (the old progress
    // handler did) — they answer with an error envelope.
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks/nope/run",
        Some(&admin),
        None,
    )
    .await;
    assert_ne!(status, StatusCode::OK);
    let (status, _) = send(
        &mut router,
        Method::GET,
        "/api/scheduled-tasks/nope/runs",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "empty history is valid for unknown ids"
    );
}

#[tokio::test]
async fn timezone_is_validated_and_stored_per_task() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    // 12.2: an IANA zone is accepted and canonicalised.
    let mut task = valid_task();
    task["timezone"] = json!("europe/paris");
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(task),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {body}");
    let id = body["data"]["id"].as_str().expect("id").to_string();
    assert_eq!(
        body["data"]["timezone"], "Europe/Paris",
        "the stored value is the canonical IANA name"
    );
    assert!(body["data"]["next_run_at"].is_string());

    // The row comes back with its zone on every read.
    let (status, body) = send(
        &mut router,
        Method::GET,
        &format!("/api/scheduled-tasks/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["timezone"], "Europe/Paris");

    // An unknown zone is refused with a reason naming it, and nothing is
    // stored.
    let mut bad = valid_task();
    bad["name"] = json!("bad zone");
    bad["timezone"] = json!("Europe/Nowhere");
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Europe/Nowhere"),
        "the refusal must name the value: {body}"
    );
    let (_, body) = send(
        &mut router,
        Method::GET,
        "/api/scheduled-tasks",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        body["data"]["tasks"].as_array().expect("tasks").len(),
        1,
        "the refused task must not be created"
    );

    // Blank / omitted means "follow the appliance timezone".
    let mut server_zone = valid_task();
    server_zone["name"] = json!("server zone");
    server_zone["timezone"] = json!("");
    let (status, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(server_zone),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["data"]["timezone"].is_null(),
        "an empty zone is stored as NULL: {body}"
    );
}

#[tokio::test]
async fn rename_keeps_the_run_summary_a_payload_change_resets_it() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    let base = json!({
        "name": "rename me", "task_type": "command", "cron": "0 0 1 1 *",
        "payload": {"command": "/bin/true", "args": []}, "enabled": true
    });
    let (_, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(base.clone()),
    )
    .await;
    let id = body["data"]["id"].as_str().expect("id").to_string();
    send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/run"),
        Some(&admin),
        None,
    )
    .await;
    let run = wait_for_run_to_finish(&mut router, &admin, &id).await;
    let last_run_at = run["last_run_at"].clone();
    assert_eq!(run["last_status"], "success");

    // A rename keeps the summary: the task still does the same work.
    let mut renamed = base.clone();
    renamed["name"] = json!("renamed task");
    let (status, body) = send(
        &mut router,
        Method::PUT,
        &format!("/api/scheduled-tasks/{id}"),
        Some(&admin),
        Some(renamed),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rename failed: {body}");
    assert_eq!(body["data"]["name"], "renamed task");
    assert_eq!(
        body["data"]["last_status"], "success",
        "a rename must not erase the last run: {body}"
    );
    assert_eq!(body["data"]["last_run_at"], last_run_at);

    // Changing what the task runs does reset it.
    let mut edited = base.clone();
    edited["name"] = json!("renamed task");
    edited["payload"] = json!({"command": "/bin/true", "args": ["x"]});
    let (status, body) = send(
        &mut router,
        Method::PUT,
        &format!("/api/scheduled-tasks/{id}"),
        Some(&admin),
        Some(edited),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "edit failed: {body}");
    assert!(
        body["data"]["last_status"].is_null(),
        "a payload change invalidates the previous run summary: {body}"
    );
}

#[tokio::test]
async fn enable_toggle_keeps_the_run_summary() {
    let (state, _tmp, _guard) = setup_state().await;
    create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    let mut router = tasks_router(state.clone());
    let admin = login(&mut router, "admin", "AdminPass123!").await;

    let task = json!({
        "name": "toggle task", "task_type": "command", "cron": "0 0 1 1 *",
        "payload": {"command": "/bin/true", "args": []}
    });
    let (_, body) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks",
        Some(&admin),
        Some(task),
    )
    .await;
    let id = body["data"]["id"].as_str().expect("id").to_string();

    send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/run"),
        Some(&admin),
        None,
    )
    .await;
    let run = wait_for_run_to_finish(&mut router, &admin, &id).await;
    assert_eq!(run["last_status"], "success");

    // Pausing must not re-submit the task: the last-run summary survives.
    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/enabled"),
        Some(&admin),
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pause failed: {body}");
    assert_eq!(body["data"]["enabled"], false);
    assert!(
        body["data"]["next_run_at"].is_null(),
        "a paused task has no next run: {body}"
    );
    assert_eq!(
        body["data"]["last_status"], "success",
        "toggling used to reset the run summary"
    );
    assert!(body["data"]["last_run_at"].is_string());

    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/scheduled-tasks/{id}/enabled"),
        Some(&admin),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "resume failed: {body}");
    assert_eq!(body["data"]["enabled"], true);
    assert!(
        body["data"]["next_run_at"].is_string(),
        "re-enabling recomputes the next run: {body}"
    );

    // Unknown id stays a clean 400 envelope.
    let (status, _) = send(
        &mut router,
        Method::POST,
        "/api/scheduled-tasks/nope/enabled",
        Some(&admin),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
