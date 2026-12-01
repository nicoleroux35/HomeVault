/* =============================================================================
 * File          : backup_target.rs
 * Author        : Nicolas Le Roux
 * Created       : 31/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Backup-destination endpoints: read the settings and tenants, create a
 *   tenant (the token and repository password are returned exactly once),
 *   update its quota/verification, rotate its credentials, delete it, and run
 *   an integrity check on demand. Reads need a session, mutations are
 *   admin-only.
 *
 * Dependencies:
 *   - axum (>= 0.8), crate::backup_target, crate::storage
 *
 * Usage:
 *   Routes under /api/backup-target in src/web/mod.rs; see
 *   docs/guides/backup-target.md.
 * =============================================================================
 */

//! Backup-destination endpoints, see docs/guides/backup-target.md.
//!
//! * `GET    /api/backup-target`                    — settings + tenants
//! * `PUT    /api/backup-target/config`             — enable/port/listen
//! * `POST   /api/backup-target/tenants`            — create (secrets once)
//! * `PUT    /api/backup-target/tenants/{id}`       — quota / verification
//! * `POST   /api/backup-target/tenants/{id}/rotate`— new HTTP token
//! * `DELETE /api/backup-target/tenants/{id}`       — delete the tenant row
//! * `POST   /api/backup-target/tenants/{id}/verify`— integrity check now

use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::Response,
    Json,
};
use serde::Deserialize;

use crate::backup_target::{self, BackupTargetSettings, BackupTenant};
use crate::handlers::admin_guard::{require_admin, require_auth};
use crate::storage::secret_box;
use crate::storage::BackupTenantRepository;
use crate::utils::ResponseHelper;

use super::AppState;

/// Ceiling for one operation (a few file writes and one `systemctl`).
const BACKUP_OP_TIMEOUT: Duration = Duration::from_secs(90);
/// A verification runs `restic check`, which is far slower.
const VERIFY_OP_TIMEOUT: Duration = Duration::from_secs(660);

async fn run_op<T, F>(op: &str, timeout: Duration, f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(format!("{op} worker failed: {e}")),
        Err(_) => Err(format!("{op} timed out after {}s", timeout.as_secs())),
    }
}

/// The advertised host: the request's own Host header when it is a name, the
/// mDNS name otherwise. Only used to *suggest* the repository URL.
fn advertised_host(headers: &HeaderMap) -> String {
    headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let value = value.trim();
            if value.starts_with('[') {
                return value
                    .split_once(']')
                    .map(|(host, _)| host.trim_start_matches('[').to_string());
            }
            if let Some((host, port)) = value.rsplit_once(':') {
                if port.parse::<u16>().is_ok() {
                    return Some(host.to_string());
                }
            }
            Some(value.to_string())
        })
        .filter(|host| {
            !host.is_empty() && host != "localhost" && host != "127.0.0.1" && host != "::1"
        })
        .unwrap_or_else(crate::mdns::mdns_hostname)
}

async fn payload(state: &Arc<AppState>, headers: &HeaderMap) -> Result<serde_json::Value, String> {
    let repo = BackupTenantRepository::new(state.db.pool());
    let tenants = repo.list().await.map_err(|e| e.to_string())?;
    let settings = backup_target::load_settings();
    let host = advertised_host(headers);
    let (usage, usage_error) = match backup_target::tenant_usage(&tenants) {
        Ok(usage) => (usage, None),
        Err(error) => (Default::default(), Some(error)),
    };
    let mut payload = serde_json::json!({
        "settings": {
            "enabled": settings.enabled,
            "port": settings.port,
            "listen": settings.listen,
        },
        "tenants": tenants
            .iter()
            .map(|tenant| backup_target::tenant_json(
                tenant,
                usage.get(&tenant.id).copied().unwrap_or(0),
                &settings,
                &host,
            ))
            .collect::<Vec<_>>(),
        "rest_server_available": backup_target::rest_server_available(),
        "restic_available": crate::restic::ResticService::is_available(),
        "service_active": backup_target::service_active(),
        "default_port": backup_target::DEFAULT_PORT,
        "repos_root": backup_target::repos_root().to_string_lossy(),
    });
    if let Some(error) = usage_error {
        payload["usage_error"] = serde_json::json!(error);
    }
    // Kept repositories whose tenant row is gone. They are unreachable through
    // the tenant endpoints (the row was the handle), so without this list the
    // only way to reclaim one is a shell on the host — while creating the same
    // name keeps answering "purge it before reusing the name".
    if let Ok(orphans) = orphaned_repositories(state).await {
        payload["retained"] = serde_json::json!(orphans);
    }
    Ok(payload)
}

/// `GET /api/backup-target`
pub async fn handle_backup_target_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_auth(&state, &headers).await {
        return resp;
    }
    match payload(&state, &headers).await {
        Ok(payload) => ResponseHelper::json_success(payload),
        Err(e) => ResponseHelper::json_error(format!("Failed to read the backup destination: {e}")),
    }
}

/// `PUT /api/backup-target/config`
#[derive(Debug, Deserialize)]
pub struct BackupTargetSettingsRequest {
    pub enabled: bool,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub listen: Option<String>,
}

pub async fn handle_backup_target_settings_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<BackupTargetSettingsRequest>,
) -> Response {
    let admin = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    let current = backup_target::load_settings();
    let settings = BackupTargetSettings {
        enabled: body.enabled,
        port: body.port.unwrap_or(current.port),
        listen: body.listen.unwrap_or(current.listen),
    };
    let repo = BackupTenantRepository::new(state.db.pool());
    let tenants = match repo.list().await {
        Ok(tenants) => tenants,
        Err(e) => return ResponseHelper::json_error(format!("Failed to read the tenants: {e}")),
    };
    let settings_for_save = settings.clone();
    match run_op(
        "save backup destination settings",
        BACKUP_OP_TIMEOUT,
        move || backup_target::save_settings(&settings_for_save, &tenants),
    )
    .await
    {
        Ok(()) => {
            crate::events::log_event(format!(
                "Admin '{}' {} the backup destination on port {}",
                admin,
                if body.enabled { "enabled" } else { "disabled" },
                settings.port
            ));
            match payload(&state, &headers).await {
                Ok(payload) => ResponseHelper::json_success(payload),
                Err(e) => ResponseHelper::json_error(format!("Saved, but: {e}")),
            }
        }
        Err(e) => ResponseHelper::json_error(format!("Failed to save the settings: {e}")),
    }
}

/// `GET /api/backup-target` — a tenant's retained data and every orphaned
/// repository directory, so a kept backup can be reclaimed.
///
/// **The defect this closes (2026-11-29):** deleting a tenant without ticking
/// "also delete the received backups" keeps its repository on disk — that is
/// deliberate, the guide says nothing is destroyed by accident. But the row is
/// the only handle the API had on that directory: once it was gone, the direct
/// child directory stayed forever, `POST /api/backup-target/tenants` refused
/// the name ("purge it before reusing the name"), and there was no way to
/// purge it from the product. The admin was told to delete data the UI could
/// no longer reach, so the only route left was a shell on the host.
///
/// Every directory under the repository root that is **not** owned by a live
/// tenant is listed here, and `POST .../retained/{name}/purge` reclaims exactly
/// one of them, with the same path confinement as the tenant delete.
async fn orphaned_repositories(state: &Arc<AppState>) -> Result<Vec<serde_json::Value>, String> {
    let repo = BackupTenantRepository::new(state.db.pool());
    let tenants = repo.list().await.map_err(|e| e.to_string())?;
    let owned: std::collections::HashSet<&str> =
        tenants.iter().map(|tenant| tenant.name.as_str()).collect();
    let root = backup_target::repos_root();
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", root.display())),
    };
    let mut orphans = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if owned.contains(name.as_str()) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.is_dir() {
            continue;
        }
        let used = backup_target::dir_size(&entry.path()).unwrap_or(0);
        orphans.push(serde_json::json!({
            "name": name,
            "repo_path": entry.path().to_string_lossy(),
            "used_bytes": used,
        }));
    }
    orphans.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["name"].as_str().unwrap_or_default())
    });
    Ok(orphans)
}

/// `POST /api/backup-target/retained/{name}/purge` — delete the repository a
/// deleted tenant left behind. Admin only, and confined to the tenant's exact
/// direct child under the destination root.
pub async fn handle_backup_retained_purge(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let admin = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    if let Err(e) = backup_target::validate_tenant_name(&name) {
        return ResponseHelper::json_error(e);
    }
    // A live tenant's directory is never purgeable through this route: the
    // tenant delete owns that decision (and revokes access first).
    let repo = BackupTenantRepository::new(state.db.pool());
    match repo.list().await {
        Ok(tenants) if tenants.iter().any(|tenant| tenant.name == name) => {
            return ResponseHelper::json_error(format!(
                "'{name}' is still a tenant; remove the tenant instead of purging its data"
            ))
        }
        Ok(_) => {}
        Err(e) => return ResponseHelper::json_error(format!("Failed to read the tenants: {e}")),
    }
    let root = backup_target::repos_root();
    let path = match backup_target::repo_path_for(&root, &name) {
        Ok(path) => path,
        Err(e) => return ResponseHelper::json_error(e),
    };
    // Same confinement as the tenant delete: the derived direct child, and an
    // existing symlink must not resolve outside the root.
    if let Err(e) = backup_target::validate_repo_data_path(&root, &name, &path.to_string_lossy()) {
        return ResponseHelper::json_error(e);
    }
    let target = path.clone();
    let result = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("the data could not be deleted: {error}")),
    })
    .await;
    match result {
        Ok(Ok(())) => {
            crate::events::log_event(format!(
                "Admin '{admin}' purged the retained backups of deleted tenant '{name}'"
            ));
            match payload(&state, &headers).await {
                Ok(mut payload) => {
                    if let Ok(orphans) = orphaned_repositories(&state).await {
                        payload["retained"] = serde_json::json!(orphans);
                    }
                    ResponseHelper::json_success(payload)
                }
                Err(e) => ResponseHelper::json_internal_error(format!("Purged, but: {e}")),
            }
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Purge failed: {e}")),
        Err(e) => ResponseHelper::json_internal_error(format!("Purge failed: {e}")),
    }
}

/// `POST /api/backup-target/tenants`
#[derive(Debug, Deserialize)]
pub struct CreateTenantRequest {
    pub name: String,
    /// `0` or absent = unlimited.
    #[serde(default)]
    pub quota_bytes: i64,
}

pub async fn handle_backup_tenant_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<CreateTenantRequest>,
) -> Response {
    let admin = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    // The typed name is validated as typed: silently lowercasing it would mean
    // the admin's screen no longer matches the repository the source must be
    // pointed at. A mixed-case name is refused with that reason instead.
    let name = body.name.trim().to_string();
    if let Err(e) = backup_target::validate_tenant_name(&name) {
        return ResponseHelper::json_error(e);
    }
    if let Err(e) = backup_target::validate_quota(body.quota_bytes) {
        return ResponseHelper::json_error(e);
    }
    let repo = BackupTenantRepository::new(state.db.pool());
    match repo.name_taken(&name, None).await {
        Ok(true) => {
            return ResponseHelper::json_error(format!(
                "A backup tenant named '{name}' already exists"
            ))
        }
        Ok(false) => {}
        Err(e) => return ResponseHelper::json_error(format!("Failed to check the name: {e}")),
    }

    let repo_path = match backup_target::repo_path_for(&backup_target::repos_root(), &name) {
        Ok(path) => path,
        Err(e) => return ResponseHelper::json_error(e),
    };
    // Delete keeps received data by default. Reusing the same name while that
    // data exists would issue a new encryption password for an old repository.
    match std::fs::symlink_metadata(&repo_path) {
        Ok(metadata) if metadata.is_symlink() => {
            return ResponseHelper::json_error(
                "A tenant with this name already has a repository path".to_string(),
            )
        }
        Ok(metadata) if metadata.is_dir() => {
            let mut entries = match std::fs::read_dir(&repo_path) {
                Ok(entries) => entries,
                Err(error) => {
                    return ResponseHelper::json_internal_error(format!(
                        "Cannot inspect the existing repository: {error}"
                    ))
                }
            };
            if entries.next().is_some() {
                return ResponseHelper::json_error(format!(
                    "Received backup data already exists for '{name}'; purge it before reusing the name"
                ));
            }
        }
        Ok(_) => {
            return ResponseHelper::json_error(
                "A tenant with this name already has a repository path".to_string(),
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return ResponseHelper::json_internal_error(format!(
                "Cannot inspect the repository path: {error}"
            ))
        }
    }
    if let Err(error) = std::fs::create_dir_all(&repo_path) {
        return ResponseHelper::json_internal_error(format!(
            "Cannot create the repository directory: {error}"
        ));
    }

    let token = backup_target::generate_token();
    let repo_password = backup_target::generate_repo_password();
    let auth_hash = backup_target::htpasswd_entry(&name, &token);
    let token_hash = backup_target::hash_token(&token);
    let sealed = match secret_box::seal(&format!("backup-tenant:{name}"), &repo_password) {
        Ok(sealed) => sealed,
        Err(e) => return ResponseHelper::json_error(format!("Could not store the password: {e}")),
    };
    let repo_path_text = repo_path.to_string_lossy().to_string();

    let created = repo
        .create(
            &name,
            &auth_hash,
            &token_hash,
            &sealed,
            &repo_path_text,
            body.quota_bytes,
            &admin,
        )
        .await;
    let tenant = match created {
        Ok(tenant) => tenant,
        Err(e) => {
            let _ = std::fs::remove_dir(&repo_path);
            return ResponseHelper::json_error(format!("Failed to save the tenant: {e}"));
        }
    };

    let settings = backup_target::load_settings();
    let tenants = match repo.list().await {
        Ok(tenants) => tenants,
        Err(e) => {
            let _ = repo.delete(tenant.id).await;
            let _ = std::fs::remove_dir(&repo_path);
            return ResponseHelper::json_internal_error(format!("Failed to read tenants: {e}"));
        }
    };
    if let Err(e) = run_op(
        "apply the backup destination",
        BACKUP_OP_TIMEOUT,
        move || backup_target::apply(&settings, &tenants),
    )
    .await
    {
        // The one-time secrets have not been returned yet, so rollback is safe
        // and leaves no orphan tenant whose credentials were lost.
        let _ = repo.delete(tenant.id).await;
        let _ = std::fs::remove_dir(&repo_path);
        return ResponseHelper::json_internal_error(format!(
            "The tenant could not be activated: {e}"
        ));
    }
    crate::events::log_event(format!(
        "Admin '{}' added backup tenant '{}' (quota {})",
        admin,
        tenant.name,
        if tenant.quota_bytes > 0 {
            format!("{} bytes", tenant.quota_bytes)
        } else {
            "unlimited".to_string()
        }
    ));

    // The only time the token and the repository password are ever returned.
    let settings = backup_target::load_settings();
    let host = advertised_host(&headers);
    ResponseHelper::json_success(serde_json::json!({
        "tenant": backup_target::tenant_json(
            &tenant,
            0,
            &settings,
            &host,
        ),
        "token": token,
        "repository_password": repo_password,
        "repository_url": backup_target::repository_url(&settings, &host, &tenant.name),
        "shown_once": "Copy these values now: the token and the repository password are stored only as hashes and are never shown again.",
    }))
}

/// `PUT /api/backup-target/tenants/{id}`
#[derive(Debug, Deserialize)]
pub struct UpdateTenantRequest {
    #[serde(default)]
    pub quota_bytes: Option<i64>,
    #[serde(default)]
    pub verify_enabled: Option<bool>,
}

pub async fn handle_backup_tenant_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<UpdateTenantRequest>,
) -> Response {
    let admin = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    let repo = BackupTenantRepository::new(state.db.pool());
    let existing = match repo.find(id).await {
        Ok(Some(tenant)) => tenant,
        Ok(None) => {
            return ResponseHelper::json_error_with_status(
                axum::http::StatusCode::NOT_FOUND,
                "That tenant no longer exists".to_string(),
            )
        }
        Err(e) => return ResponseHelper::json_error(format!("Failed to read the tenant: {e}")),
    };
    let quota = body.quota_bytes.unwrap_or(existing.quota_bytes);
    if let Err(e) = backup_target::validate_quota(quota) {
        return ResponseHelper::json_error(e);
    }
    let verify = body.verify_enabled.unwrap_or(existing.verify_enabled != 0);
    if let Err(e) = repo.set_quota_and_verify(id, quota, verify).await {
        return ResponseHelper::json_error(format!("Failed to save the tenant: {e}"));
    }
    // Raising the quota may unblock a revoked tenant: re-evaluate from the
    // current size rather than waiting for the next watchdog tick.
    let tenants = repo.list().await.unwrap_or_default();
    let usage = match backup_target::tenant_usage(&tenants) {
        Ok(usage) => usage,
        Err(error) => {
            return ResponseHelper::json_internal_error(format!(
                "Could not measure backup repositories: {error}"
            ))
        }
    };
    let used = usage.get(&id).copied().unwrap_or(0);
    let blocked = backup_target::quota_verdict(used, quota).blocks();
    if blocked != existing.is_over_quota() {
        let _ = repo.set_over_quota(id, blocked).await;
    }
    let settings = backup_target::load_settings();
    let tenants = repo.list().await.unwrap_or_default();
    if let Err(e) = backup_target::apply(&settings, &tenants) {
        return ResponseHelper::json_error(format!(
            "Saved, but the daemon could not be updated: {e}"
        ));
    }
    crate::events::log_event(format!(
        "Admin '{}' updated backup tenant '{}' (quota {} bytes, verification {})",
        admin,
        existing.name,
        quota,
        if verify { "on" } else { "off" }
    ));
    match payload(&state, &headers).await {
        Ok(payload) => ResponseHelper::json_success(payload),
        Err(e) => ResponseHelper::json_error(format!("Saved, but: {e}")),
    }
}

/// `POST /api/backup-target/tenants/{id}/rotate`
pub async fn handle_backup_tenant_rotate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let admin = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    let repo = BackupTenantRepository::new(state.db.pool());
    let existing = match repo.find(id).await {
        Ok(Some(tenant)) => tenant,
        Ok(None) => {
            return ResponseHelper::json_error_with_status(
                axum::http::StatusCode::NOT_FOUND,
                "That tenant no longer exists".to_string(),
            )
        }
        Err(e) => return ResponseHelper::json_error(format!("Failed to read the tenant: {e}")),
    };
    let token = backup_target::generate_token();
    let auth_hash = backup_target::htpasswd_entry(&existing.name, &token);
    let token_hash = backup_target::hash_token(&token);
    let tenant = match repo.set_credentials(id, &auth_hash, &token_hash).await {
        Ok(tenant) => tenant,
        Err(e) => return ResponseHelper::json_error(format!("Failed to save the tenant: {e}")),
    };
    let settings = backup_target::load_settings();
    let tenants = match repo.list().await {
        Ok(tenants) => tenants,
        Err(error) => {
            let _ = repo
                .set_credentials(id, &existing.auth_hash, &existing.token_hash)
                .await;
            return ResponseHelper::json_internal_error(format!("Failed to read tenants: {error}"));
        }
    };
    if let Err(error) = backup_target::apply(&settings, &tenants) {
        let _ = repo
            .set_credentials(id, &existing.auth_hash, &existing.token_hash)
            .await;
        if let Ok(previous_tenants) = repo.list().await {
            let _ = backup_target::apply(&settings, &previous_tenants);
        }
        return ResponseHelper::json_internal_error(format!(
            "The token could not be activated: {error}"
        ));
    }
    crate::events::log_event(format!(
        "Admin '{}' rotated the credentials of backup tenant '{}'",
        admin, tenant.name
    ));
    let host = advertised_host(&headers);
    ResponseHelper::json_success(serde_json::json!({
        "token": token,
        "repository_url": backup_target::repository_url(&settings, &host, &tenant.name),
        "warning": "The repository encryption password is unchanged, so existing snapshots remain readable. Update the source with this new HTTP token.",
    }))
}

/// `DELETE /api/backup-target/tenants/{id}`
#[derive(Debug, Deserialize, Default)]
pub struct DeleteTenantRequest {
    /// Whether the received repository directory is deleted too.
    #[serde(default)]
    pub delete_data: bool,
}

pub async fn handle_backup_tenant_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Option<Json<DeleteTenantRequest>>,
) -> Response {
    let admin = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    let repo = BackupTenantRepository::new(state.db.pool());
    let existing = match repo.find(id).await {
        Ok(Some(tenant)) => tenant,
        Ok(None) => {
            return ResponseHelper::json_error_with_status(
                axum::http::StatusCode::NOT_FOUND,
                "That tenant no longer exists".to_string(),
            )
        }
        Err(e) => return ResponseHelper::json_error(format!("Failed to read the tenant: {e}")),
    };
    let delete_data = body.map(|Json(b)| b.delete_data).unwrap_or(false);
    let purge_path = if delete_data {
        match backup_target::validate_repo_data_path(
            &backup_target::repos_root(),
            &existing.name,
            &existing.repo_path,
        ) {
            Ok(path) => Some(path),
            Err(error) => return ResponseHelper::json_error(error),
        }
    } else {
        None
    };

    // Revoke HTTP access before deleting the row or walking the repository.
    // A failed revoke leaves the tenant intact and retryable.
    let settings = backup_target::load_settings();
    let all_tenants = match repo.list().await {
        Ok(tenants) => tenants,
        Err(error) => {
            return ResponseHelper::json_internal_error(format!("Failed to read tenants: {error}"))
        }
    };
    let remaining: Vec<_> = all_tenants
        .iter()
        .filter(|tenant| tenant.id != id)
        .cloned()
        .collect();
    if let Err(error) = backup_target::apply(&settings, &remaining) {
        return ResponseHelper::json_internal_error(format!(
            "The tenant access could not be revoked: {error}"
        ));
    }
    if let Err(error) = repo.delete(id).await {
        let _ = backup_target::apply(&settings, &all_tenants);
        return ResponseHelper::json_internal_error(format!(
            "Failed to delete the tenant: {error}"
        ));
    }

    let mut warning = None;
    let mut data_deleted = None;
    if let Some(path) = purge_path {
        match std::fs::remove_dir_all(&path) {
            Ok(()) => data_deleted = Some(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => data_deleted = Some(true),
            Err(error) => {
                data_deleted = Some(false);
                warning = Some(format!("The repository data could not be deleted: {error}"));
            }
        }
    }
    crate::events::log_event(format!(
        "Admin '{}' deleted backup tenant '{}' ({}){}",
        admin,
        existing.name,
        if delete_data {
            "repository data purge requested"
        } else {
            "repository data kept"
        },
        warning
            .as_deref()
            .map(|w| format!(": {w}"))
            .unwrap_or_default()
    ));
    match payload(&state, &headers).await {
        Ok(mut payload) => {
            payload["data_deleted"] = serde_json::json!(data_deleted);
            if let Some(warning) = warning {
                payload["warning"] = serde_json::json!(warning);
            }
            ResponseHelper::json_success(payload)
        }
        Err(error) => ResponseHelper::json_internal_error(format!("Deleted, but: {error}")),
    }
}

/// `POST /api/backup-target/tenants/{id}/verify`
pub async fn handle_backup_tenant_verify(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let admin = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    let repo = BackupTenantRepository::new(state.db.pool());
    let tenant: BackupTenant = match repo.find(id).await {
        Ok(Some(tenant)) => tenant,
        Ok(None) => {
            return ResponseHelper::json_error_with_status(
                axum::http::StatusCode::NOT_FOUND,
                "That tenant no longer exists".to_string(),
            )
        }
        Err(e) => return ResponseHelper::json_error(format!("Failed to read the tenant: {e}")),
    };
    if !crate::restic::ResticService::is_available() {
        return ResponseHelper::json_unavailable("restic is not installed on this host");
    }
    let password = match secret_box::open(&tenant.secret_scope(), &tenant.repo_password_sealed) {
        Ok(password) => password,
        Err(e) => {
            return ResponseHelper::json_error(format!(
                "The repository password cannot be read: {e}"
            ))
        }
    };
    let repository = tenant.repo_path.clone();
    let result = run_op(
        "verify the backup repository",
        VERIFY_OP_TIMEOUT,
        move || {
            backup_target::verify_repository(&repository, &password).map(|outcome| outcome.message)
        },
    )
    .await;
    match &result {
        Ok(message) => {
            let _ = repo.record_verification(id, true, message).await;
            crate::events::log_event(format!(
                "Admin '{}' verified backup tenant '{}': {}",
                admin, tenant.name, message
            ));
        }
        Err(e) => {
            let _ = repo.record_verification(id, false, e).await;
            crate::events::log_event(format!(
                "Admin '{}' verified backup tenant '{}': FAILED — {e}",
                admin, tenant.name
            ));
        }
    }
    match result {
        Ok(message) => ResponseHelper::json_success(
            serde_json::json!({ "verified": true, "message": message }),
        ),
        Err(e) => ResponseHelper::json_error(format!("The repository check failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_host_handles_ports_and_ipv6_literals() {
        for (value, expected) in [
            ("nas.lan:8099", "nas.lan"),
            ("[2001:db8::1]:8099", "2001:db8::1"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(axum::http::header::HOST, value.parse().unwrap());
            assert_eq!(advertised_host(&headers), expected);
        }
    }
}
