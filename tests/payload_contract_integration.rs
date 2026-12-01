/* =============================================================================
 * File          : payload_contract_integration.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   Payload-shape contracts for the stable read surface, against the real
 *   assembled router and an admin session. The OpenAPI document says which
 *   routes exist and how they authenticate; this suite pins what their `data`
 *   actually contains, so a renamed or dropped field fails here instead of on
 *   a screen.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot)
 *
 * Usage:
 *   cargo test --test payload_contract_integration
 * =============================================================================
 */

#![allow(clippy::await_holding_lock)]

mod common;

use std::sync::{LazyLock, Mutex, MutexGuard};

use axum::Router;
use http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use homevault::storage::models::{ADMIN_ROLE_ID, USER_ROLE_ID};
use homevault::web::create_app;

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

struct Harness {
    app: Router,
    admin: String,
    csrf: String,
    member: String,
    member_csrf: String,
    _tmp: tempfile::TempDir,
    _guard: MutexGuard<'static, ()>,
}

async fn setup() -> Harness {
    let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (state, tmp) = common::setup_test_state().await;
    common::create_test_user(&state, "admin", "AdminPass123!", ADMIN_ROLE_ID).await;
    common::create_test_user(&state, "member", "MemberPass123!", USER_ROLE_ID).await;
    let app = create_app(state);
    let (admin, csrf) = login(&app, "admin", "AdminPass123!").await;
    let (member, member_csrf) = login(&app, "member", "MemberPass123!").await;

    Harness {
        app,
        admin,
        csrf,
        member,
        member_csrf,
        _tmp: tmp,
        _guard: guard,
    }
}

async fn login(app: &Router, username: &str, password: &str) -> (String, String) {
    let (status, body) = send_json(
        app,
        Method::POST,
        "/api/auth/login",
        None,
        None,
        Some(&json!({ "username": username, "password": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login {username} failed: {body}");
    (
        body["data"]["token"].as_str().expect("token").to_string(),
        body["data"]["csrf_token"]
            .as_str()
            .expect("csrf_token")
            .to_string(),
    )
}

#[derive(Clone, Copy)]
enum Shape {
    Object,
    Array,
}

struct Contract {
    path: &'static str,
    shape: Shape,
    /// Keys every object carries (or every non-empty array item carries).
    required: &'static [&'static str],
}

/// The stable read surface. Host-dependent values may be `null`, so only the
/// key's presence is asserted; the point is the field name, not its value.
const CONTRACTS: &[Contract] = &[
    Contract {
        path: "/api/auth/me",
        shape: Shape::Object,
        required: &[
            "username",
            "fullname",
            "email",
            "role",
            "role_id",
            "is_admin",
            "can_manage_accounts",
            "two_fa_enabled",
            "must_change_password",
        ],
    },
    Contract {
        path: "/api/settings",
        shape: Shape::Object,
        required: &["general", "email", "update", "notifications", "appearance"],
    },
    Contract {
        path: "/api/settings/general",
        shape: Shape::Object,
        required: &[
            "server_name",
            "timezone",
            "language",
            "mdns_enabled",
            "terminal_enabled",
        ],
    },
    Contract {
        path: "/api/settings/appearance",
        shape: Shape::Object,
        required: &["wallpaper", "accent_color"],
    },
    Contract {
        path: "/api/settings/language",
        shape: Shape::Object,
        required: &["language", "persisted"],
    },
    Contract {
        path: "/api/settings/notifications",
        shape: Shape::Object,
        required: &[
            "email",
            "enable_alerts",
            "alert_threshold",
            "smtp_enabled",
            "webhook_url",
            "webhook_enabled",
        ],
    },
    Contract {
        path: "/api/settings/update",
        shape: Shape::Object,
        required: &["check_frequency", "release_manifest"],
    },
    Contract {
        path: "/api/settings/password-policy",
        shape: Shape::Object,
        required: &["expiry_days", "max_expiry_days"],
    },
    Contract {
        path: "/api/settings/timezones",
        shape: Shape::Object,
        required: &["timezones"],
    },
    Contract {
        path: "/api/settings/public",
        shape: Shape::Object,
        required: &["server_name", "language", "version", "terminal_enabled"],
    },
    Contract {
        path: "/api/users",
        shape: Shape::Array,
        required: &[
            "username",
            "fullname",
            "email",
            "role",
            "role_id",
            "locked",
            "groups",
            "home_enabled",
            "two_fa_enabled",
            "is_host_account",
            "is_account_manager",
        ],
    },
    Contract {
        path: "/api/groups",
        shape: Shape::Array,
        required: &["name", "display_name", "gid", "member_count"],
    },
    Contract {
        path: "/api/shares",
        shape: Shape::Array,
        required: &[
            "name",
            "share_type",
            "path",
            "enabled",
            "comment",
            "read_only",
            "guest_ok",
        ],
    },
    Contract {
        path: "/api/notifications?limit=1",
        shape: Shape::Object,
        required: &["notifications", "total", "limit", "offset"],
    },
    Contract {
        path: "/api/activity",
        shape: Shape::Array,
        required: &[],
    },
    Contract {
        path: "/api/storage/disks",
        shape: Shape::Array,
        required: &[
            "name",
            "device",
            "size",
            "smart_status",
            "partition_count",
            "role",
        ],
    },
    Contract {
        path: "/api/storage/partitions",
        shape: Shape::Array,
        required: &[
            "device",
            "filesystem",
            "size",
            "used",
            "available",
            "percent",
        ],
    },
    Contract {
        path: "/api/rag/status",
        shape: Shape::Object,
        required: &[
            "total_documents",
            "total_chunks",
            "embedding_model",
            "status",
        ],
    },
    Contract {
        path: "/api/whats-new",
        shape: Shape::Object,
        required: &["version", "title", "highlights", "seen"],
    },
    Contract {
        path: "/api/vpn/connections",
        shape: Shape::Object,
        required: &["connections"],
    },
    Contract {
        path: "/api/vm/available",
        shape: Shape::Object,
        required: &["available"],
    },
    Contract {
        path: "/api/docker/containers",
        shape: Shape::Array,
        required: &["id", "name", "image", "status", "state"],
    },
    Contract {
        path: "/api/syncthing/status",
        shape: Shape::Object,
        required: &["available", "version", "my_id", "uptime", "last_seen"],
    },
];

async fn get_json(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(Method::GET).uri(path);
    if let Some(token) = token {
        builder = builder.header("x-session-token", token);
    }
    let response = app
        .clone()
        .oneshot(builder.body(axum::body::Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn send_json(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    csrf: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("x-session-token", token);
    }
    if let Some(csrf) = csrf {
        builder = builder.header("x-csrf-token", csrf);
    }
    let payload = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            axum::body::Body::from(serde_json::to_vec(value).expect("payload"))
        }
        None => axum::body::Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(payload).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

/// Send a write that must succeed and return its `data`.
async fn write_data(
    app: &Router,
    method: Method,
    path: &str,
    token: &str,
    csrf: &str,
    body: Value,
) -> Value {
    let label = format!("{method} {path}");
    let (status, json) = send_json(app, method, path, Some(token), Some(csrf), Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{label} answered {json}");
    assert_eq!(json["success"], Value::Bool(true), "{label}: {json}");
    json["data"].clone()
}

/// No response may carry a credential-shaped key. This is a key-name check,
/// not a value scan: the payload suites own the value assertions.
fn assert_no_secret_keys(value: &Value, path: &str) {
    const FORBIDDEN: &[&str] = &[
        "password",
        "password_hash",
        "totp_secret",
        "smtp_password",
        "csrf_token",
        "session_token",
        "recovery_code",
    ];
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                assert!(
                    !FORBIDDEN.contains(&key.as_str()),
                    "{path} leaks a credential-shaped key {key:?}"
                );
                assert_no_secret_keys(child, path);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_secret_keys(item, path);
            }
        }
        _ => {}
    }
}

fn assert_required(item: &Value, required: &[&str], context: &str) {
    let object = item
        .as_object()
        .unwrap_or_else(|| panic!("{context} is not a JSON object: {item}"));
    for key in required {
        assert!(
            object.contains_key(*key),
            "{context} lost its `{key}` field (payload contract)"
        );
    }
}

#[tokio::test]
async fn every_stable_read_payload_keeps_its_documented_shape() {
    let h = setup().await;

    for contract in CONTRACTS {
        let (status, body) = get_json(
            &h.app,
            contract.path,
            // The public settings read is the only anonymous contract.
            if contract.path == "/api/settings/public" {
                None
            } else {
                Some(&h.admin)
            },
        )
        .await;

        assert_eq!(
            status,
            StatusCode::OK,
            "{} answered {status}: {body}",
            contract.path
        );
        assert_eq!(
            body["success"],
            Value::Bool(true),
            "{} did not use the success envelope: {body}",
            contract.path
        );
        let data = &body["data"];
        assert!(!data.is_null(), "{} returned no data", contract.path);
        assert_no_secret_keys(&body, contract.path);

        match contract.shape {
            Shape::Object => {
                assert!(
                    data.is_object(),
                    "{} data must be an object, got {data}",
                    contract.path
                );
                assert_required(data, contract.required, contract.path);
            }
            Shape::Array => {
                let items = data.as_array().unwrap_or_else(|| {
                    panic!("{} data must be an array, got {data}", contract.path)
                });
                for (index, item) in items.iter().enumerate() {
                    assert_required(
                        item,
                        contract.required,
                        &format!("{}[{index}]", contract.path),
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn the_contract_surface_keeps_its_auth_boundary() {
    let h = setup().await;

    // Every non-public contract refuses an anonymous caller before parsing.
    for contract in CONTRACTS {
        if contract.path == "/api/settings/public" {
            continue;
        }
        let (status, _) = get_json(&h.app, contract.path, None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{} must refuse an anonymous caller",
            contract.path
        );
    }

    // Admin-only reads answer 403 to a valid non-admin session.
    for path in [
        "/api/settings",
        "/api/settings/general",
        "/api/settings/notifications",
        "/api/settings/update",
        "/api/settings/password-policy",
        "/api/shares",
        "/api/docker/containers",
    ] {
        let (status, _) = get_json(&h.app, path, Some(&h.member)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} must be admin-only");
    }

    // Session reads stay available to a member.
    for path in [
        "/api/auth/me",
        "/api/settings/appearance",
        "/api/settings/language",
        "/api/settings/timezones",
        "/api/activity",
        "/api/rag/status",
        "/api/whats-new",
    ] {
        let (status, _) = get_json(&h.app, path, Some(&h.member)).await;
        assert_eq!(status, StatusCode::OK, "{path} must accept a member");
    }

    // The public read stays reachable with no session at all.
    let (status, body) = get_json(&h.app, "/api/settings/public", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], Value::Bool(true));
}

/// Success-path contracts for the writes that do not need a host account.
///
/// Group/user creation and share creation run `sudo groupadd` / `useradd` /
/// the protocol's own config writer; on a workstation without passwordless
/// sudo they answer a named `400` and the root CI runner covers them. These
/// settings and self-service writes are host-independent and are pinned here.
#[tokio::test]
async fn write_endpoints_keep_their_success_payload() {
    let h = setup().await;

    // Appearance: `{success, message}`.
    let data = write_data(
        &h.app,
        Method::PUT,
        "/api/settings/appearance",
        &h.admin,
        &h.csrf,
        json!({ "wallpaper": "/wallpapers/hv-01.webp", "accent_color": "#1E62AE" }),
    )
    .await;
    assert_eq!(data["success"], Value::Bool(true));
    assert!(data["message"].is_string(), "{data}");

    // General: the notices are string-or-null depending on the host, but the
    // keys are part of the contract.
    let data = write_data(
        &h.app,
        Method::PUT,
        "/api/settings/general",
        &h.admin,
        &h.csrf,
        json!({
            "server_name": "HomeVault",
            "timezone": "UTC",
            "language": "fr",
            "mdns_enabled": true,
            "terminal_enabled": true
        }),
    )
    .await;
    assert!(data["success"].is_boolean(), "{data}");
    assert!(data["message"].is_string(), "{data}");
    assert!(data["restart_required"].is_boolean(), "{data}");
    for key in ["hostname_notice", "timezone_notice", "mdns_notice"] {
        let value = data
            .get(key)
            .unwrap_or_else(|| panic!("general lost {key}: {data}"));
        assert!(value.is_null() || value.is_string(), "{key} = {value}");
    }

    // Language: `{language, message}`.
    let data = write_data(
        &h.app,
        Method::POST,
        "/api/settings/language",
        &h.admin,
        &h.csrf,
        json!({ "language": "fr" }),
    )
    .await;
    assert_eq!(data["language"], "fr");
    assert!(data["message"].is_string(), "{data}");

    // Notifications, update, email: `{success, message}`.
    for (path, body) in [
        (
            "/api/settings/notifications",
            json!({
                "email": "",
                "enable_alerts": true,
                "alert_threshold": 80,
                "smtp_enabled": false,
                "webhook_url": "",
                "webhook_enabled": false,
                "webhook_format": "generic",
                "sms": null
            }),
        ),
        (
            "/api/settings/update",
            json!({ "check_frequency": "manual", "release_manifest": "" }),
        ),
        (
            "/api/settings/email",
            json!({
                "smtp_server": "",
                "smtp_port": 587,
                "smtp_username": "",
                "smtp_password": "",
                "from_address": "",
                "use_tls": true
            }),
        ),
    ] {
        let data = write_data(&h.app, Method::PUT, path, &h.admin, &h.csrf, body).await;
        assert_eq!(data["success"], Value::Bool(true), "{path}: {data}");
        assert!(data["message"].is_string(), "{path}: {data}");
    }

    // Password policy: the read-back shape, not an echo.
    let data = write_data(
        &h.app,
        Method::PUT,
        "/api/settings/password-policy",
        &h.admin,
        &h.csrf,
        json!({ "expiry_days": 90 }),
    )
    .await;
    assert_eq!(data["expiry_days"], 90);
    assert!(data["max_expiry_days"].is_number(), "{data}");

    // Admin user mutations answer a human sentence in `data`.
    for (path, body) in [
        ("/api/users/admin/role", json!({ "role_id": 2 })),
        ("/api/users/admin/locked", json!({ "locked": false })),
        (
            "/api/users/admin/full",
            json!({
                "fullname": "Payload Admin",
                "email": "payload@example.test",
                "home_enabled": false,
                "home_disk": null
            }),
        ),
    ] {
        let data = write_data(&h.app, Method::PUT, path, &h.admin, &h.csrf, body).await;
        assert!(
            data.is_string(),
            "{path} must answer a sentence, got {data}"
        );
    }

    // Write boundary: anonymous is 401, a member on an admin write is 403.
    let (status, _) = send_json(
        &h.app,
        Method::PUT,
        "/api/settings/appearance",
        None,
        None,
        Some(&json!({ "wallpaper": "", "accent_color": "#1E62AE" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for (path, body) in [
        (
            "/api/settings/general",
            json!({
                "server_name": "HomeVault",
                "timezone": "UTC",
                "language": "en",
                "mdns_enabled": true,
                "terminal_enabled": true
            }),
        ),
        (
            "/api/users/admin/full",
            json!({
                "fullname": "Nope",
                "email": "nope@example.test",
                "home_enabled": false,
                "home_disk": null
            }),
        ),
        (
            "/api/users/admin/password",
            json!({ "current_password": "x", "new_password": "y" }),
        ),
    ] {
        let (status, _) = send_json(
            &h.app,
            Method::PUT,
            path,
            Some(&h.member),
            Some(&h.member_csrf),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} must be admin-only");
    }

    // A member may change only their own password.
    let data = write_data(
        &h.app,
        Method::PUT,
        "/api/users/member/password",
        &h.member,
        &h.member_csrf,
        json!({ "current_password": "MemberPass123!", "new_password": "MemberPass456!" }),
    )
    .await;
    assert!(data.is_string(), "self password change: {data}");

    // Last: changing the admin password revokes every admin session.
    let data = write_data(
        &h.app,
        Method::PUT,
        "/api/users/admin/password",
        &h.admin,
        &h.csrf,
        json!({ "current_password": "AdminPass123!", "new_password": "AdminPass456!" }),
    )
    .await;
    assert!(data.is_string(), "admin password change: {data}");
}
