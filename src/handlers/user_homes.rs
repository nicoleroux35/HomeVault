/* =============================================================================
 * File          : user_homes.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 10/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Per-user home folders: get, create/update and delete a user's home
 *   (on /home or on a chosen disk, with an optional explicit absolute path
 *   validated against traversal), list the disks eligible to host homes,
 *   and manage the hard size quota attached to the folder. Home-folder
 *   mutations are admin-only.
 *
 * Dependencies:
 *   - axum (>= 0.8)
 *   - chrono (>= 0.4)
 *
 * Usage:
 *   Routes /api/user-homes and /api/available-home-disks in
 *   src/web/mod.rs; disk work via DiskService, quotas via QuotaService.
 * =============================================================================
 */

//! Per-user home-folder endpoints: enable/disable a home on a chosen disk,
//! optional custom path, hard quota, and deletion (with optional wipe).

use crate::disk::DiskService;
use crate::handlers::{users_models::*, AppState};
use crate::quota::QuotaService;
use crate::storage::user_home_repo::UserHomeRepository;
use crate::utils::process::run_timed_async_result;
use crate::utils::ResponseHelper;
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::Response,
};
use chrono::Utc;
use std::sync::Arc;

/// Deadline on one host-account command of this module (`id`, `chown -R`).
///
/// `chown -R` on an unmounted home directory walks nothing for ever, and `id`
/// behind a dead NSS backend never answers — both used to block the request
/// with no ceiling (ROADMAP X.9).
const HOME_HOST_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Builds the absolute path for a user's home folder.
pub(crate) fn build_home_path(disk_mount_point: &str, username: &str) -> String {
    if disk_mount_point == "/home" || disk_mount_point.is_empty() {
        crate::config::paths::user_home_path(username)
            .to_string_lossy()
            .into_owned()
    } else {
        format!(
            "{}/users/{}",
            disk_mount_point.trim_end_matches('/'),
            username
        )
    }
}

/// Roots a home folder must never sit at or under (OWASP path-traversal / SSRF
/// hardening — an admin-supplied folder path is untrusted input).
const FORBIDDEN_HOME_ROOTS: &[&str] = &[
    "/bin", "/boot", "/dev", "/etc", "/lib", "/lib32", "/lib64", "/libx32", "/proc", "/root",
    "/run", "/sbin", "/sys", "/usr", "/var",
];

/// Validates an admin-supplied absolute home-directory path and returns the
/// cleaned, symlink-resolved path. The leaf directory need not exist yet, but
/// its parent must be a real existing directory. Rejects relative paths,
/// `.`/`..` components, control characters, the filesystem root, every system
/// directory in `FORBIDDEN_HOME_ROOTS`, and anything inside the HomeVault data
/// directory.
pub(crate) fn validate_custom_home_path(raw: &str) -> Result<String, String> {
    let p = raw.trim();
    if p.is_empty() {
        return Err("Home directory path is empty".to_string());
    }
    if !p.starts_with('/') {
        return Err("Home directory path must be absolute".to_string());
    }
    if p.contains('\0') || p.contains('\n') || p.contains('\r') {
        return Err("Home directory path contains invalid characters".to_string());
    }

    let path = std::path::Path::new(p);
    for comp in path.components() {
        use std::path::Component;
        match comp {
            Component::RootDir | Component::Normal(_) => {}
            _ => return Err("Home directory path must not contain '.' or '..'".to_string()),
        }
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "Home directory path must name a directory".to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "Home directory path has no parent".to_string())?;

    // Canonicalize the parent so a symlink can't smuggle the real target
    // outside the checks below.
    let parent_real = std::fs::canonicalize(parent)
        .map_err(|_| format!("Parent directory '{}' does not exist", parent.display()))?;
    if !parent_real.is_dir() {
        return Err(format!("'{}' is not a directory", parent.display()));
    }

    let resolved = parent_real.join(file_name);
    let check = match std::fs::canonicalize(&resolved) {
        Ok(real) => {
            if !real.is_dir() {
                return Err(format!(
                    "'{}' exists and is not a directory",
                    resolved.display()
                ));
            }
            real
        }
        Err(_) => resolved,
    };
    let s = check.to_string_lossy().into_owned();

    if s == "/" {
        return Err("Home directory cannot be the filesystem root".to_string());
    }
    for root in FORBIDDEN_HOME_ROOTS {
        if s == *root || s.starts_with(&format!("{}/", root)) {
            return Err(format!(
                "Home directory cannot be placed under the system directory '{}'",
                root
            ));
        }
    }
    let data_dir = crate::config::paths::base_dir();
    let data_s = data_dir.to_string_lossy();
    let data_prefix = format!("{}/", data_s.trim_end_matches('/'));
    if s == data_s || s.starts_with(&data_prefix) {
        return Err(
            "Home directory cannot be placed inside the HomeVault data directory".to_string(),
        );
    }

    Ok(s)
}

/// The mounted partition with the longest mount-point that is a prefix of
/// `path` (so a home folder on a sub-mount is quota'd against that sub-mount,
/// not `/`).
fn containing_partition<'a>(
    path: &str,
    partitions: &'a [crate::disk::PartitionInfo],
) -> Option<&'a crate::disk::PartitionInfo> {
    partitions
        .iter()
        .filter(|p| {
            let mp = p.mount_point.trim_end_matches('/');
            mp.is_empty() // "/" trims to ""
                || path == p.mount_point
                || path.starts_with(&format!("{}/", mp))
        })
        .max_by_key(|p| p.mount_point.trim_end_matches('/').len())
}

/// Creates or removes a user's home folder on disk and updates the DB.
/// Called from both user_homes handlers and users handlers.
///
/// `size_bytes` is the hard disk-quota limit for the home directory; `None` or
/// `0` means no limit. On success returns `Ok(None)`, or `Ok(Some(warning))`
/// when the folder was saved but the size limit could not be enforced (the
/// target filesystem is not mounted with quota support).
pub(crate) async fn apply_home_folder(
    state: &Arc<AppState>,
    username: &str,
    enabled: bool,
    disk: Option<&str>,
    custom_path: Option<&str>,
    size_bytes: Option<i64>,
) -> Result<Option<String>, String> {
    let repo = UserHomeRepository::new(state.db.pool());

    if enabled {
        // Validate the picked directory **first**: it is the security gate, and
        // an invalid path must be refused for what it is even when the account
        // or the host is not ready (the account guard below would otherwise
        // mask it with an unrelated message).
        let picked = custom_path.map(str::trim).filter(|p| !p.is_empty());
        let picked_validated = match picked {
            Some(raw) => Some(validate_custom_home_path(raw)?),
            None => None,
        };

        // A home folder belongs to a Linux account: it is chowned to the
        // account's uid and quota-limited per uid. An appliance provisioning
        // host identities (`HV_HOST_SYNC=1`, the systemd unit) already created
        // it with the account; a bare dev process did not, and the `id -u`
        // lookup below then failed — which the create handler only logged
        // before answering "User created successfully".
        if crate::host_accounts::host_sync_enabled() {
            crate::host_accounts::HostAccountService::ensure_linux_account(username)
                .await
                .map_err(|e| format!("the Linux account could not be provisioned: {e}"))?;
        } else if !crate::host_accounts::HostAccountService::exists(username).await {
            return Err(format!(
                "'{username}' has no Linux account on this host (host account sync is off), so a home folder cannot be created for it"
            ));
        }

        // Verify the disk/partition exists
        let partitions = DiskService::list_partitions()
            .await
            .map_err(|e| format!("Failed to list partitions: {}", e))?;

        // Two ways to place the folder: an explicit picked directory (wins), or
        // a disk whose derived `<mount>/users/<name>` path is used. For a picked
        // directory `disk` is stored as NULL — that is the signal the frontend
        // uses to reopen it as a custom folder rather than a disk selection;
        // the quota still runs against the resolved containing `partition`.
        let (home_path, partition, disk_label): (
            String,
            crate::disk::PartitionInfo,
            Option<String>,
        ) = if let Some(home_path) = picked_validated {
            let partition = containing_partition(&home_path, &partitions)
                .cloned()
                .ok_or_else(|| {
                    format!("Could not determine which disk contains '{}'", home_path)
                })?;
            (home_path, partition, None)
        } else {
            let mount_point = disk.unwrap_or("/home");
            let partition = partitions
                .iter()
                .find(|p| p.mount_point == mount_point || p.device == mount_point)
                .cloned()
                .ok_or_else(|| {
                    format!("Disk/partition '{}' not found or not mounted", mount_point)
                })?;
            let home_path = build_home_path(&partition.mount_point, username);
            (home_path, partition, Some(mount_point.to_string()))
        };

        // Create the directory
        tokio::fs::create_dir_all(&home_path)
            .await
            .map_err(|e| format!("Failed to create home directory '{}': {}", home_path, e))?;

        // Get uid/gid of the user
        // Bounded: `id` behind a dead NSS backend blocks forever, and this runs
        // inside the home-folder provisioning path (ROADMAP X.9).
        let uid_output = run_timed_async_result(
            tokio::process::Command::new("id").args(["-u", username]),
            HOME_HOST_OP_TIMEOUT,
        )
        .await
        .map_err(|e| format!("Failed to get UID for {}: {}", username, e))?;

        let gid_output = run_timed_async_result(
            tokio::process::Command::new("id").args(["-g", username]),
            HOME_HOST_OP_TIMEOUT,
        )
        .await
        .map_err(|e| format!("Failed to get GID for {}: {}", username, e))?;

        if !uid_output.status.success() || !gid_output.status.success() {
            return Err(format!(
                "User '{}' does not exist as a system user (cannot chown)",
                username
            ));
        }

        let uid = String::from_utf8_lossy(&uid_output.stdout)
            .trim()
            .to_string();
        let gid = String::from_utf8_lossy(&gid_output.stdout)
            .trim()
            .to_string();

        // `sudo` is a no-op for the root deployment and the only way to hand
        // a home folder to its owner under the optional non-root deployment;
        // the grant is confined to `/home/homevault/*`.
        let chown_output = run_timed_async_result(
            tokio::process::Command::new("sudo").args([
                "chown",
                "-R",
                &format!("{}:{}", uid, gid),
                &home_path,
            ]),
            HOME_HOST_OP_TIMEOUT,
        )
        .await
        .map_err(|e| format!("Failed to chown '{}': {}", home_path, e))?;

        if !chown_output.status.success() {
            let stderr = String::from_utf8_lossy(&chown_output.stderr);
            tracing::warn!("chown warning on '{}': {}", home_path, stderr);
        }

        // A positive limit is a real quota; None/0 means "unlimited".
        let limit = size_bytes.filter(|&b| b > 0);
        let mut warning: Option<String> = None;

        if let Some(limit) = limit {
            if (limit as u128) > partition.available_bytes as u128 {
                return Err(format!(
                    "Home directory size ({}) exceeds the free space available on '{}'",
                    QuotaService::format_size_kb(QuotaService::bytes_to_quota_kb(limit)),
                    partition.mount_point
                ));
            }
            let quota = QuotaService::apply(username, &home_path, Some(limit)).await;
            if !quota.enforced {
                let reason = quota
                    .reason
                    .unwrap_or_else(|| "the filesystem gave no reason".to_string());
                tracing::warn!(
                    "Home-dir quota for user '{}' at '{}' is NOT enforced: {}",
                    username,
                    home_path,
                    reason
                );
                warning = Some(format!(
                    "Home folder saved, but the {} size limit is NOT enforced: {}. \
                     The limit is stored and will be applied as soon as the filesystem \
                     supports it.",
                    QuotaService::format_size_kb(QuotaService::bytes_to_quota_kb(limit)),
                    reason
                ));
            }
        } else {
            // Unlimited: clear any quota left over from a previous limit.
            // A failure here is not fatal — the folder stays usable and the
            // stored configuration is unlimited, which is what the UI shows.
            let cleared = QuotaService::apply(username, &home_path, None).await;
            if !cleared.enforced {
                tracing::warn!(
                    "Could not clear the previous quota for user '{}' at '{}': {:?}",
                    username,
                    home_path,
                    cleared.reason
                );
            }
        }

        let home = crate::storage::user_home_repo::UserHome {
            username: username.to_string(),
            enabled: true,
            disk: disk_label,
            path: Some(home_path.clone()),
            created_at: Utc::now(),
            size_limit_bytes: limit,
        };
        repo.upsert(&home)
            .await
            .map_err(|e| format!("Failed to save home config: {}", e))?;

        tracing::info!(
            "Home folder created for user '{}' at '{}'",
            username,
            home.path.as_ref().unwrap_or(&home_path)
        );

        return Ok(warning);
    } else {
        // Disable: remove from DB but keep the folder on disk
        if let Some(existing) = repo
            .find_by_username(username)
            .await
            .map_err(|e| e.to_string())?
        {
            if existing.enabled {
                let mut updated = existing;
                updated.enabled = false;
                updated.path = None;
                repo.upsert(&updated)
                    .await
                    .map_err(|e| format!("Failed to update home config: {}", e))?;
            }
        }
    }

    Ok(None)
}

/// Returns the home folder configuration for a user.
#[axum_macros::debug_handler]
pub async fn handle_user_home_get(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = crate::handlers::admin_guard::require_auth(&state, &headers).await {
        return resp;
    }

    let repo = UserHomeRepository::new(state.db.pool());
    match repo.find_by_username(&username).await {
        Ok(Some(home)) => {
            // Report what the filesystem actually does, not what was requested:
            // the UI shows `enforced` / `reason` verbatim.
            let quota = match home.path.as_deref() {
                Some(path) if home.enabled => {
                    Some(QuotaService::inspect(&username, path, home.size_limit_bytes).await)
                }
                _ => None,
            };
            ResponseHelper::json_success(serde_json::json!({
                "enabled": home.enabled,
                "disk": home.disk,
                "path": home.path,
                "created_at": home.created_at,
                "size_bytes": home.size_limit_bytes,
                "quota": quota,
            }))
        }
        Ok(None) => ResponseHelper::json_success(serde_json::json!({
            "enabled": false,
            "disk": (),
            "path": (),
            "created_at": (),
            "size_bytes": (),
            "quota": ()
        })),
        Err(e) => ResponseHelper::json_error(format!("Failed to get home config: {}", e)),
    }
}

/// Enables or disables a user's home folder, optionally on a specific disk.
#[axum_macros::debug_handler]
pub async fn handle_user_home_put(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    headers: HeaderMap,
    req: axum::extract::Json<SetHomeFolderRequest>,
) -> Response {
    let caller = match crate::handlers::admin_guard::require_account_manager(&state, &headers).await
    {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    if let Some(resp) =
        crate::handlers::users::account_manager_target_denied(&state, &caller, &username).await
    {
        return resp;
    }

    if let Some(sz) = req.size_bytes {
        if sz < 0 {
            return ResponseHelper::json_error(
                "Home directory size cannot be negative".to_string(),
            );
        }
    }

    if state.auth.user_exists(&username).await {
        tracing::debug!(
            "apply_home_folder: username={}, enabled={}, disk={:?}, path={:?}, size_bytes={:?}",
            username,
            req.enabled,
            req.disk,
            req.path,
            req.size_bytes
        );
        match apply_home_folder(
            &state,
            &username,
            req.enabled,
            req.disk.as_deref(),
            req.path.as_deref(),
            req.size_bytes,
        )
        .await
        {
            Ok(warning) => ResponseHelper::json_success(
                warning.unwrap_or_else(|| "Home folder updated".to_string()),
            ),
            Err(e) => ResponseHelper::json_error(e),
        }
    } else {
        ResponseHelper::json_error("User does not exist".to_string())
    }
}

/// Deletes a user's home folder from disk and removes the DB record.
#[axum_macros::debug_handler]
pub async fn handle_user_home_delete(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match crate::handlers::admin_guard::require_account_manager(&state, &headers).await
    {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    if let Some(resp) =
        crate::handlers::users::account_manager_target_denied(&state, &caller, &username).await
    {
        return resp;
    }

    let repo = UserHomeRepository::new(state.db.pool());

    // Get path from DB before deleting record
    let path = repo
        .find_by_username(&username)
        .await
        .ok()
        .flatten()
        .and_then(|h| h.path);

    // Delete the home directory from disk if it exists
    if let Some(ref home_path) = path {
        match tokio::fs::remove_dir_all(home_path).await {
            Ok(_) => {
                tracing::info!(
                    "Deleted home folder '{}' for user '{}'",
                    home_path,
                    username
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to delete home folder '{}' for user '{}': {}",
                    home_path,
                    username,
                    e
                );
                return ResponseHelper::json_error(format!(
                    "Failed to delete home folder '{}': {}",
                    home_path, e
                ));
            }
        }
    }

    match repo.delete(&username).await {
        Ok(_) => ResponseHelper::json_success("Home folder deleted".to_string()),
        Err(e) => ResponseHelper::json_error(format!("Failed to delete home config: {}", e)),
    }
}

/// A disk available for use as a user home folder.
#[derive(Debug, serde::Serialize)]
pub struct AvailableHomeDisksResponse {
    pub device: String,
    pub mount_point: String,
    pub filesystem: String,
    pub available_bytes: u64,
    pub total_bytes: u64,
}

/// Read-only filesystems that can be mounted on a partition but can never
/// hold a home folder. `squashfs` is the one that actually shows up on a
/// stock Ubuntu/Debian host: every snap package mounts a read-only squashfs
/// image on a loop device, so without this filter the picker offered
/// `/snap/core20/<rev>`-style mounts with 0 bytes free (confirmed live —
/// `lsblk` reported 16 of them on a dev host, and picking one left the size
/// slider with `min == max == 0`). `iso9660`/`erofs` are the same story for
/// mounted install media.
fn is_writable_home_filesystem(filesystem: &str) -> bool {
    !matches!(filesystem, "squashfs" | "iso9660" | "erofs")
}

/// A mount point that can host a home folder: writable filesystem **and** not
/// inside a system directory.
///
/// The filesystem filter alone offered `/boot/efi` (vfat) as a home disk, but
/// the derived path `<mount>/users/<name>` is refused by
/// [`validate_custom_home_path`] (`FORBIDDEN_HOME_ROOTS`), so the choice could
/// never be saved. A picker must not offer a target the server rejects.
fn is_home_disk_candidate(mount_point: &str, filesystem: &str) -> bool {
    if !is_writable_home_filesystem(filesystem) {
        return false;
    }
    let mount = mount_point.trim_end_matches('/');
    FORBIDDEN_HOME_ROOTS
        .iter()
        .all(|root| mount != *root && !mount.starts_with(&format!("{}/", root)))
}

/// Lists all mounted partitions that can be used as user home disks.
#[axum_macros::debug_handler]
pub async fn handle_available_home_disks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = crate::handlers::admin_guard::require_auth(&state, &headers).await {
        return resp;
    }

    match DiskService::list_partitions().await {
        Ok(partitions) => {
            let disks: Vec<AvailableHomeDisksResponse> = partitions
                .into_iter()
                .filter(|p| is_home_disk_candidate(&p.mount_point, &p.filesystem))
                .map(|p| AvailableHomeDisksResponse {
                    device: p.device,
                    mount_point: p.mount_point,
                    filesystem: p.filesystem,
                    available_bytes: p.available_bytes,
                    total_bytes: p.size_bytes,
                })
                .collect();
            ResponseHelper::json_success(disks)
        }
        Err(e) => ResponseHelper::json_error(format!("Failed to list disks: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_writable_home_filesystem() {
        // Real writable filesystems stay offered.
        for fs in [
            "ext4", "xfs", "btrfs", "zfs", "f2fs", "vfat", "ntfs", "exfat", "unknown",
        ] {
            assert!(
                is_writable_home_filesystem(fs),
                "{fs} should be offered as a home disk"
            );
        }
        // Read-only mounts (snap squashfs images, install media) never can.
        for fs in ["squashfs", "iso9660", "erofs"] {
            assert!(
                !is_writable_home_filesystem(fs),
                "{fs} must never be offered as a home disk"
            );
        }
    }

    #[test]
    fn test_home_disk_candidate_skips_system_mounts() {
        // The picker offered `/boot/efi`, but `<mount>/users/<name>` there is
        // refused by `validate_custom_home_path`, so the choice could never be
        // saved.
        assert!(!is_home_disk_candidate("/boot/efi", "vfat"));
        assert!(!is_home_disk_candidate("/boot", "ext4"));
        assert!(!is_home_disk_candidate("/var/lib", "ext4"));
        // Read-only media stays refused for its filesystem, too.
        assert!(!is_home_disk_candidate("/media/usb", "squashfs"));
        // A real data mount, the root filesystem and a trailing slash all stay
        // offered.
        assert!(is_home_disk_candidate("/media/nicolas/500GB", "ext4"));
        assert!(is_home_disk_candidate("/", "ext4"));
        assert!(is_home_disk_candidate("/srv/data/", "xfs"));
    }

    #[test]
    fn test_validate_custom_home_path_rejects_relative() {
        assert!(validate_custom_home_path("home/x").is_err());
        assert!(validate_custom_home_path("").is_err());
        assert!(validate_custom_home_path("   ").is_err());
    }

    #[test]
    fn test_validate_custom_home_path_rejects_traversal() {
        assert!(validate_custom_home_path("/home/../etc/passwd").is_err());
        assert!(validate_custom_home_path("/mnt/pool/../../etc").is_err());
        assert!(validate_custom_home_path("/..").is_err());
        // `std::path::Component` normalizes a bare `.` away, so `/home/./x`
        // is just `/home/x` — not a traversal and correctly accepted.
    }

    #[test]
    fn test_validate_custom_home_path_rejects_control_chars() {
        assert!(validate_custom_home_path("/home/x\ny").is_err());
        assert!(validate_custom_home_path("/home/x\0y").is_err());
    }

    #[test]
    fn test_validate_custom_home_path_rejects_root_and_system_dirs() {
        assert!(validate_custom_home_path("/").is_err());
        for root in FORBIDDEN_HOME_ROOTS {
            assert!(
                validate_custom_home_path(&format!("{}/homes/alice", root)).is_err(),
                "expected {} to be rejected",
                root
            );
        }
        // The system dir itself, not just a child.
        assert!(validate_custom_home_path("/etc").is_err());
    }

    #[test]
    fn test_validate_custom_home_path_rejects_missing_parent() {
        assert!(validate_custom_home_path("/nonexistent-xyz-123/deeper/home").is_err());
    }

    #[test]
    fn test_validate_custom_home_path_accepts_under_tmp() {
        // /tmp exists on every test host and is not a forbidden root.
        let dir = std::env::temp_dir();
        let p = dir.join("hv_home_test_leaf");
        let s = p.to_string_lossy().into_owned();
        let out = validate_custom_home_path(&s).expect("path under temp dir should validate");
        assert!(out.ends_with("hv_home_test_leaf"));
    }

    #[test]
    fn test_containing_partition_longest_prefix() {
        let parts = vec![
            crate::disk::PartitionInfo {
                device: "/dev/sda1".into(),
                mount_point: "/".into(),
                filesystem: "ext4".into(),
                size_bytes: 100,
                used_bytes: 10,
                available_bytes: 90,
                percent: 10,
                uuid: "a".into(),
            },
            crate::disk::PartitionInfo {
                device: "/dev/sdb1".into(),
                mount_point: "/mnt/pool".into(),
                filesystem: "xfs".into(),
                size_bytes: 200,
                used_bytes: 20,
                available_bytes: 180,
                percent: 10,
                uuid: "b".into(),
            },
        ];
        assert_eq!(
            containing_partition("/mnt/pool/users/x", &parts)
                .unwrap()
                .mount_point,
            "/mnt/pool"
        );
        assert_eq!(
            containing_partition("/home/x", &parts).unwrap().mount_point,
            "/"
        );
    }
}
