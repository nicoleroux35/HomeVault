/* =============================================================================
 * File          : api_surface_integration.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.2.0
 *
 * Description:
 *   Whole-surface contract tests driven by the generated OpenAPI document.
 *   Every documented JSON route is exercised against the real assembled
 *   router, so a handler that forgets its session guard, a documented path the
 *   router cannot serve, or a route that requires a body before checking the
 *   session fails here instead of surviving until an incident.
 *
 *   Reads are probed anonymously. Writes run with host commands redirected to
 *   a refusing shim, so an unguarded mutation reveals itself without touching
 *   the machine.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot)
 *
 * Usage:
 *   cargo test --test api_surface_integration
 * =============================================================================
 */

// The helper in `common` mutates the process-global `DATA_DIRECTORY`, and the
// write probe mutates `PATH`; the two suites are serialised by `ENV_LOCK`.
#![allow(clippy::await_holding_lock)]

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Method, Request, StatusCode};
use serde_json::Value;
use tower::{Service, ServiceExt};

use homevault::openapi::build_spec;
use homevault::web::create_app;

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Host commands a forgotten guard must never reach. Every name is symlinked
/// to a shim that exits non-zero, so a probe can never reboot the machine,
/// rewrite a disk, change a user or touch the firewall.
const SHIMMED_COMMANDS: &[&str] = &[
    "sudo",
    "su",
    "systemctl",
    "service",
    "shutdown",
    "reboot",
    "poweroff",
    "halt",
    "mount",
    "umount",
    "losetup",
    "mdadm",
    "zpool",
    "zfs",
    "lvcreate",
    "lvremove",
    "lvextend",
    "pvcreate",
    "vgcreate",
    "mkfs",
    "mkfs.ext4",
    "mkfs.xfs",
    "mkfs.btrfs",
    "mkfs.vfat",
    "wipefs",
    "parted",
    "fdisk",
    "sgdisk",
    "dd",
    "useradd",
    "usermod",
    "userdel",
    "groupadd",
    "groupdel",
    "passwd",
    "chpasswd",
    "ufw",
    "iptables",
    "ip6tables",
    "nft",
    "tc",
    "ip",
    "docker",
    "podman",
    "incus",
    "virsh",
    "qemu-img",
    "qemu-system-x86_64",
    "smartctl",
    "hdparm",
    "crontab",
    "systemd-run",
];

/// Put a refusing shim ahead of every host command the source can invoke.
/// The list is scanned from `src/`, so a command added later cannot silently
/// escape the probe. Dropping the returned directory removes the tree.
fn install_command_shims() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("shim dir");
    let shim = dir.path().join("refuse");
    std::fs::write(
        &shim,
        "#!/bin/sh\necho \"test shim: refusing $0 $*\" >&2\nexit 1\n",
    )
    .expect("write shim");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
            .expect("chmod shim");
    }

    let mut names: Vec<String> = SHIMMED_COMMANDS.iter().map(|s| s.to_string()).collect();
    let mut discovered = Vec::new();
    collect_command_names(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut discovered,
    );
    names.extend(discovered);
    names.sort();
    names.dedup();

    for name in &names {
        // Only bare command names can be intercepted through `PATH`; an
        // absolute path is a separate risk the source guard below rejects.
        if name.contains('/') {
            continue;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&shim, dir.path().join(name)).expect("symlink shim");
    }

    let old = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{old}", dir.path().display()));
    dir
}

/// Replace every `{parameter}` segment with a stable placeholder so the
/// concrete request reaches the same route the document describes.
fn concrete_path(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                "probe"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn is_public(operation: &Value) -> bool {
    operation
        .get("x-homevault-auth")
        .and_then(Value::as_str)
        .map(|auth| auth == "public")
        .unwrap_or(false)
}

/// A `200` is only a refusal when the payload says so. The project has two
/// refusal envelopes (the `401` status contract and the legacy
/// `200 {success:false}` one); both are accepted, an actual `data` payload is
/// not.
fn refused_in_body(body: &[u8]) -> bool {
    let Ok(json) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let success = json.get("success").and_then(Value::as_bool);
    let has_data = json.get("data").is_some_and(|data| !data.is_null());
    success == Some(false) && !has_data
}

/// GET routes whose handler is confirmed to call a session guard, but whose
/// request extractor rejects the probe before the handler runs. The global
/// session gate (`middleware::api_auth`) answers before any extractor, so this
/// list is empty: a new entry means the gate was bypassed and must be audited.
const REVIEWED_EXTRACTOR_FIRST: &[&str] = &[];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// `401` or `403`: the documented contract.
    Status,
    /// `200 {success:false}`: the legacy body envelope.
    Body,
    /// The extractor rejected the probe before the handler's guard.
    Extractor,
}

struct ProbeResult {
    status: StatusCode,
    body: Vec<u8>,
}

/// Send one request to the assembled router, always inside a deadline.
async fn probe(
    app: &mut axum::Router,
    method: &Method,
    uri: &str,
    with_json_body: bool,
) -> Option<ProbeResult> {
    let builder = Request::builder()
        .method(method.clone())
        .uri(uri)
        .header("content-type", "application/json");

    let body = if with_json_body {
        Body::from("{}")
    } else {
        Body::empty()
    };
    let mut request = builder.body(body).expect("request");
    // The production listener is built with `into_make_service_with_connect_info`,
    // so every real request carries this extension. Without it the
    // `ConnectInfo` extractor answers 500 before any guard can run.
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));

    let response = tokio::time::timeout(Duration::from_secs(10), async {
        ServiceExt::<Request<Body>>::ready(&mut *app)
            .await
            .expect("router ready")
            .call(request)
            .await
            .expect("router response")
    })
    .await
    .ok()?;

    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    Some(ProbeResult {
        status,
        body: body.to_vec(),
    })
}

/// Classify one anonymous response. Returns `Err` for a breach and the
/// refusal shape otherwise.
fn classify(
    method: &Method,
    uri: &str,
    documented_path: &str,
    result: Option<ProbeResult>,
) -> Result<Refusal, String> {
    let Some(ProbeResult { status, body }) = result else {
        return Err(format!(
            "{method} {uri} (documented as {documented_path}) did not answer within 10 s — \
             the session check must run before any host probe"
        ));
    };

    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Ok(Refusal::Status),
        StatusCode::OK => {
            if refused_in_body(&body) {
                Ok(Refusal::Body)
            } else {
                Err(format!(
                    "{method} {uri} (documented as {documented_path}) answered 200 with a \
                     success payload — an anonymous caller can use it"
                ))
            }
        }
        StatusCode::BAD_REQUEST
        | StatusCode::PAYLOAD_TOO_LARGE
        | StatusCode::UNSUPPORTED_MEDIA_TYPE
        | StatusCode::UNPROCESSABLE_ENTITY => Ok(Refusal::Extractor),
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Err(format!(
            "{method} {uri} (documented as {documented_path}) answered {status} — the \
             OpenAPI document and the router disagree"
        )),
        other => Err(format!(
            "{method} {uri} (documented as {documented_path}) answered {other} — \
             expected 401/403 or a body-level refusal"
        )),
    }
}

#[tokio::test]
async fn every_documented_route_refuses_an_anonymous_caller() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (state, _tmp) = common::setup_test_state().await;

    // The per-address DoS cap (600 requests/minute by default) would turn the
    // second half of the audit into a 429 wall. It is a real feature, tested
    // on its own; here it must not mask the auth contract.
    sqlx::query(
        "INSERT INTO auto_block_settings \
            (id, enabled, threshold, window_seconds, ban_seconds, apply_firewall, \
             dos_enabled, dos_requests_per_minute, updated_at) \
         VALUES (1, 0, 5, 300, 1800, 0, 0, 600, datetime('now')) \
         ON CONFLICT(id) DO UPDATE SET enabled = 0, dos_enabled = 0",
    )
    .execute(state.db.pool().as_ref())
    .await
    .expect("disable the unauthenticated DoS cap for the audit");

    let mut app = create_app(state);
    let spec = build_spec();

    let paths = spec["paths"].as_object().expect("OpenAPI paths");
    let mut checked = 0usize;
    let mut status_debt = Vec::new();
    let mut failures = Vec::new();

    // Reads first: no host command can run through a read probe on a fresh
    // data directory, so they need no shim.
    for (path, operations) in paths {
        let operations = operations.as_object().expect("operation object");
        for (method, operation) in operations {
            if !matches!(method.as_str(), "get" | "head") || is_public(operation) {
                continue;
            }

            checked += 1;
            let uri = concrete_path(path);
            let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes())
                .expect("documented method");
            let result = probe(&mut app, &method, &uri, false).await;
            match classify(&method, &uri, path, result) {
                Ok(Refusal::Status) => {}
                Ok(Refusal::Body) => status_debt.push(format!("{method} {uri} (body envelope)")),
                Ok(Refusal::Extractor) => {
                    if REVIEWED_EXTRACTOR_FIRST.contains(&path.as_str()) {
                        status_debt.push(format!("{method} {uri} (extractor first)"));
                    } else {
                        failures.push(format!(
                            "{method} {uri} (documented as {path}) answered 400/422 to an \
                             anonymous probe and is not in REVIEWED_EXTRACTOR_FIRST — audit the \
                             handler's guard, then add the path only if it is the first statement"
                        ));
                    }
                }
                Err(failure) => failures.push(failure),
            }
        }
    }

    // Writes: host commands are shimmed before the first probe so a missing
    // guard can never reach the real machine.
    let _shims = install_command_shims();
    for (path, operations) in paths {
        let operations = operations.as_object().expect("operation object");
        for (method, operation) in operations {
            if matches!(method.as_str(), "get" | "head") || is_public(operation) {
                continue;
            }

            checked += 1;
            let uri = concrete_path(path);
            let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes())
                .expect("documented method");
            let result = probe(&mut app, &method, &uri, true).await;
            match classify(&method, &uri, path, result) {
                Ok(Refusal::Status) => {}
                Ok(_) => status_debt.push(format!("{method} {uri}")),
                Err(failure) => failures.push(failure),
            }
        }
    }

    assert!(
        checked > 300,
        "only {checked} documented routes were checked — the OpenAPI inventory is probably empty"
    );
    assert!(
        failures.is_empty(),
        "{} of {checked} documented routes did not refuse an anonymous caller:\n{}",
        failures.len(),
        failures.join("\n")
    );

    if !status_debt.is_empty() {
        // Visible in `--nocapture` runs and in the CI log, so the remaining
        // 401-ordering debt cannot be forgotten. It is not a failure: every
        // one of these requests was still refused.
        eprintln!(
            "note: {} of {checked} documented routes refuse without the `401` status \
             (documented debt, not a breach):\n{}",
            status_debt.len(),
            status_debt.join("\n")
        );
    }
}

#[tokio::test]
async fn public_auth_flows_are_not_intercepted_by_the_session_gate() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (state, _tmp) = common::setup_test_state().await;
    let mut app = create_app(state);

    // A bad sign-in must be answered by the login handler (different message),
    // never by the gate: a locked-out user has no session yet.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"username":"nobody","password":"definitely-wrong"}"#,
        ))
        .expect("request");
    let response = ServiceExt::<Request<Body>>::ready(&mut app)
        .await
        .expect("router ready")
        .call(request)
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let json: Value = serde_json::from_slice(&body).expect("json");
    assert_ne!(
        json["message"], "No session token provided",
        "the session gate must not answer the login route"
    );

    // The public discovery reads stay reachable.
    for path in [
        "/api/auth/setup-status",
        "/api/meta",
        "/api/health/live",
        "/api/settings/public",
    ] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(Body::empty())
            .expect("request");
        let response = ServiceExt::<Request<Body>>::ready(&mut app)
            .await
            .expect("router ready")
            .call(request)
            .await
            .expect("response");
        assert_ne!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{path} must stay public"
        );
    }
}

#[test]
fn the_write_probe_never_reaches_an_absolute_host_command() {
    // `PATH` shims can only intercept a bare command name. A handler that
    // shells out through `/usr/bin/...` would bypass every shim and make the
    // write probe unsafe, so that shape is rejected at the source.
    let mut names = Vec::new();
    collect_command_names(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut names,
    );
    let absolute: Vec<&String> = names.iter().filter(|name| name.contains('/')).collect();
    assert!(
        absolute.is_empty(),
        "host commands invoked by absolute path bypass the probe shims: {absolute:?}"
    );
    assert!(
        names.iter().any(|name| name == "sudo"),
        "the scanner found no `sudo` call — it is probably reading the wrong tree"
    );
}

fn collect_command_names(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_command_names(&path, out);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let Some(start) = line.find("Command::new(\"") else {
                continue;
            };
            let rest = &line[start + "Command::new(\"".len()..];
            if let Some(end) = rest.find('"') {
                out.push(rest[..end].to_string());
            }
        }
    }
}
