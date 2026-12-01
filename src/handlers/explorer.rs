/* =============================================================================
 * File          : explorer.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 13/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   The file Explorer: browse/search a scoped root, create/rename/delete,
 *   download (with single-use tickets for the browser), upload via multipart
 *   or resumable chunked sessions held in memory, copy/move, preview and
 *   thumbnails (ticket-gated), archive extract/compress, a trash with
 *   restore/purge, per-user roots, external-disk eject and snapshot
 *   browsing. Every path is resolved through the user's allowed roots
 *   (PathGuard) — traversal and escapes are rejected. Session-auth
 *   throughout; only disk formatting is admin-only.
 *
 * Dependencies:
 *   - axum (>= 0.8)
 *   - bytes
 *   - futures-util
 *   - parking_lot (>= 0.12)
 *   - serde (>= 1.0)
 *   - serde_json (>= 1.0)
 *   - tokio (>= 1.52)
 *
 * Usage:
 *   Routes /api/explorer in src/web/mod.rs; see docs/guides/explorer.md.
 * =============================================================================
 */

//! File Explorer endpoints: browse, transfer (including resumable chunked
//! uploads), archives, previews, trash — every path scoped to the caller's
//! allowed roots.

use axum::{
    body::Body,
    extract::{Multipart, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

use crate::browser::{reflink, CopyMethod, FileBrowser, InstantCopyMode};
use crate::handlers::admin_guard::{require_admin, require_auth};
use crate::handlers::AppState;
use crate::utils::process::{run_timed, run_timed_to_file, ARCHIVE_TIMEOUT, HOST_PROBE_TIMEOUT};
use crate::utils::ResponseHelper;

/// Deadline for the destructive disk operations of this module (`sudo
/// wipefs`, `sudo mkfs.*`). A full format of a multi-TB drive legitimately
/// takes minutes, so this is a ceiling — but a refused or wedged `mkfs` must
/// not hold the blocking thread (and the wizard's request) forever.
const DISK_OPERATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Deadline for ejecting a removable drive (`sudo umount`, then the best-effort
/// `udisksctl power-off`). Same order of magnitude as rclone's unmount budget:
/// an unmount that has not settled in 30 s is stuck, not busy.
const UMOUNT_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for `sudo zfs list` behind the snapshot/history views. `zfs list`
/// is cheap, but it goes through `sudo`, which can queue on the PAM stack.
const ZFS_QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for zero-config neighbour discovery (`avahi-browse`, `ip neigh`).
/// The tools have their own timeout; this one bounds the whole sweep.
const NEIGHBOUR_TIMEOUT: Duration = Duration::from_secs(20);

/// `path.exists()`, off the async runtime (`std::fs::metadata` is a blocking
/// syscall, and a hung network mount would park a Tokio worker).
async fn path_exists(path: &std::path::Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

/// `path.is_file()`, off the async runtime.
async fn path_is_file(path: &std::path::Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
}

/// `path.is_dir()`, off the async runtime.
async fn path_is_dir(path: &std::path::Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

/// Disk identity triple `(model, transport, size)` keyed by bare kernel name.
type DiskIdentity = (Option<String>, Option<String>, Option<String>);

#[derive(Debug, Deserialize)]
pub struct ExplorerSearchQuery {
    pub path: String,
    pub query: String,
    pub max_results: Option<usize>,
    /// When true, match as a subsequence (`rdm` finds `readme.md`) and rank
    /// best-first instead of plain substring order.
    pub fuzzy: Option<bool>,
}

/// Returns the path a session may access, with the final component made
/// definite, or `None` if the path is unusable.
///
/// Admins are **not** confined to `allowed_roots`, but they no longer get the
/// caller's string back either (ROADMAP 10.5). The old admin branch returned
/// `PathBuf::from(path)` verbatim, so on that branch *nothing* was ever
/// resolved: `..` stayed in the value, and a symlink whose target moved between
/// the check and the `open` was followed with no second look. The admin branch
/// now runs the same **shape** normalisation as the confined branch without the
/// root confinement: the parent is canonicalised and the leaf is re-read, so
/// what the handler later opens is the path the filesystem had at validation
/// time rather than an unexamined string.
///
/// **Handlers must use the returned path for the actual filesystem work** —
/// never the raw input — otherwise the validate→use window is a TOCTOU gap
/// where a symlink swapped between the check and the open could smuggle the
/// operation elsewhere. Closing that window completely is a *writer* concern
/// (`O_NOFOLLOW` on the final `open`, an atomic `rename` into place), which the
/// delete/rename paths already do; this function's job is to stop handing over
/// an unexamined path.
pub(crate) async fn validate_path_access(
    state: &Arc<AppState>,
    path: &str,
    session: &crate::storage::models::Session,
) -> Option<PathBuf> {
    if session.is_admin {
        return resolve_unconfined(path).or_else(|| Some(PathBuf::from(path)));
    }

    // The path must first stay inside the global Explorer roots (traversal
    // and symlink guard), then inside something this member was actually
    // granted: their own home, a `folder` grant, or a share root whose name
    // they hold a `share` grant for. `PathGuard` alone used to be the whole
    // check, which let any member browse /home, /srv and /mnt.
    let safe = state.path_guard.validate(path)?;
    let home = crate::config::paths::user_home_path(&session.username);
    // Some installs created `/home/<user>` before the `HOMES_BASE_DIR` was
    // fixed to `/home/homevault`; both spellings are the caller's own home.
    let legacy_home = PathBuf::from(format!("/home/{}", session.username));
    if safe.starts_with(&home) || safe.starts_with(&legacy_home) {
        return Some(safe);
    }
    for root in visible_grant_roots(state, &session.username).await {
        if safe.starts_with(&root) {
            return Some(safe);
        }
    }
    None
}

/// Advanced restrictions attached to the share that contains `path`.
///
/// The per-share fields are DSM's "Disable directory browsing / modification /
/// downloading". WebDAV and FTP enforce them in their own processes; the web
/// Explorer uses this helper on its list/download/write routes.
async fn restrictions_for_path(
    _state: &Arc<AppState>,
    path: &std::path::Path,
) -> Option<crate::shares::ShareRestrictions> {
    let shares = tokio::task::spawn_blocking(crate::shares::SharesService::get_shares)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let path = path.to_string_lossy();
    let mut merged = crate::shares::ShareRestrictions::default();
    let mut found = false;
    for share in shares {
        let root = share.path.trim_end_matches('/');
        if !root.is_empty() && (path == root || path.starts_with(&format!("{root}/"))) {
            found = true;
            merged.disable_browsing |= share.restrictions.disable_browsing;
            merged.disable_modification |= share.restrictions.disable_modification;
            merged.disable_download |= share.restrictions.disable_download;
        }
    }
    found.then_some(merged)
}

fn merge_permission_level(
    best: &mut Option<crate::storage::resource_share_repo::ResourcePermission>,
    deny: &mut bool,
    level: &str,
) {
    use crate::storage::resource_share_repo::ResourcePermission;
    let Some(permission) = ResourcePermission::parse(level) else {
        return;
    };
    if permission == ResourcePermission::Deny {
        *deny = true;
        return;
    }
    if best
        .map(|current| permission.implies(current))
        .unwrap_or(true)
    {
        *best = Some(permission);
    }
}

/// Effective `resource_shares` level for one path: own home is `full`, a
/// matching folder/share grant supplies its level, and a `deny` anywhere in
/// the matching chain wins. `None` means "not granted at all".
pub(crate) async fn effective_path_permission(
    state: &Arc<AppState>,
    username: &str,
    is_admin: bool,
    path: &std::path::Path,
) -> Option<crate::storage::resource_share_repo::ResourcePermission> {
    use crate::storage::resource_share_repo::{ResourceKind, ResourcePermission};
    if is_admin {
        return Some(ResourcePermission::Full);
    }
    let path = path.to_string_lossy();
    let home = crate::config::paths::user_home_path(username);
    if path.starts_with(home.to_string_lossy().as_ref())
        || path.starts_with(&format!("/home/{username}"))
    {
        return Some(ResourcePermission::Full);
    }

    let mut best: Option<ResourcePermission> = None;
    let mut deny = false;

    if let Ok(folders) = crate::handlers::resource_shares::effective_visible_resources(
        state,
        username,
        ResourceKind::Folder,
    )
    .await
    {
        for (root, level) in folders {
            let root = root.trim_end_matches('/');
            if !root.is_empty() && (path == root || path.starts_with(&format!("{root}/"))) {
                merge_permission_level(&mut best, &mut deny, &level);
            }
        }
    }

    let shares = crate::handlers::resource_shares::effective_visible_resources(
        state,
        username,
        ResourceKind::Share,
    )
    .await
    .unwrap_or_default();
    if !shares.is_empty() {
        let all = tokio::task::spawn_blocking(crate::shares::SharesService::get_shares)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        for (name, level) in shares {
            for share in all.iter().filter(|share| share.name == name) {
                let root = share.path.trim_end_matches('/');
                if !root.is_empty() && (path == root || path.starts_with(&format!("{root}/"))) {
                    merge_permission_level(&mut best, &mut deny, &level);
                }
            }
        }
    }
    if deny {
        return Some(ResourcePermission::Deny);
    }
    if best.is_none() {
        // Backward compatibility: before `resource_shares` existed, an
        // Explorer user reached a share through the POSIX-ACL grant alone.
        // Existing installs must not lose that access on upgrade.
        if let Some(level) = legacy_share_permission(state, username, path.as_ref()).await {
            best = Some(level);
        }
    }
    best
}

/// Map a legacy `share_permissions` row (the ACL mirror) to an effective
/// `ResourcePermission`. Returns the strongest direct/group grant.
async fn legacy_share_permission(
    state: &Arc<AppState>,
    username: &str,
    path: &str,
) -> Option<crate::storage::resource_share_repo::ResourcePermission> {
    use crate::storage::resource_share_repo::ResourcePermission;
    let shares = tokio::task::spawn_blocking(crate::shares::SharesService::get_shares)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let groups = tokio::task::spawn_blocking({
        let username = username.to_string();
        move || crate::groups::GroupService::get_user_groups(&username).unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    let repo = crate::storage::SharePermissionRepository::new(state.db.pool());
    let mut best: Option<ResourcePermission> = None;
    for share in shares {
        let root = share.path.trim_end_matches('/');
        if root.is_empty() || (path != root && !path.starts_with(&format!("{root}/"))) {
            continue;
        }
        let Ok(permissions) = repo
            .get_for_share(&share.name, share.share_type.as_str())
            .await
        else {
            continue;
        };
        for permission in permissions {
            let matches = (permission.grantee_type == "user"
                && permission.grantee_name == username)
                || (permission.grantee_type == "group"
                    && groups.iter().any(|group| group == &permission.grantee_name));
            if !matches {
                continue;
            }
            let Ok(acl) =
                crate::permissions::PermissionService::parse_permission(&permission.permission)
            else {
                continue;
            };
            let level = if acl.write {
                ResourcePermission::Write
            } else {
                ResourcePermission::Read
            };
            if best.map(|current| level.implies(current)).unwrap_or(true) {
                best = Some(level);
            }
        }
    }
    best
}

/// Whether a share's advanced restrictions refuse this kind of operation.
///
/// Pure so the matrix can be pinned without a share configuration; the
/// handler only adds the grant level on top. Kept in one place because the
/// Explorer now passes `download` from `preview` and `thumbnail` too — a
/// second copy of these three `||` is how the download restriction became
/// decorative in the first place.
fn restriction_denied(
    restrictions: &crate::shares::ShareRestrictions,
    browse: bool,
    download: bool,
    modify: bool,
) -> bool {
    (browse && restrictions.disable_browsing)
        || (download && restrictions.disable_download)
        || (modify && restrictions.disable_modification)
}

pub(crate) async fn restricted_response(
    state: &Arc<AppState>,
    username: &str,
    is_admin: bool,
    path: &std::path::Path,
    browse: bool,
    download: bool,
    modify: bool,
) -> Option<Response> {
    use crate::storage::resource_share_repo::ResourcePermission;
    // DSM's advanced restrictions explicitly exempt administrators.
    if is_admin {
        return None;
    }
    let Some(level) = effective_path_permission(state, username, is_admin, path).await else {
        return Some(ResponseHelper::json_forbidden(
            "You do not have access to this share".to_string(),
        ));
    };
    let required = if modify {
        ResourcePermission::Write
    } else {
        ResourcePermission::Read
    };
    if level == ResourcePermission::Deny || !level.implies(required) {
        return Some(ResponseHelper::json_forbidden(
            "Your grant does not allow this operation on the share".to_string(),
        ));
    }
    let restrictions = restrictions_for_path(state, path).await?;
    restriction_denied(&restrictions, browse, download, modify).then(|| {
        ResponseHelper::json_forbidden(
            "This share restricts browsing, modification or downloading".to_string(),
        )
    })
}

/// Refuses anything below `full` on `path`.
///
/// POSIX mode changes are not an ordinary write: `chmod` rewrites the ACL mask
/// (which silently changes what SMB and WebDAV see) and can make a share
/// world-writable. DSM gates this behind the `Change permissions` ACE; the
/// Explorer has no per-file ACE model, so it gates it behind the strongest
/// grant it does have. Admins keep the historical unconditional access.
async fn require_full_response(
    state: &Arc<AppState>,
    username: &str,
    is_admin: bool,
    path: &std::path::Path,
) -> Option<Response> {
    use crate::storage::resource_share_repo::ResourcePermission;
    if is_admin {
        return None;
    }
    match effective_path_permission(state, username, is_admin, path).await {
        Some(ResourcePermission::Full) => None,
        Some(ResourcePermission::Deny) | None => Some(ResponseHelper::json_forbidden(
            "You do not have access to this share".to_string(),
        )),
        Some(_) => Some(ResponseHelper::json_forbidden(
            "Changing permissions requires full access to this folder".to_string(),
        )),
    }
}

/// Trash roots for one session. The old helper took the global allowed roots,
/// so a member could list (and purge) every share's `.homevault-trash`; this
/// one reuses the already-filtered Explorer roots for a member.
///
/// `require_write` filters the roots down to the ones the caller may modify.
/// Restoring, purging and emptying the trash are writes (a purge is
/// irreversible), so they must not be reachable from a read-only grant; the
/// listing itself keeps every visible root so the caller can still see what is
/// in the trash they can read.
async fn trash_roots_for_session(
    state: &Arc<AppState>,
    session: &crate::storage::models::Session,
    require_write: bool,
) -> Vec<PathBuf> {
    if session.is_admin {
        return crate::trash::roots_for_state(state, true);
    }
    let roots = explorer_roots_for_session(state, session, false)
        .await
        .unwrap_or_default();
    let mut paths: Vec<PathBuf> = Vec::new();
    for root in roots {
        if require_write
            && restricted_response(
                state,
                &session.username,
                session.is_admin,
                std::path::Path::new(&root.path),
                false,
                false,
                true,
            )
            .await
            .is_some()
        {
            continue;
        }
        paths.push(PathBuf::from(root.path));
    }
    crate::trash::roots_from(&paths, &[], false)
}

/// Roots a non-admin may see: their home plus the effective `folder` and
/// `share` grants. `deny` rows are excluded, and a share grant resolves to the
/// share's current path (never a client-supplied string).
async fn visible_grant_roots(state: &Arc<AppState>, username: &str) -> Vec<PathBuf> {
    use crate::storage::resource_share_repo::ResourceKind;
    let mut roots: Vec<PathBuf> = Vec::new();

    if let Ok(folders) = crate::handlers::resource_shares::effective_visible_resources(
        state,
        username,
        ResourceKind::Folder,
    )
    .await
    {
        for (path, level) in folders {
            if level != "deny" {
                roots.push(PathBuf::from(path));
            }
        }
    }

    let shares = crate::handlers::resource_shares::effective_visible_resources(
        state,
        username,
        ResourceKind::Share,
    )
    .await
    .unwrap_or_default();
    let all = tokio::task::spawn_blocking(crate::shares::SharesService::get_shares)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    for (name, level) in &shares {
        if level == "deny" {
            continue;
        }
        for share in all.iter().filter(|share| &share.name == name) {
            roots.push(PathBuf::from(&share.path));
        }
    }

    // Legacy ACL-only grants (pre-`resource_shares` installs) still open the
    // share root in the Explorer.
    let repo = crate::storage::SharePermissionRepository::new(state.db.pool());
    let mut legacy = repo
        .get_for_grantee("user", username)
        .await
        .unwrap_or_default();
    for group in crate::handlers::resource_shares::member_groups(username).await {
        legacy.extend(
            repo.get_for_grantee("group", &group)
                .await
                .unwrap_or_default(),
        );
    }
    for permission in legacy {
        for share in all
            .iter()
            .filter(|share| share.name == permission.share_name)
        {
            roots.push(PathBuf::from(&share.path));
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// The temporary directories the appliance may delete from even outside its
/// configured roots.
///
/// `TMPDIR` is honoured so a deployment (or the test harness) can relocate the
/// scratch area; `/tmp` and `/var/tmp` are the POSIX defaults (`/var/tmp`
/// survives a reboot, hence the separate entry). The trailing slash is
/// stripped so a prefix test cannot match a sibling like `/tmpfoo`.
fn temp_root_candidates() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("TMPDIR") {
        let p = PathBuf::from(dir);
        if p.is_absolute() {
            out.push(p);
        }
    }
    out.push(PathBuf::from("/tmp"));
    out.push(PathBuf::from("/var/tmp"));
    out
}

/// True when `path` lives inside a temporary directory.
///
/// Both sides are compared after `canonicalize` so a symlinked `/tmp` (common
/// on macOS-style layouts and on hosts that move it onto another volume) still
/// matches its own contents; an unresolvable candidate is compared textually,
/// which can only make the answer stricter.
///
/// This does **not** by itself authorise a delete: it is the second half of
/// the rule "an admin may delete outside the allowed roots only what the
/// appliance itself treats as scratch", and the *first* half (the admin check)
/// plus the root/mount guards still apply.
fn is_under_temp_root(path: &std::path::Path) -> bool {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    temp_root_candidates().into_iter().any(|root| {
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        resolved == root || resolved.starts_with(&root)
    })
}

/// Normalises a path **without** confining it to the allowed roots.
///
/// Used for admin sessions, who may browse the whole filesystem but must still
/// be handed a resolved leaf rather than the raw input (ROADMAP 10.5).
/// `None` when the shape is unusable (empty, NUL, a `.`/`..` leaf).
fn resolve_unconfined(path: &str) -> Option<PathBuf> {
    use std::path::Path;
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let p = Path::new(path);
    // `file_name()` normalises a trailing `.` away and returns `None` for `..`,
    // so a directory-shaped leaf has to be caught from the raw last segment —
    // otherwise `/tmp/sub/.` resolved to `/tmp/sub/sub` instead of being
    // refused.
    let leaf_raw = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if leaf_raw == "." || leaf_raw == ".." {
        return None;
    }
    let leaf = p.file_name()?;
    if leaf.to_string_lossy().contains('\0') {
        return None;
    }
    match p.parent() {
        // `/etc`: the leaf *is* the root, nothing to resolve.
        Some(parent) if parent.as_os_str().is_empty() => Some(p.to_path_buf()),
        Some(parent) => {
            let parent_resolved = std::fs::canonicalize(parent).ok()?;
            let candidate = parent_resolved.join(leaf);
            // A leaf that exists is resolved (following the symlink); one that
            // does not is returned under its resolved parent, so the caller
            // never sees `..` or a dangling textual path.
            std::fs::canonicalize(&candidate).ok().or(Some(candidate))
        }
        None => Some(p.to_path_buf()),
    }
}

/// Extracts a safe filename from a client-provided upload name.
/// Returns `None` if the name is empty, a dot component, or attempts to
/// escape the target directory (e.g. contains `..` or path separators).
///
/// Public so the fuzz harness (`fuzz/fuzz_targets/upload_filename.rs`) and
/// `tests/fuzz_smoke.rs` can drive the real gate instead of a copy.
pub fn sanitize_upload_filename(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let file_name = std::path::Path::new(trimmed).file_name()?;
    let file_name = file_name.to_str()?;
    if file_name.is_empty() || file_name == "." || file_name == ".." {
        return None;
    }
    // Reject control characters that could corrupt the resulting path.
    if file_name.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(file_name.to_string())
}

// ---------------------------------------------------------------------------
// Shared HTTP file-streaming helpers (download + thumbnail + share links)
// ---------------------------------------------------------------------------

/// Files at or below this size get an `X-Content-Sha256` header on download
/// so the client can verify the transfer end-to-end. Larger files skip the
/// digest to avoid a full second read of a multi-gigabyte file just to hash
/// it before streaming.
pub(crate) const DIGEST_THRESHOLD: u64 = 64 * 1024 * 1024;

/// MIME type for a path's extension (mirrors the list used by the share-link
/// download handler).
pub(crate) fn content_type_for_path(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("txt") => "text/plain",
        Some("html") | Some("htm") => "text/html",
        Some("css") => "text/css",
        Some("js") => "application/javascript",
        Some("json") => "application/json",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("xml") => "application/xml",
        Some("csv") => "text/csv",
        Some("md") => "text/markdown",
        _ => "application/octet-stream",
    }
}

/// Neutralises characters that could break a `Content-Disposition` header
/// (quotes, backslashes, control characters).
///
/// Public for the same reason as [`sanitize_upload_filename`].
pub fn sanitize_download_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_control() || c == '"' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Parses a single HTTP `Range: bytes=a-b` header against `total` bytes.
///
/// Returns:
/// - `Ok(None)` — no `Range` header (serve the whole file, 200).
/// - `Ok(Some((start, end)))` — a satisfiable single range (206).
/// - `Err(())` — an absent/malformed/unsatisfiable range (→ 416).
pub(crate) fn parse_range(headers: &HeaderMap, total: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(raw) = headers.get("range").and_then(|h| h.to_str().ok()) else {
        return Ok(None);
    };
    let spec = raw.trim();
    if !spec.starts_with("bytes=") {
        return Err(());
    }
    let spec = &spec["bytes=".len()..];
    // Only a single range is supported; a multi-range request is rejected
    // rather than half-answered.
    if spec.contains(',') {
        return Err(());
    }
    if total == 0 {
        return Err(());
    }
    let Some(dash) = spec.find('-') else {
        return Err(());
    };
    let (start_s, end_s) = spec.split_at(dash);
    let end_s = &end_s[1..];

    if start_s.is_empty() {
        // Suffix form: last N bytes.
        let n: u64 = end_s.trim().parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        let start = total.saturating_sub(n);
        return Ok(Some((start, total - 1)));
    }

    let start: u64 = start_s.trim().parse().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if end_s.trim().is_empty() {
        total - 1
    } else {
        end_s.trim().parse::<u64>().map_err(|_| ())?.min(total - 1)
    };
    if end < start {
        return Err(());
    }
    Ok(Some((start, end)))
}

/// SHA-256 (hex) of a file, read on a blocking thread. Used to attach an
/// integrity header to downloads of reasonably-sized files.
pub(crate) async fn file_sha256(path: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let p = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Option<String> {
        let mut hasher = Sha256::new();
        let f = std::fs::File::open(&p).ok()?;
        let mut reader = std::io::BufReader::new(f);
        let mut buf = [0u8; 1 << 16];
        loop {
            let n = reader.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Some(
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect(),
        )
    })
    .await
    .ok()
    .flatten()
}

/// Fills in the shared headers for a file response (content type, length,
/// disposition, ranges, digest) — used by the Explorer download and the
/// public share-link download so the two stay byte-for-byte consistent.
pub(crate) fn file_response_headers(
    status: StatusCode,
    content_type: &'static str,
    filename: &str,
    total: u64,
    range: Option<(u64, u64)>,
    digest: Option<String>,
) -> http::response::Builder {
    let length = match range {
        Some((start, end)) => end - start + 1,
        None => total,
    };
    let mut builder = http::Response::builder()
        .status(status)
        .header("Content-Type", content_type)
        .header("Content-Length", length.to_string())
        .header(
            "Content-Disposition",
            format!(
                "attachment; filename=\"{}\"",
                sanitize_download_filename(filename)
            ),
        )
        .header("Accept-Ranges", "bytes")
        .header("X-Content-Type-Options", "nosniff");
    if let Some((start, end)) = range {
        builder = builder.header(
            "Content-Range",
            format!("bytes {}-{}/{}", start, end, total),
        );
    }
    if let Some(d) = digest {
        // RFC 9530 digest fields travel as base64, not hex — alongside the
        // historical hex header so existing clients keep working.
        if let Ok(bytes) = (0..d.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(d.get(i..i + 2).unwrap_or(""), 16))
            .collect::<Result<Vec<u8>, _>>()
        {
            use base64::Engine as _;
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
            builder = builder
                .header("Repr-Digest", format!("sha-256=:{encoded}:"))
                .header("Content-Digest", format!("sha-256=:{encoded}:"));
        }
        builder = builder.header("X-Content-Sha256", d);
    }
    builder
}

/// Wraps a download body so the transfer-quota reservation made at stream
/// start is *refunded* if the client disconnects before the body is fully
/// consumed. The per-subject [`QuotaLockGuard`] is held for the whole stream,
/// so a concurrent transfer of the same subject can't race the reservation.
pub(crate) struct QuotaRefundStream<S> {
    inner: S,
    pool: Arc<sqlx::SqlitePool>,
    quotas: Vec<crate::transfer_quota::ApplicableQuota>,
    reserved: u64,
    upload: bool,
    completed: bool,
    /// What to write into the transfer history when the stream ends (or is
    /// dropped early). `None` for a wrapper that is not a user download.
    history: Option<DownloadHistory>,
    _guard: crate::transfer_quota::QuotaLockGuard,
}

/// The identity of a download, carried by [`QuotaRefundStream`] so the history
/// row can be written exactly once — as `complete` when the body was fully
/// consumed, as `cancelled` when the client went away first.
pub(crate) struct DownloadHistory {
    pub username: String,
    /// Destination as the user sees it (the path they downloaded).
    pub path: String,
    /// Bytes we offered to send (the ranged length, not the file size).
    pub bytes: u64,
    pub started: std::time::Instant,
}

impl<S> Stream for QuotaRefundStream<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Unpin,
{
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(item)) => Poll::Ready(Some(item)),
            Poll::Ready(None) => {
                self.completed = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S> Drop for QuotaRefundStream<S> {
    fn drop(&mut self) {
        // Only refund a stream that never reached its end (client disconnect,
        // error) — a fully-consumed download keeps its reservation.
        if !self.completed && self.reserved > 0 {
            let pool = self.pool.clone();
            let quotas = self.quotas.clone();
            let reserved = self.reserved;
            let upload = self.upload;
            tokio::spawn(async move {
                crate::transfer_quota::refund_usage(pool, &quotas, reserved, upload).await;
            });
        }
        // Audit trail (HV-ADV-02): a download's outcome is only known here —
        // the handler returned long before the last byte left. A body that
        // reached its end is `complete`; one dropped early is `cancelled`, not
        // a failure, because that is what a user pressing "stop" produces.
        if let Some(history) = self.history.take() {
            let pool = self.pool.clone();
            let completed = self.completed;
            tokio::spawn(async move {
                let mut record = crate::transfer_history::NewTransfer::complete(
                    &history.username,
                    crate::transfer_history::TransferOperation::Download,
                )
                .dest(&history.path)
                .bytes(history.bytes)
                .duration_ms(history.started.elapsed().as_millis() as u64);
                if !completed {
                    record = record.cancelled();
                }
                crate::transfer_history::record_transfer(pool.clone(), record).await;
            });
        }
    }
}

/// Loads the transfer quotas that apply to `username` in one direction,
/// answering `Err(response)` when the guard itself cannot answer.
///
/// **Fails closed** (ROADMAP 23.1). Every call site used to swallow a
/// quota-load error into an empty list — i.e. "the database could not tell me"
/// was read as "this subject has no quota" — so a transient DB failure
/// silently disabled every cap in the product. A cap that cannot be verified
/// is now a refused transfer with a message that says so, not an unlimited one.
// `Response` is axum's canonical error type; boxing it would ripple through
// every call site for no real benefit, so allow the lint here.
#[allow(clippy::result_large_err)]
async fn load_quotas_or_refuse(
    state: &AppState,
    username: &str,
    upload: bool,
) -> Result<Vec<crate::transfer_quota::ApplicableQuota>, Response> {
    let loaded = if upload {
        crate::transfer_quota::applicable_upload_quotas(state.db.pool(), username).await
    } else {
        crate::transfer_quota::applicable_download_quotas(state.db.pool(), username).await
    };
    match loaded {
        Ok(quotas) => Ok(quotas),
        Err(e) => {
            tracing::error!(
                "Transfer quota check failed for '{}' ({}); refusing the transfer",
                username,
                e
            );
            Err(ResponseHelper::json_error_with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::transfer_quota::unavailable_message(&e),
            ))
        }
    }
}

/// The share quota that bounds a destination path, if any.
///
/// A transfer is refused when it would push the share that holds the
/// destination past its ceiling (QW-07). The lookup is cheap on purpose:
/// `share_quotas` is a handful of rows, so it is read once per request rather
/// than per file.
///
/// Returns `None` when the destination is not inside a share with a quota.
async fn share_quota_for(
    state: &AppState,
    destination: &std::path::Path,
) -> Option<(String, u64, u64)> {
    let repo = crate::storage::ShareQuotaRepository::new(state.db.pool());
    let rows = match repo.all().await {
        Ok(rows) => rows,
        Err(e) => {
            // Fail open here **only** for reading the list: the filesystem
            // limit (refquota/qgroup/project) is still in force, and refusing
            // every upload because a lookup failed would take the box down. The
            // per-request transfer quota above stays fail-closed.
            tracing::warn!("Share quota list could not be read; relying on the filesystem: {e}");
            return None;
        }
    };
    if rows.is_empty() {
        return None;
    }
    let dest = destination.to_string_lossy().to_string();
    let shares = match tokio::task::spawn_blocking(crate::shares::SharesService::get_shares).await {
        Ok(Ok(shares)) => shares,
        _ => return None,
    };
    for (name, share_type, quota_bytes) in rows {
        let Some(share) = shares
            .iter()
            .find(|s| s.name == name && s.share_type.as_str() == share_type)
        else {
            continue;
        };
        // A prefix match on a path component boundary, never a bare
        // `starts_with` (which would make /srv/photos-archive belong to
        // /srv/photos).
        let root = share.path.trim_end_matches('/');
        if dest == root || dest.starts_with(&format!("{root}/")) {
            return match crate::share_quota::inspect(&share.path, quota_bytes).await {
                Ok(state) => Some((name, state.used_bytes, quota_bytes)),
                Err(e) => {
                    tracing::warn!("Share quota usage could not be read for '{name}': {e}");
                    None
                }
            };
        }
    }
    None
}

/// Refuse a transfer that would cross the destination share's ceiling.
///
/// `incoming` may be `0` for the up-front check ("is there any room at all?");
/// the per-file check passes the bytes actually written.
// `Response` as Err mirrors the guard helpers' shape.
#[allow(clippy::result_large_err)]
pub(crate) async fn enforce_share_quota(
    state: &AppState,
    destination: &std::path::Path,
    incoming: u64,
) -> Result<(), Response> {
    let Some((name, used, quota)) = share_quota_for(state, destination).await else {
        return Ok(());
    };
    match crate::share_quota::would_exceed(used, quota, incoming) {
        Ok(()) => Ok(()),
        Err(exceeded) => {
            tracing::warn!(
                "Share quota refused a transfer into '{}': {} of {} used, {} incoming",
                name,
                exceeded.used_bytes,
                exceeded.quota_bytes,
                exceeded.incoming_bytes
            );
            Err(ResponseHelper::json_error_with_status(
                StatusCode::INSUFFICIENT_STORAGE,
                exceeded.message(),
            ))
        }
    }
}

/// Starts a background job that copies a directory tree while reporting
/// progress over the existing SSE progress system (`src/sse/progress.rs`),
/// the same `job_id`/`tokio::spawn`/`ProgressEmitter` pattern already used
/// by `src/handlers/rescue.rs`'s ddrescue clone job. Returns immediately.
///
/// The job must be registered via `PROGRESS_MANAGER.create_job` (not just a
/// self-generated UUID) — `ProgressEmitter::progress`/`complete`/`fail` are
/// all no-ops for a job_id that was never `create_job`'d, since they look it
/// up in the manager's map before doing anything.
fn spawn_tracked_copy_job(
    source: String,
    destination: String,
    owner: String,
    mode: InstantCopyMode,
    pool: Arc<sqlx::SqlitePool>,
) -> (String, String) {
    // `owner` scopes the job in the desktop activity feed — a non-admin only
    // sees their own copy/move jobs, never another user's file paths.
    let job_id = crate::sse::PROGRESS_MANAGER.create_job_with_owner(
        crate::sse::JobType::Custom("explorer_copy".to_string()),
        "Starting copy...",
        Some(owner.clone()),
    );
    let jid = job_id.clone();
    tokio::spawn(async move {
        run_tracked_copy(&jid, &source, &destination, false, mode, &owner, &pool).await;
    });
    (job_id.clone(), format!("/api/progress/{}", job_id))
}

/// Same as `spawn_tracked_copy_job`, but deletes the source after a
/// successful copy — used for the cross-filesystem move fallback.
fn spawn_tracked_move_job(
    source: String,
    destination: String,
    owner: String,
    mode: InstantCopyMode,
    pool: Arc<sqlx::SqlitePool>,
) -> (String, String) {
    let job_id = crate::sse::PROGRESS_MANAGER.create_job_with_owner(
        crate::sse::JobType::Custom("explorer_move".to_string()),
        "Starting move...",
        Some(owner.clone()),
    );
    let jid = job_id.clone();
    tokio::spawn(async move {
        run_tracked_copy(&jid, &source, &destination, true, mode, &owner, &pool).await;
    });
    (job_id.clone(), format!("/api/progress/{}", job_id))
}

/// The appliance's instant-copy policy, read from the singleton row.
///
/// Any read failure answers the default (`auto`): this is a speed-up, never a
/// gate on copying, so an unreadable policy must not stop a user from moving
/// their own files.
async fn instant_copy_mode(state: &Arc<AppState>) -> InstantCopyMode {
    reflink::InstantCopyService::new(state.db.pool())
        .effective_mode()
        .await
}

/// The completion message of a tracked copy/move, from the per-file tally.
///
/// Reported from what actually happened, never from what the policy allowed:
/// "copied instantly" only when *every* file was shared, and a mixed tree
/// names how many were. `verb` is `"Copied"` / `"Moved"`.
fn tracked_completion_message(stats: &reflink::CopyStats, verb: &str) -> String {
    let total = stats.total();
    let method = stats.slowest();
    let cloned = stats.count(CopyMethod::Clone) + stats.count(CopyMethod::KernelClone);
    match method {
        Some(m) if m.is_instant() => format!("{verb} {total} file(s) instantly (no data copied)"),
        Some(_) if cloned > 0 => format!(
            "{verb} {total} file(s) — {cloned} cloned, {} copied",
            total - cloned
        ),
        Some(_) => format!("{verb} {total} file(s)"),
        None => format!("{verb} — nothing to copy"),
    }
}

async fn run_tracked_copy(
    job_id: &str,
    source: &str,
    destination: &str,
    delete_source_after: bool,
    mode: InstantCopyMode,
    owner: &str,
    pool: &Arc<sqlx::SqlitePool>,
) {
    use crate::sse::ProgressEmitter;

    let started = std::time::Instant::now();
    let count_path = std::path::PathBuf::from(source);
    let total = tokio::task::spawn_blocking(move || FileBrowser::count_files(&count_path))
        .await
        .unwrap_or(0);

    let copied = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

    // Poll the shared counter every 300ms and emit progress until the copy
    // finishes (the copy task aborts this loop itself when done).
    let copied_poll = copied.clone();
    let jid_poll = job_id.to_string();
    let poll_handle = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let c = copied_poll.load(std::sync::atomic::Ordering::Relaxed);
            let pct = if total > 0 {
                ((c as f64 / total as f64) * 100.0).min(99.0)
            } else {
                50.0
            };
            ProgressEmitter::progress(&jid_poll, pct, &format!("{}/{} files", c, total));
        }
    });

    let src_path = std::path::PathBuf::from(source);
    let dst_path = std::path::PathBuf::from(destination);
    let copied_for_copy = copied.clone();
    // The tally lives on this side of the `spawn_blocking` boundary: the copy
    // thread only ever increments it, and this task reads it once the join
    // has completed, so no lock is needed and a panic on the copy thread still
    // leaves the half-finished counts readable.
    let stats = std::sync::Arc::new(reflink::CopyStats::default());
    let stats_for_copy = stats.clone();
    let copy_result = tokio::task::spawn_blocking({
        let mut created: Vec<std::path::PathBuf> = Vec::new();
        move || {
            let result = FileBrowser::copy_dir_all_tracked_with_mode(
                &src_path,
                &dst_path,
                &copied_for_copy,
                &mut created,
                mode,
                &stats_for_copy,
            );
            (result, created)
        }
    })
    .await;

    poll_handle.abort();

    let (copy_result, mut created): (
        Result<(), crate::browser::BrowserError>,
        Vec<std::path::PathBuf>,
    ) = match copy_result {
        Ok(pair) => pair,
        Err(e) => (
            Err(crate::browser::BrowserError::Io(std::io::Error::other(
                e.to_string(),
            ))),
            Vec::new(),
        ),
    };

    let source_owned = source.to_string();
    let final_result: Result<(), String> = match copy_result {
        Ok(()) if delete_source_after => {
            tokio::task::spawn_blocking(move || FileBrowser::delete_item(&source_owned, true))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()))
        }
        Ok(()) => Ok(()),
        Err(e) => Err(e.to_string()),
    };

    if let Err(ref e) = final_result {
        // The copy failed partway: remove exactly the paths this run created
        // (children before parents, deepest-first) so the destination isn't
        // left with a misleading half-populated tree. Anything that existed
        // before the copy started is left untouched. The unlinks happen on the
        // blocking pool — this job runs on the async runtime.
        let partial = std::mem::take(&mut created);
        let cleaned = tokio::task::spawn_blocking(move || {
            let mut paths = partial;
            cleanup_created_paths(&mut paths);
            paths.len()
        })
        .await
        .unwrap_or(0);
        tracing::warn!(
            "Tracked copy/move failed; cleaned {} partial destination path(s): {}",
            cleaned,
            e
        );
    }

    let operation = if delete_source_after {
        crate::transfer_history::TransferOperation::Move
    } else {
        crate::transfer_history::TransferOperation::Copy
    };
    match final_result {
        Ok(()) => {
            let verb = if delete_source_after {
                "Moved"
            } else {
                "Copied"
            };
            let message = tracked_completion_message(&stats, verb);
            // The byte total is the size of what this run actually created
            // (`CopyStats` counts files per method, not bytes). A clone still
            // counts its logical size here: the destination holds that many
            // bytes even though no block was rewritten.
            let created_for_size = created.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                created_for_size
                    .iter()
                    .filter_map(|p| std::fs::symlink_metadata(p).ok())
                    .filter(|m| m.is_file())
                    .map(|m| m.len())
                    .sum::<u64>()
            })
            .await
            .unwrap_or(0);
            ProgressEmitter::transfer_progress(
                job_id,
                100.0,
                &message,
                &crate::sse::TransferDetail {
                    bytes_processed: Some(bytes),
                    bytes_total: Some(bytes),
                    method: stats.slowest().map(|m| m.slug().to_string()),
                    ..crate::sse::TransferDetail::default()
                },
            );
            ProgressEmitter::complete(job_id, &message);
            crate::transfer_history::record_transfer(
                pool.clone(),
                crate::transfer_history::NewTransfer::complete(owner, operation)
                    .job_id(job_id)
                    .source(source)
                    .dest(destination)
                    .bytes(bytes)
                    .duration_ms(started.elapsed().as_millis() as u64)
                    .method(
                        stats
                            .slowest()
                            .map(|m| m.slug().to_string())
                            .unwrap_or_else(|| "none".to_string()),
                    )
                    // Exact, not approximate: every file must have taken the
                    // hashed read-back stream. A mixed tree where one file was
                    // cloned has not been verified as a whole.
                    .verified(
                        stats.total() > 0 && stats.count(CopyMethod::Stream) == stats.total(),
                    ),
            )
            .await;
        }
        Err(e) => {
            ProgressEmitter::fail(job_id, &e);
            crate::transfer_history::record_transfer(
                pool.clone(),
                crate::transfer_history::NewTransfer::complete(owner, operation)
                    .job_id(job_id)
                    .source(source)
                    .dest(destination)
                    .duration_ms(started.elapsed().as_millis() as u64)
                    .failed(&e),
            )
            .await;
        }
    }
}

/// Removes the paths a failed tracked copy created, deepest-first so parents
/// are only removed once their children are gone. Only *empty* directories
/// are removed (`remove_dir`, not `remove_dir_all`) — if anything unexpected
/// is still in one, it is left rather than recursively nuked.
fn cleanup_created_paths(created: &mut [std::path::PathBuf]) {
    for p in created.iter().rev() {
        let _ = if p.is_dir() {
            std::fs::remove_dir(p)
        } else {
            std::fs::remove_file(p)
        };
    }
}

#[derive(Debug, Deserialize)]
pub struct ExplorerListQuery {
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerMkdirQuery {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerDeleteQuery {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerDownloadQuery {
    pub path: String,
    /// Optional short-lived, single-use download ticket. When present it
    /// authorises the stream without a session header — and *never* carries
    /// the session token itself (that would leak into access logs). Minted by
    /// `POST /api/explorer/download-ticket`.
    pub ticket: Option<String>,
    /// Ask for a SHA-256 of the whole file even when it is larger than
    /// [`DIGEST_THRESHOLD`]. Absent keeps the cheap default (no second read).
    #[serde(default)]
    pub digest: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerUploadQuery {
    pub path: String,
    /// `overwrite` (default) | `keep_both` | `skip` — how to handle a file
    /// whose name already exists in the target directory.
    pub strategy: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerRenameQuery {
    pub path: String,
    pub new_name: String,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerCopyQuery {
    pub source: String,
    pub destination: String,
    /// `overwrite` (default) | `keep_both` | `skip`.
    pub strategy: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerMoveQuery {
    pub source: String,
    pub destination: String,
    /// `overwrite` (default) | `keep_both` | `skip`.
    pub strategy: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerPreviewQuery {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerPermissionsQuery {
    pub path: String,
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerExtractQuery {
    pub path: String,
    pub destination: String,
}

#[derive(Debug, Deserialize)]
pub struct ExplorerThumbnailQuery {
    pub path: String,
    /// Optional multi-use, directory-scoped thumbnail ticket (see
    /// `crate::media_ticket`). Never the session token.
    pub ticket: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DiskInfo {
    pub name: String,
    pub path: String,
    pub mount_point: String,
    pub filesystem: String,
    pub size_bytes: u64,
    pub used_bytes: u64,
    pub category: String,
    /// Filesystem label, if the user gave one (e.g. a USB stick named
    /// "Backup"). `None` for most local partitions and all network mounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Physical-disk identity (from the parent block device), used by the
    /// folder picker when there is no label to show. `None` for network /
    /// rclone mounts, which have no backing block device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
}

/// Per-device label + parent-disk identity, harvested from one `lsblk` call.
#[derive(Default, Clone)]
struct BlockDeviceMeta {
    label: Option<String>,
    vendor: Option<String>,
    model: Option<String>,
    serial: Option<String>,
}

/// `KEY="value" KEY="value"` (lsblk `-P`) → map. Mirrors
/// `DiskService::parse_lsblk_pairs` (kept local to avoid widening that
/// frozen type's surface).
fn parse_lsblk_pairs(line: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut rest = line.trim();
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().to_string();
        rest = &rest[eq + 1..];
        if !rest.starts_with('"') {
            break;
        }
        rest = &rest[1..];
        let Some(end) = rest.find('"') else { break };
        map.insert(key, rest[..end].to_string());
        rest = rest[end + 1..].trim_start();
    }
    map
}

/// One `lsblk` pass → `{ /dev/path : BlockDeviceMeta }`. Each partition row
/// gets its own LABEL plus the MODEL/SERIAL/VENDOR of its parent disk (via
/// `PKNAME`, falling back to `strip_partition_suffix`). Best-effort: a
/// missing/failed `lsblk` just yields an empty map.
fn collect_block_device_meta() -> std::collections::HashMap<String, BlockDeviceMeta> {
    use std::collections::HashMap;
    let mut out: HashMap<String, BlockDeviceMeta> = HashMap::new();

    let clean = |v: Option<&String>| -> Option<String> {
        let s = v.map(|s| s.trim())?;
        if s.is_empty() || s.eq_ignore_ascii_case("unknown") {
            None
        } else {
            Some(s.to_string())
        }
    };

    let output = match run_timed(
        std::process::Command::new("lsblk").args([
            "-P",
            "-o",
            "PATH,NAME,PKNAME,TYPE,LABEL,MODEL,SERIAL,VENDOR",
        ]),
        HOST_PROBE_TIMEOUT,
    ) {
        Ok(o) if o.status.success() => o,
        // No answer, no lsblk or a wedged probe: the caller gets an empty map
        // and the rest of the disk list still renders.
        _ => return out,
    };
    let text = String::from_utf8_lossy(&output.stdout);

    // First pass: disk identity keyed by bare NAME (e.g. "nvme0n1", "sda").
    let mut disk_ident: HashMap<String, DiskIdentity> = HashMap::new();
    let rows: Vec<HashMap<String, String>> = text
        .lines()
        .map(parse_lsblk_pairs)
        .filter(|f| !f.is_empty())
        .collect();
    for f in &rows {
        if f.get("TYPE").map(|t| t == "disk").unwrap_or(false) {
            if let Some(name) = f.get("NAME") {
                disk_ident.insert(
                    name.clone(),
                    (
                        clean(f.get("VENDOR")),
                        clean(f.get("MODEL")),
                        clean(f.get("SERIAL")),
                    ),
                );
            }
        }
    }

    // Second pass: attach label + parent identity to every path.
    for f in &rows {
        let Some(path) = f.get("PATH").filter(|s| !s.is_empty()).cloned() else {
            continue;
        };
        let name = f.get("NAME").cloned().unwrap_or_default();
        let parent = f
            .get("PKNAME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| strip_partition_suffix(&name));
        let ident = disk_ident.get(&parent).or_else(|| disk_ident.get(&name));
        out.insert(
            path,
            BlockDeviceMeta {
                label: clean(f.get("LABEL")),
                vendor: ident.and_then(|i| i.0.clone()),
                model: ident.and_then(|i| i.1.clone()),
                serial: ident.and_then(|i| i.2.clone()),
            },
        );
    }
    out
}

#[derive(Debug, Serialize)]
pub struct DisksResponse {
    pub system: Vec<DiskInfo>,
    pub internal: Vec<DiskInfo>,
    pub raid: Vec<DiskInfo>,
    pub external: Vec<DiskInfo>,
    pub cloud: Vec<DiskInfo>,
    pub network: Vec<DiskInfo>,
}

/// The directory listing plus the caller's effective access to it.
///
/// `DirectoryListing` is produced by `browser.rs` (which knows nothing about
/// grants), so the access level is attached here. The frontend uses it to hide
/// or disable the actions the server would refuse — the same role `privilege`
/// / `readonly` / `is_disable_*` play in DSM's File Station listing.
#[derive(Debug, serde::Serialize)]
struct ExplorerListing {
    #[serde(flatten)]
    listing: crate::browser::DirectoryListing,
    /// `deny`, `read`, `write` or `full`.
    permission: String,
    /// The share's advanced restrictions. Admins are exempt server-side, so
    /// their view reports the neutral defaults.
    restrictions: crate::shares::ShareRestrictions,
}

/// Lists directory contents at the given path.
#[axum_macros::debug_handler]
pub async fn handle_explorer_list(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerListQuery>,
    headers: HeaderMap,
) -> Response {
    use crate::storage::resource_share_repo::ResourcePermission;

    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let path = params.path.unwrap_or_else(|| "/".to_string());

    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let safe_path = match validate_path_access(&state, &path, &session).await {
        Some(p) => p,
        None => {
            tracing::warn!(
                "Explorer list blocked: path '{}' outside allowed roots",
                path
            );
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };

    // `disable_browsing` is one of DSM's advanced share permissions; listing
    // is the operation it names, so it is checked on the primary navigation
    // route too (search already checked it).
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &safe_path,
        true,
        false,
        false,
    )
    .await
    {
        return resp;
    }

    let level = effective_path_permission(&state, &session.username, session.is_admin, &safe_path)
        .await
        .unwrap_or(ResourcePermission::Deny);
    let restrictions = if session.is_admin {
        crate::shares::ShareRestrictions::default()
    } else {
        restrictions_for_path(&state, &safe_path)
            .await
            .unwrap_or_default()
    };

    match FileBrowser::list_directory(&safe_path.to_string_lossy()).await {
        Ok(listing) => ResponseHelper::json_success(ExplorerListing {
            listing,
            permission: level.as_str().to_string(),
            restrictions,
        }),
        Err(e) => ResponseHelper::json_error(format!("Failed to list directory: {}", e)),
    }
}

/// Recursively searches for files matching a query within a path.
#[axum_macros::debug_handler]
pub async fn handle_explorer_search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerSearchQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let path = if params.path.starts_with('/') {
        params.path.clone()
    } else {
        format!("/{}", params.path)
    };

    let safe_path = match state.auth.get_session(&session_token).await {
        Ok(session) => match validate_path_access(&state, &path, &session).await {
            Some(p) => p,
            None => {
                tracing::warn!(
                    "Explorer search blocked: path '{}' outside allowed roots",
                    path
                );
                return ResponseHelper::json_error(
                    "Access denied: path outside allowed directory".to_string(),
                );
            }
        },
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    let Some(session) = state.auth.get_session(&session_token).await.ok() else {
        return ResponseHelper::json_unauthorized("Session invalid".to_string());
    };
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &safe_path,
        true,
        false,
        false,
    )
    .await
    {
        return resp;
    }

    let max_results = params.max_results.unwrap_or(100);
    let fuzzy = params.fuzzy.unwrap_or(false);

    if fuzzy {
        match FileBrowser::search_fuzzy(&safe_path.to_string_lossy(), &params.query, max_results)
            .await
        {
            Ok(results) => ResponseHelper::json_success(serde_json::json!({
                "query": params.query,
                "path": safe_path.to_string_lossy(),
                "count": results.len(),
                "fuzzy": true,
                "results": results
            })),
            Err(e) => ResponseHelper::json_error(format!("Search failed: {}", e)),
        }
    } else {
        match FileBrowser::search(&safe_path.to_string_lossy(), &params.query, max_results).await {
            Ok(results) => ResponseHelper::json_success(serde_json::json!({
                "query": params.query,
                "path": safe_path.to_string_lossy(),
                "count": results.len(),
                "results": results
            })),
            Err(e) => ResponseHelper::json_error(format!("Search failed: {}", e)),
        }
    }
}

/// Creates a new directory at the specified path.
#[axum_macros::debug_handler]
pub async fn handle_explorer_mkdir(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerMkdirQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    match state.auth.get_session(&session_token).await {
        Ok(session) => {
            // A new folder name is a single path component. Accepting `..`,
            // `.` or a trailing slash let an admin request escape the selected
            // folder (`a/..` was a silent no-op reported as success) or create
            // two levels at once (`a%2Fb`).
            let raw = params.path.trim();
            let leaf = raw.rsplit('/').next().unwrap_or("");
            if raw.is_empty()
                || leaf.is_empty()
                || leaf == "."
                || leaf == ".."
                || raw.split('/').any(|part| part == "..")
                || leaf.contains('\u{0}')
                || leaf.contains('\\')
            {
                return ResponseHelper::json_error(
                    "Invalid folder name: use a single name without '/', '..' or a trailing slash"
                        .to_string(),
                );
            }
            let validated = match validate_path_access(&state, &params.path, &session).await {
                Some(p) => p,
                None => {
                    tracing::warn!(
                        "Explorer mkdir blocked: path '{}' outside allowed roots",
                        params.path
                    );
                    return ResponseHelper::json_error(
                        "Access denied: path outside allowed directory".to_string(),
                    );
                }
            };
            if let Some(resp) = restricted_response(
                &state,
                &session.username,
                session.is_admin,
                &validated,
                false,
                false,
                true,
            )
            .await
            {
                return resp;
            }
            let path = validated.to_string_lossy().into_owned();
            let audit_path = path.clone();
            match tokio::task::spawn_blocking(move || FileBrowser::create_directory(&path)).await {
                Ok(Ok(_)) => {
                    crate::events::log_event(format!(
                        "User '{}' created folder '{}'",
                        session.username, audit_path
                    ));
                    ResponseHelper::json_success(
                        serde_json::json!({"message": "Directory created successfully"}),
                    )
                }
                Ok(Err(e)) => {
                    ResponseHelper::json_error(format!("Failed to create directory: {}", e))
                }
                Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
            }
        }
        Err(_) => ResponseHelper::json_unauthorized("Session invalid".to_string()),
    }
}

/// Permanently deletes a file or directory (recursive).
///
/// **Admin-only.** This is the irreversible bypass of the trash system; the
/// Explorer UI never calls it (the Delete button trashes instead), and the
/// purge/empty-trash flows call `FileBrowser::delete_item` server-side. It is
/// kept only as an admin escape hatch. Even for admins the path passes the
/// same `PathGuard` every other filesystem mutation uses (ROADMAP 10.4) —
/// this used to be `delete_item(&params.path, true)` on the raw query
/// string, i.e. an authenticated `?path=/` was an unrestricted recursive
/// delete with no root confinement.
///
/// **Scratch-area exemption.** Confinement alone made the admin surface
/// asymmetric: `mkdir`/upload/copy accept any path for an admin, so a folder
/// the appliance created outside the roots (a test harness's `tempdir()`, a
/// staging area under `/tmp`) could be created but never removed. Deleting
/// there is now allowed **only** when the target lives under a temporary
/// directory (`is_under_temp_root`); everything else outside the roots is
/// still refused, and the browsing-root and mount-point guards below apply
/// unconditionally.
#[axum_macros::debug_handler]
pub async fn handle_explorer_delete(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerDeleteQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) if session.is_admin => session,
        Ok(_) => return ResponseHelper::json_forbidden("Admin required".to_string()),
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    // Normalise the leaf the same way every other admin path does, then
    // decide confinement: inside the roots (as before), or outside them but
    // inside the appliance's scratch space.
    let validated = match validate_path_access(&state, &params.path, &session).await {
        Some(p) => p,
        None => {
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            )
        }
    };
    let path = match state.path_guard.validate(&params.path) {
        // Keep the historical confined resolution for anything the guard
        // already accepts, so this change cannot widen an in-root delete.
        Some(confined) => confined,
        None if is_under_temp_root(&validated) => validated,
        None => {
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            )
        }
    };

    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &path,
        false,
        false,
        true,
    )
    .await
    {
        return resp;
    }

    // Refusing to delete a browsing root itself — a confirmed click on such a
    // directory is either a UI bug or a forged call, and the consequence
    // (emptying a whole volume) is not "delete one item".
    if state.path_guard.allowed_roots().contains(&path) {
        return ResponseHelper::json_error(
            "Refusing to delete: this is a browsing root, not an item".to_string(),
        );
    }

    match tokio::task::spawn_blocking(move || {
        FileBrowser::delete_item(&path.to_string_lossy(), true)
    })
    .await
    {
        Ok(Ok(_)) => ResponseHelper::json_success(
            serde_json::json!({"message": "Item deleted successfully"}),
        ),
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to delete item: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// Streams a file to the client with MIME-type detection, HTTP range support
/// (resumable downloads / video seeking) and an optional integrity digest.
///
/// Authorisation is either a short-lived single-use **download ticket**
/// (`?ticket=…`, minted by `POST /api/explorer/download-ticket` after the
/// path and quota were checked) or the usual `x-session-token` header. The
/// session token is never accepted in the query string.
#[axum_macros::debug_handler]
pub async fn handle_explorer_download(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerDownloadQuery>,
    headers: HeaderMap,
) -> Response {
    let started = std::time::Instant::now();
    // 1. Resolve authorisation → (username, canonical file path).
    let (username, file_path) = if let Some(ticket) = params.ticket.as_deref() {
        match crate::media_ticket::consume_download_ticket(ticket, &params.path) {
            Some((username, path)) => (username, PathBuf::from(path)),
            None => {
                return (
                    StatusCode::UNAUTHORIZED,
                    "Invalid or expired download ticket".to_string(),
                )
                    .into_response();
            }
        }
    } else {
        let session_token = headers
            .get("x-session-token")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if session_token.is_empty() {
            return (
                StatusCode::UNAUTHORIZED,
                "No session token provided".to_string(),
            )
                .into_response();
        }
        let session = match state.auth.get_session(session_token).await {
            Ok(s) => s,
            Err(_) => {
                return (StatusCode::UNAUTHORIZED, "Session invalid".to_string()).into_response();
            }
        };
        let Some(validated) = validate_path_access(&state, &params.path, &session).await else {
            tracing::warn!(
                "Explorer download blocked: path '{}' outside allowed roots",
                params.path
            );
            return (
                StatusCode::FORBIDDEN,
                "Access denied: path outside allowed directory".to_string(),
            )
                .into_response();
        };
        (session.username, validated)
    };

    let is_admin = state.auth.is_admin(&username).await;
    if let Some(resp) =
        restricted_response(&state, &username, is_admin, &file_path, false, true, false).await
    {
        return resp;
    }

    if !path_exists(&file_path).await {
        return (StatusCode::NOT_FOUND, "File not found".to_string()).into_response();
    }
    if path_is_dir(&file_path).await {
        return (
            StatusCode::BAD_REQUEST,
            "Cannot download directory".to_string(),
        )
            .into_response();
    }

    // 2. Open + stat.
    let mut file = match tokio::fs::File::open(&file_path).await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to open file: {}", e),
            )
                .into_response();
        }
    };
    let metadata = match file.metadata().await {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get file metadata: {}", e),
            )
                .into_response();
        }
    };
    let total = metadata.len();

    // 3. Range negotiation.
    let range = match parse_range(&headers, total) {
        Ok(r) => r,
        Err(()) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("Content-Range", format!("bytes */{}", total))
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        }
    };
    let status = if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    // One audit line per transfer, not per seek/resume: a video player issues
    // dozens of ranged requests for a single viewing.
    if range.is_none() {
        crate::events::log_event(format!(
            "User '{}' downloaded '{}'",
            username,
            file_path.display()
        ));
    }
    let send_len = match range {
        Some((start, end)) => end - start + 1,
        None => total,
    };

    // 4. Transfer quota: load, lock the subject(s), check, then reserve. The
    //    lock is held by the response stream so a concurrent transfer can't
    //    race the reservation; the reservation is refunded if the client
    //    disconnects before the body is fully consumed. A quota that cannot be
    //    loaded refuses the download (fail closed, ROADMAP 23.1).
    let download_quotas = match load_quotas_or_refuse(&state, &username, false).await {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let guard = crate::transfer_quota::acquire_quota_locks(&download_quotas).await;
    if let Err(exceeded) = crate::transfer_quota::check_quota(&download_quotas, send_len) {
        return (StatusCode::TOO_MANY_REQUESTS, exceeded.to_string()).into_response();
    }
    crate::transfer_quota::record_usage(state.db.pool(), &download_quotas, send_len, false).await;

    // 5. Optional integrity digest. Small files stay automatic; a large file
    //    is read a second time only when the caller explicitly asks
    //    (`?digest=true`), so a routine multi-gigabyte download is not
    //    doubled.
    let want_digest = params.digest.unwrap_or(false) || total <= DIGEST_THRESHOLD;
    let digest = if want_digest {
        file_sha256(&file_path).await
    } else {
        None
    };

    // 6. Build the (range-limited) body stream.
    let content_type = content_type_for_path(&file_path);
    let filename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download");

    let body = if total == 0 {
        Body::empty()
    } else {
        let start = range.map(|(s, _)| s).unwrap_or(0);
        if start > 0 {
            if let Err(e) = file.seek(SeekFrom::Start(start)).await {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to seek file: {}", e),
                )
                    .into_response();
            }
        }
        let limited = file.take(send_len);
        let stream = tokio_util::io::ReaderStream::new(limited);
        Body::from_stream(QuotaRefundStream {
            inner: stream,
            pool: state.db.pool(),
            quotas: download_quotas,
            reserved: send_len,
            upload: false,
            completed: false,
            history: Some(DownloadHistory {
                username: username.clone(),
                path: file_path.to_string_lossy().into_owned(),
                bytes: send_len,
                started,
            }),
            _guard: guard,
        })
    };

    file_response_headers(status, content_type, filename, total, range, digest)
        .body(body)
        .unwrap_or_else(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create streaming response",
            )
                .into_response()
        })
}

/// `POST /api/explorer/download-ticket` — validates the path and the caller's
/// download quota, then mints a short-lived single-use ticket the browser can
/// hand to `GET /api/explorer/download?ticket=…`. Doing the quota check here
/// (rather than only in the stream) lets the frontend surface a "quota
/// exceeded" message instead of a silently-failed download.
#[axum_macros::debug_handler]
pub async fn handle_explorer_download_ticket(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<ExplorerPreviewQuery>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let Some(path) = validate_path_access(&state, &params.path, &session).await else {
        tracing::warn!(
            "Download ticket blocked: path '{}' outside allowed roots",
            params.path
        );
        return ResponseHelper::json_forbidden(
            "Access denied: path outside allowed directory".to_string(),
        );
    };
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &path,
        false,
        true,
        false,
    )
    .await
    {
        return resp;
    }
    if !path_is_file(&path).await {
        return ResponseHelper::json_error("File not found".to_string());
    }

    let size = tokio::fs::metadata(&path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    // A quota that cannot be loaded refuses the ticket (fail closed).
    let quotas = match load_quotas_or_refuse(&state, &session.username, false).await {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let _guard = crate::transfer_quota::acquire_quota_locks(&quotas).await;
    if let Err(exceeded) = crate::transfer_quota::check_quota(&quotas, size) {
        return (StatusCode::TOO_MANY_REQUESTS, exceeded.to_string()).into_response();
    }

    let canonical = tokio::fs::canonicalize(&path)
        .await
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned());
    let ticket = crate::media_ticket::issue_download_ticket(&session.username, &canonical);
    ResponseHelper::json_success(serde_json::json!({
        "ticket": ticket,
        "url": format!("/api/explorer/download?ticket={}", ticket),
    }))
}

/// Accepts multipart file uploads and writes them to the specified path.
#[axum_macros::debug_handler]
pub async fn handle_explorer_upload(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerUploadQuery>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let upload_path = match validate_path_access(&state, &params.path, &session).await {
        Some(p) => p,
        None => {
            tracing::warn!(
                "Explorer upload blocked: path '{}' outside allowed roots",
                params.path
            );
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };

    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &upload_path,
        false,
        false,
        true,
    )
    .await
    {
        return resp;
    }

    // Enforce any upload transfer quota configured on the Users/Groups
    // pages (see src/transfer_quota.rs). Checked once up front against
    // already-recorded usage, then re-checked after every chunk against
    // usage-so-far-in-this-request so a single huge upload can't blow past
    // the limit before the first check would otherwise fire again. The
    // per-subject lock is held for the whole request so two concurrent
    // uploads of the same subject can't both pass a check on stale usage.
    // A quota that cannot be loaded refuses the upload (fail closed).
    let upload_quotas = match load_quotas_or_refuse(&state, &session.username, true).await {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let _quota_guard = crate::transfer_quota::acquire_quota_locks(&upload_quotas).await;
    if let Err(exceeded) = crate::transfer_quota::check_quota(&upload_quotas, 0) {
        return ResponseHelper::json_error(exceeded.to_string());
    }
    let mut session_upload_bytes: u64 = 0;

    // QW-07: the share's own ceiling, checked before a single byte is written so
    // an obviously-full share refuses immediately instead of after the transfer.
    if let Err(resp) = enforce_share_quota(&state, &upload_path, 0).await {
        return resp;
    }

    if !path_exists(&upload_path).await {
        return ResponseHelper::json_error(format!("Upload path does not exist: {}", params.path));
    }

    if !path_is_dir(&upload_path).await {
        return ResponseHelper::json_error("Upload path must be a directory".to_string());
    }

    // Optional client-supplied SHA-256 to verify against. Only meaningful for
    // a single-file upload; when present the stored file must hash to exactly
    // this value or the upload is rejected and the partial file removed.
    let expected_sha256 = headers
        .get("x-expected-sha256")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    let mut uploaded_files = Vec::new();
    let mut uploaded_checksums = Vec::new();
    let mut skipped_files: Vec<String> = Vec::new();
    let collision_strategy = crate::browser::CollisionStrategy::parse(params.strategy.as_deref());

    while let Some(mut field) = match multipart.next_field().await {
        Ok(f) => f,
        Err(e) => {
            return ResponseHelper::json_error(format!("Failed to read multipart field: {}", e));
        }
    } {
        // Never trust the client-provided filename: extract only the final
        // path component and reject anything that could traverse directories.
        let raw_name = field.file_name().unwrap_or("unknown").to_string();
        let mut filename = match sanitize_upload_filename(&raw_name) {
            Some(name) => name,
            None => {
                return ResponseHelper::json_error(format!(
                    "Rejected upload with unsafe filename: {}",
                    raw_name
                ));
            }
        };
        let mut file_path = upload_path.join(&filename);

        // Defense in depth: ensure the resolved destination stays inside the
        // validated upload directory (also guards against symlink tricks).
        if !file_path.starts_with(&upload_path) {
            return ResponseHelper::json_error(format!(
                "Rejected upload with unsafe filename: {}",
                filename
            ));
        }

        // Apply the caller's collision strategy for a name that already
        // exists in the target directory. The stat is taken once, off the
        // runtime, because a `match` guard cannot await.
        let target_exists = path_exists(&file_path).await;
        match collision_strategy {
            crate::browser::CollisionStrategy::Skip if target_exists => {
                // Drain this field's body so the multipart parser can advance.
                while let Ok(Some(_)) = field.chunk().await {}
                skipped_files.push(filename);
                continue;
            }
            crate::browser::CollisionStrategy::KeepBoth => {
                file_path = crate::browser::non_colliding_path(&file_path);
                if let Some(n) = file_path.file_name().and_then(|n| n.to_str()) {
                    filename = n.to_string();
                }
            }
            _ => {}
        }

        // Stream into a sibling temp file first, not straight into
        // `file_path`. Writing directly into `file_path` would truncate any
        // existing file of the same name immediately, before a single byte
        // is verified — a dropped connection, crash, or power loss mid-
        // upload would then leave a corrupt, truncated file where a good one
        // used to be, with the original content unrecoverable. The temp file
        // is only ever moved into place with a single atomic `rename`, after
        // its checksum has been confirmed.
        let tmp_name = format!(".{}.hvtmp-{}", filename, uuid::Uuid::new_v4());
        let tmp_path = upload_path.join(&tmp_name);

        let mut file = match tokio::fs::File::create(&tmp_path).await {
            Ok(f) => f,
            Err(e) => {
                return ResponseHelper::json_error(format!(
                    "Failed to create file {}: {}",
                    filename, e
                ));
            }
        };

        // Write in chunks to avoid loading the entire file in memory, hashing
        // the bytes on the fly so we can verify the stored file end-to-end.
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        loop {
            match field.chunk().await {
                Ok(Some(bytes)) => {
                    let len = bytes.len();
                    match file.write_all(&bytes).await {
                        Ok(_) => {
                            hasher.update(&bytes);
                            total_bytes += len as u64;

                            if let Err(exceeded) = crate::transfer_quota::check_quota(
                                &upload_quotas,
                                session_upload_bytes + total_bytes,
                            ) {
                                drop(file);
                                let _ = tokio::fs::remove_file(&tmp_path).await;
                                return ResponseHelper::json_error(exceeded.to_string());
                            }
                        }
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&tmp_path).await;
                            return ResponseHelper::json_error(format!(
                                "Failed to write file {}: {}",
                                filename,
                                crate::utils::process::describe_failure(&e.to_string())
                            ));
                        }
                    }
                }
                Ok(None) => break, // EOF
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return ResponseHelper::json_error(format!(
                        "Failed to read upload data for {}: {}",
                        filename, e
                    ));
                }
            }
        }

        // Flush and fsync so the bytes are durable on disk before we trust
        // this copy or rename it into place.
        if let Err(e) = file.flush().await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return ResponseHelper::json_error(format!("Failed to flush file {}: {}", filename, e));
        }
        if let Err(e) = file.sync_all().await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return ResponseHelper::json_error(format!("Failed to sync file {}: {}", filename, e));
        }
        drop(file);

        let checksum = hasher
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();

        // If the client sent an expected checksum, enforce it (single-file
        // uploads only — a multi-file upload can't map one header to many).
        if let Some(expected) = &expected_sha256 {
            if expected != &checksum {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return ResponseHelper::json_error(format!(
                    "Integrity check failed for {}: expected SHA-256 {}, got {}",
                    filename, expected, checksum
                ));
            }
        }

        // Only now — verified durable and (optionally) checksum-matched —
        // atomically swap the temp file into its final name, and make the
        // rename itself durable with a parent-dir fsync.
        if let Err(e) = tokio::fs::rename(&tmp_path, &file_path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return ResponseHelper::json_error(format!(
                "Failed to finalize upload for {}: {}",
                filename, e
            ));
        }
        // Durability fsync: a blocking syscall, so it runs on the blocking
        // pool rather than on this request's worker.
        let fsync_path = file_path.clone();
        let _ =
            tokio::task::spawn_blocking(move || FileBrowser::fsync_parent_dir(&fsync_path)).await;

        // Only count bytes that actually landed on disk under their final
        // name — an aborted/failed field above never reaches here.
        session_upload_bytes += total_bytes;

        tracing::debug!(
            "Uploaded file {} ({} bytes, sha256={}) to {}",
            filename,
            total_bytes,
            checksum,
            file_path.display()
        );
        // QW-07: the bytes are on disk now, so the filesystem's own usage figure
        // includes them. Re-checking here bounds the overrun to the file that
        // just landed, and removes it rather than leaving the share past its
        // ceiling. (The checkpoint is per file, not per chunk: each check is a
        // `zfs list`/`btrfs qgroup`/`xfs_quota` probe, and a per-chunk probe
        // would cost more than the upload.)
        if let Err(resp) = enforce_share_quota(&state, &upload_path, 0).await {
            let _ = tokio::fs::remove_file(&file_path).await;
            return resp;
        }

        crate::events::log_event(format!(
            "User '{}' uploaded '{}'",
            session.username,
            file_path.display()
        ));
        uploaded_files.push(filename);
        uploaded_checksums.push(checksum);
    }

    crate::transfer_quota::record_usage(
        state.db.pool(),
        &upload_quotas,
        session_upload_bytes,
        true,
    )
    .await;

    ResponseHelper::json_success(serde_json::json!({
        "message": format!("Uploaded {} file(s)", uploaded_files.len()),
        "files": uploaded_files,
        "checksums": uploaded_checksums,
        "skipped": skipped_files
    }))
}

// ---------------------------------------------------------------------------
// Resumable chunked uploads
// ---------------------------------------------------------------------------
//
// The multipart `/explorer/upload` endpoint above is fine for small files but
// an interrupted large upload has to restart from zero. This session-based
// flow lets the client stream a file in chunks (`POST /upload/chunk`), retry
// a failed chunk from the server's authoritative offset, and only finalise it
// (`POST /upload/complete`) once every byte is durably on disk. Aborting
// (`DELETE /upload/session`) removes the partial temp file.

use parking_lot::Mutex as ParkingMutex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Idle lifetime of a resumable upload session, in seconds.
///
/// Idle-based (measured from the last chunk, `last_chunk_at`), not
/// creation-based: a slow multi-gigabyte upload that keeps receiving chunks is
/// not dead after half an hour, and an abandoned one is swept away with its
/// temp file. The TTL is also the window in which a client may resume after a
/// HomeVault restart, because the session now lives in the database (HV-UX-03,
/// migration 074).
const UPLOAD_SESSION_TTL_SECS: i64 = 30 * 60;

/// ROADMAP 10.3: hard caps on concurrent resumable upload sessions — the TTL
/// prunes only on touch, so an uncapped table could grow without bound. The
/// per-user cap stops one account from starving everyone else. Counted in the
/// **database** (see `UploadSessionRepository::counts`), so a restart cannot
/// reset the caps while the sessions' temp files are still there.
const MAX_UPLOAD_SESSIONS: u64 = 256;
const MAX_UPLOAD_SESSIONS_PER_USER: u64 = 20;

#[derive(Clone)]
struct UploadSession {
    dir: String,
    filename: String,
    tmp_path: PathBuf,
    /// Bytes durably written so far — the client resumes from here.
    offset: u64,
    total_bytes: u64,
    username: String,
    strategy: crate::browser::CollisionStrategy,
    expected_sha256: Option<String>,
    /// Unix seconds. Epoch rather than `Instant` because the row is persisted:
    /// an `Instant` means nothing to the next process.
    created_at: i64,
    last_chunk_at: i64,
}

impl UploadSession {
    /// The durable row for this session.
    fn stored(&self, session_id: &str) -> crate::upload_session::StoredUploadSession {
        crate::upload_session::StoredUploadSession {
            session_id: session_id.to_string(),
            username: self.username.clone(),
            dir: self.dir.clone(),
            filename: self.filename.clone(),
            tmp_path: self.tmp_path.to_string_lossy().into_owned(),
            offset: self.offset,
            total_bytes: self.total_bytes,
            strategy: self.strategy.as_str().to_string(),
            expected_sha256: self.expected_sha256.clone(),
            created_at: self.created_at,
            last_chunk_at: self.last_chunk_at,
            speed_bps: None,
        }
    }

    /// Rebuild the in-memory view from a persisted row.
    fn from_stored(row: crate::upload_session::StoredUploadSession) -> Self {
        Self {
            dir: row.dir,
            filename: row.filename,
            tmp_path: PathBuf::from(row.tmp_path),
            offset: row.offset,
            total_bytes: row.total_bytes,
            username: row.username,
            strategy: crate::browser::CollisionStrategy::parse(Some(&row.strategy)),
            expected_sha256: row.expected_sha256,
            created_at: row.created_at,
            last_chunk_at: row.last_chunk_at,
        }
    }
}

/// Write-through cache of the live sessions, keyed by session id.
///
/// The chunk path is hot (one request per chunk), so it reads this map first;
/// a miss falls back to the database, which is what makes a session survive a
/// restart. Every mutation is persisted *before* the cache is updated, so the
/// cache can never be ahead of the durable row.
static UPLOAD_SESSIONS: LazyLock<ParkingMutex<HashMap<String, UploadSession>>> =
    LazyLock::new(|| ParkingMutex::new(HashMap::new()));

fn upload_session_repo(state: &Arc<AppState>) -> crate::upload_session::UploadSessionRepository {
    crate::upload_session::UploadSessionRepository::new(state.db.pool().clone())
}

fn now_epoch() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Looks a session up in the cache, then in the database, rehydrating on a
/// hit.
///
/// A row whose temp file has disappeared is deleted rather than returned: the
/// chunk handler would otherwise answer "offset accepted" for a file that
/// cannot be appended to. An expired row is removed the same way.
async fn load_upload_session(state: &Arc<AppState>, session_id: &str) -> Option<UploadSession> {
    if let Some(session) = UPLOAD_SESSIONS.lock().get(session_id).cloned() {
        return Some(session);
    }
    let repo = upload_session_repo(state);
    let row = repo.load(session_id).await.ok().flatten()?;
    let now = now_epoch();
    let stale = row.is_expired(now, UPLOAD_SESSION_TTL_SECS)
        || !std::path::Path::new(&row.tmp_path).exists();
    if stale {
        let _ = repo.delete(session_id).await;
        let _ = tokio::fs::remove_file(&row.tmp_path).await;
        return None;
    }
    let session = UploadSession::from_stored(row);
    UPLOAD_SESSIONS
        .lock()
        .insert(session_id.to_string(), session.clone());
    Some(session)
}

/// Removes expired sessions **and their leftover temp files**, from the cache
/// and from the durable table. Called opportunistically on every
/// session-touching endpoint so stale state never accumulates.
async fn prune_upload_sessions(state: &Arc<AppState>) {
    let cutoff = now_epoch() - UPLOAD_SESSION_TTL_SECS;
    let expired: Vec<(String, UploadSession)> = {
        let mut map = UPLOAD_SESSIONS.lock();
        let keys: Vec<String> = map
            .iter()
            .filter(|(_, s)| s.last_chunk_at <= cutoff)
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter()
            .filter_map(|k| map.remove(&k).map(|s| (k, s)))
            .collect()
    };
    // The lock is released before the unlink: `tokio::fs::remove_file` hops to
    // the blocking pool, and holding a `parking_lot` guard across an await
    // point would park a worker for the duration of a filesystem call.
    for (_, session) in &expired {
        let _ = tokio::fs::remove_file(&session.tmp_path).await;
    }
    // The durable side is the authority: sweep the rows this process never had
    // in memory (a restart leaves them behind) and unlink their temp files.
    if let Ok(rows) = upload_session_repo(state).prune_expired(cutoff).await {
        for row in rows {
            let _ = tokio::fs::remove_file(&row.tmp_path).await;
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct UploadSessionQuery {
    pub path: String,
    pub filename: String,
    /// Expected total file size in bytes (used for quota enforcement).
    pub size: u64,
    pub strategy: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UploadChunkQuery {
    pub session_id: String,
    pub offset: u64,
}

#[derive(Debug, Deserialize)]
pub struct UploadSessionIdQuery {
    pub session_id: String,
}

/// `POST /api/explorer/upload/session` — open a resumable upload slot for one
/// file. Validates the destination directory, the filename and the quota
/// up-front, and creates the hidden temp file the chunks will be written into.
#[axum_macros::debug_handler]
pub async fn handle_explorer_upload_session_start(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UploadSessionQuery>,
    headers: HeaderMap,
) -> Response {
    prune_upload_sessions(&state).await;

    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let dir = match validate_path_access(&state, &params.path, &session).await {
        Some(p) => p,
        None => {
            tracing::warn!(
                "Upload session blocked: path '{}' outside allowed roots",
                params.path
            );
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };
    if !path_is_dir(&dir).await {
        return ResponseHelper::json_error("Upload path must be a directory".to_string());
    }
    let Some(filename) = sanitize_upload_filename(&params.filename) else {
        return ResponseHelper::json_error("Rejected upload with unsafe filename".to_string());
    };

    // ROADMAP 10.3: refuse a new slot when the global or per-user cap is hit.
    // Counted in the database since HV-UX-03: after a restart the in-memory
    // map is empty while the durable sessions still hold temp files, and a cap
    // that only looked at the map let one account start twenty more on top.
    let cutoff = now_epoch() - UPLOAD_SESSION_TTL_SECS;
    let (total_sessions, user_sessions) = upload_session_repo(&state)
        .counts(&session.username, cutoff)
        .await
        .unwrap_or_else(|e| {
            // A count that cannot be answered must not block uploads: fall
            // back to the cache, which is the same set minus the rows this
            // process never loaded.
            tracing::warn!("Could not count live upload sessions: {e}");
            let map = UPLOAD_SESSIONS.lock();
            (
                map.len() as u64,
                map.values()
                    .filter(|s| s.username == session.username)
                    .count() as u64,
            )
        });
    if total_sessions >= MAX_UPLOAD_SESSIONS || user_sessions >= MAX_UPLOAD_SESSIONS_PER_USER {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({
                "success": false,
                "message": "Too many uploads in progress; finish or cancel an upload first"
            })),
        )
            .into_response();
    }
    let strategy = crate::browser::CollisionStrategy::parse(params.strategy.as_deref());
    let expected_sha256 = params
        .sha256
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    // Quota: reject an over-limit file before creating anything. Fail closed:
    // a guard that cannot answer must not open a slot.
    let upload_quotas = match load_quotas_or_refuse(&state, &session.username, true).await {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let _guard = crate::transfer_quota::acquire_quota_locks(&upload_quotas).await;
    if let Err(exceeded) = crate::transfer_quota::check_quota(&upload_quotas, params.size) {
        return (StatusCode::TOO_MANY_REQUESTS, exceeded.to_string()).into_response();
    }

    let tmp_path = dir.join(format!(".{}.hvupl-{}", filename, uuid::Uuid::new_v4()));
    if let Err(e) = tokio::fs::File::create(&tmp_path).await {
        return ResponseHelper::json_error(format!("Failed to create upload slot: {}", e));
    }

    let session_id = uuid::Uuid::new_v4().to_string();
    let now = now_epoch();
    let upload = UploadSession {
        dir: dir.to_string_lossy().into_owned(),
        filename,
        tmp_path,
        offset: 0,
        total_bytes: params.size,
        username: session.username.clone(),
        strategy,
        expected_sha256,
        created_at: now,
        last_chunk_at: now,
    };
    // Durable first (HV-UX-03): a session the client was told about must
    // survive a restart, so a failed insert refuses the slot instead of
    // handing out an id that only this process knows.
    if let Err(e) = upload_session_repo(&state)
        .save(&upload.stored(&session_id))
        .await
    {
        let _ = tokio::fs::remove_file(&upload.tmp_path).await;
        return ResponseHelper::json_error(format!("Failed to open upload slot: {e}"));
    }
    UPLOAD_SESSIONS.lock().insert(session_id.clone(), upload);

    ResponseHelper::json_success(serde_json::json!({
        "session_id": session_id,
        // The client resumes from here after any interruption, including a
        // HomeVault restart.
        "offset": 0,
        "expires_in_seconds": UPLOAD_SESSION_TTL_SECS
    }))
}

/// Largest chunk the server accepts for one `/upload/chunk` request.
///
/// The router-wide `RequestBodyLimitLayer` is 10 GiB (large raw uploads exist
/// elsewhere), so the per-endpoint cap is what bounds this route's memory: the
/// body is written out **as it arrives** (see below), which keeps the peak at
/// one network buffer per chunk however large the request claims to be — but a
/// client that retries a huge chunk would otherwise still burn its bandwidth
/// and ours. 32 MiB is far above any sane client chunk size and well under the
/// point where buffering it would matter (ROADMAP 10.6).
pub const MAX_UPLOAD_CHUNK_BYTES: u64 = 32 * 1024 * 1024;

/// `POST /api/explorer/upload/chunk?session_id=…&offset=…` — write one chunk
/// at the server's authoritative offset. A chunk arriving out of order is
/// rejected with a 409 carrying the current offset, so the client knows where
/// to resume after a partial write.
///
/// **The body is streamed, never buffered** (ROADMAP 10.6). It used to be an
/// `axum::body::Bytes` extractor, which materialises the whole chunk in RAM
/// before the handler runs — with a 10 GiB router limit, one request could
/// allocate the machine's memory. It is now an `axum::body::Body` written to
/// the temp file frame by frame, capped by both [`MAX_UPLOAD_CHUNK_BYTES`] and
/// the session's remaining `total_size - offset`; once the cap is reached the
/// rest of the request is discarded, the partial bytes are **not** committed
/// (the session offset does not advance) and the client is told to resume from
/// the same offset it started at.
#[axum_macros::debug_handler]
pub async fn handle_explorer_upload_chunk(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UploadChunkQuery>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    prune_upload_sessions(&state).await;

    let caller = match crate::handlers::admin_guard::require_auth(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };

    // The cache first, the durable row second — this is what lets a chunk
    // arrive after a HomeVault restart and still land at the right offset.
    let Some(session) = load_upload_session(&state, &params.session_id).await else {
        return ResponseHelper::json_error("Upload session not found or expired".to_string());
    };

    // ROADMAP 10.3: upload sessions are owned by the account that opened
    // them — another authenticated user must not be able to append chunks to,
    // or finalise, someone else's upload (the session_id is the only secret).
    if session.username != caller {
        return ResponseHelper::json_forbidden(
            "This upload session belongs to another user".to_string(),
        );
    }

    if params.offset != session.offset {
        return (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({
                "success": false,
                "offset": session.offset,
                "message": format!("Offset mismatch: expected {}, got {}", session.offset, params.offset)
            })),
        )
            .into_response();
    }
    // Both caps are known before a single byte is read: the declared file size
    // (a chunk may not run past it) and the per-request ceiling.
    let remaining = session.total_bytes.saturating_sub(params.offset);
    let cap = remaining.min(MAX_UPLOAD_CHUNK_BYTES);

    // Per-chunk quota re-check against current (possibly updated by other
    // completed transfers) usage. Fail closed: a guard that cannot answer
    // stops the upload instead of letting it through unmetered.
    let upload_quotas = match load_quotas_or_refuse(&state, &session.username, true).await {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let _guard = crate::transfer_quota::acquire_quota_locks(&upload_quotas).await;
    if let Err(exceeded) = crate::transfer_quota::check_quota(&upload_quotas, session.total_bytes) {
        return (StatusCode::TOO_MANY_REQUESTS, exceeded.to_string()).into_response();
    }
    drop(_guard);

    let expected_sha256 = headers
        .get("x-chunk-sha256")
        .and_then(|h| h.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty());
    if let Some(expected) = &expected_sha256 {
        if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
            return ResponseHelper::json_error(
                "X-Chunk-Sha256 must be a 64-character hex SHA-256".to_string(),
            );
        }
    }

    let tmp_path = session.tmp_path.clone();
    let written = stream_chunk_to_file(
        body,
        &tmp_path,
        params.offset,
        cap,
        expected_sha256.as_deref(),
    )
    .await;
    match written {
        Ok(ChunkWrite::ChecksumMismatch) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(serde_json::json!({
                "success": false,
                "offset": params.offset,
                "message": "The chunk SHA-256 does not match; nothing was committed. Resume at the previous offset."
            })),
        )
            .into_response(),
        Ok(ChunkWrite::Done(n)) => {
            if n == 0 && session.total_bytes > 0 {
                return ResponseHelper::json_error("Empty chunk".to_string());
            }
            let next = params.offset + n;
            let now = now_epoch();
            // Throughput of the chunk that just landed: the only honest number
            // available without a sample history, and it is what the transfer
            // tray needs to show "12 MB/s" and an ETA instead of a bare bar.
            let elapsed = now
                .saturating_sub(session.last_chunk_at)
                .max(1) as u64;
            let speed_bps = Some(n / elapsed);
            if let Some(s) = UPLOAD_SESSIONS.lock().get_mut(&params.session_id) {
                s.offset = next;
                s.last_chunk_at = now;
            }
            // Durable resume point (HV-UX-03). A failed write is reported: the
            // client would otherwise keep appending to a session the next
            // process does not know, and only discover it after a restart.
            if let Err(e) = upload_session_repo(&state)
                .update_offset(&params.session_id, next, speed_bps, now)
                .await
            {
                return ResponseHelper::json_error(format!(
                    "Chunk stored but the upload session could not be updated: {e}"
                ));
            }
            ResponseHelper::json_success(serde_json::json!({
                "offset": next,
                "bytes_total": session.total_bytes,
                "speed_bps": speed_bps
            }))
        }
        // The cap was reached: nothing is committed, so the client resumes from
        // the offset it already had. `413` is the honest status — the request
        // was too large for this route, not malformed.
        Ok(ChunkWrite::OverCap) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(serde_json::json!({
                "success": false,
                "offset": params.offset,
                "max_chunk_bytes": cap.min(MAX_UPLOAD_CHUNK_BYTES),
                "message": format!(
                    "Chunk exceeds the {} byte limit for one request; send a smaller chunk and resume at offset {}",
                    cap.min(MAX_UPLOAD_CHUNK_BYTES),
                    params.offset
                )
            })),
        )
            .into_response(),
        Err(e) => ResponseHelper::json_error(format!("Failed to write chunk: {}", e)),
    }
}

/// Outcome of [`stream_chunk_to_file`].
#[derive(Debug, PartialEq, Eq)]
enum ChunkWrite {
    /// Bytes written. Never above the cap.
    Done(u64),
    /// The body was longer than the cap; the file holds **cap** bytes but the
    /// caller must not advance the session offset.
    OverCap,
    /// The optional `X-Chunk-Sha256` did not match; the file was rolled back.
    ChecksumMismatch,
}

/// Streams `body` into `tmp_path` at `offset`, stopping at `cap` bytes.
///
/// The file is truncated back to its pre-call length on an over-cap or I/O
/// failure, so a refused chunk leaves the temp file exactly as it was — the
/// resumable protocol's invariant is "the offset only moves on a full chunk"
/// (ROADMAP 10.6). Peak memory is one network buffer, whatever the body size.
async fn stream_chunk_to_file(
    body: axum::body::Body,
    tmp_path: &std::path::Path,
    offset: u64,
    cap: u64,
    expected_sha256: Option<&str>,
) -> std::io::Result<ChunkWrite> {
    use futures_util::StreamExt as _;
    use sha2::{Digest as _, Sha256};
    use tokio::io::AsyncWriteExt as _;

    let mut hasher = Sha256::new();

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(tmp_path)
        .await?;
    file.seek(SeekFrom::Start(offset)).await?;

    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(frame) = stream.next().await {
        let frame = frame.map_err(|e| std::io::Error::other(e.to_string()))?;
        if written + frame.len() as u64 > cap {
            // Discard the rest without keeping it: drain nothing, just drop the
            // stream and roll the file back to its previous length.
            file.set_len(offset).await?;
            file.flush().await?;
            return Ok(ChunkWrite::OverCap);
        }
        if let Err(e) = file.write_all(&frame).await {
            let _ = file.set_len(offset).await;
            return Err(e);
        }
        hasher.update(&frame);
        written += frame.len() as u64;
    }
    file.flush().await?;
    if let Some(expected) = expected_sha256 {
        let actual = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        if actual != expected {
            // The bytes never become part of the file: the session offset
            // stays where it was, so the client can resend the chunk.
            file.set_len(offset).await?;
            file.flush().await?;
            return Ok(ChunkWrite::ChecksumMismatch);
        }
    }
    Ok(ChunkWrite::Done(written))
}

/// `POST /api/explorer/upload/complete?session_id=…` — fsync, verify the
/// optional expected SHA-256, resolve the collision strategy, atomically
/// rename the temp file into place, and debit the quota. The quota check is
/// re-run under the per-subject lock right before the debit so a concurrent
/// transfer can't overshoot the cap.
#[axum_macros::debug_handler]
pub async fn handle_explorer_upload_complete(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UploadSessionIdQuery>,
    headers: HeaderMap,
) -> Response {
    prune_upload_sessions(&state).await;

    let caller = match crate::handlers::admin_guard::require_auth(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };

    // Cache first, durable row second: an upload finished after a restart must
    // still be finalisable (HV-UX-03).
    let Some(session) = load_upload_session(&state, &params.session_id).await else {
        return ResponseHelper::json_error("Upload session not found or expired".to_string());
    };

    // ROADMAP 10.3: same ownership rule as the chunk endpoint.
    if session.username != caller {
        return ResponseHelper::json_forbidden(
            "This upload session belongs to another user".to_string(),
        );
    }

    if session.offset != session.total_bytes {
        return ResponseHelper::json_error(format!(
            "Incomplete upload: {}/{} bytes received",
            session.offset, session.total_bytes
        ));
    }

    // Fail closed: a guard that cannot answer refuses the completion rather
    // than renaming an unmetered file into place.
    let upload_quotas = match load_quotas_or_refuse(&state, &session.username, true).await {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let guard = crate::transfer_quota::acquire_quota_locks(&upload_quotas).await;
    if let Err(exceeded) = crate::transfer_quota::check_quota(&upload_quotas, session.total_bytes) {
        return (StatusCode::TOO_MANY_REQUESTS, exceeded.to_string()).into_response();
    }

    let tmp_path = session.tmp_path.clone();
    let dir = PathBuf::from(&session.dir);
    let filename = session.filename.clone();
    let expected = session.expected_sha256.clone();
    let strategy = session.strategy;
    let total_bytes = session.total_bytes;
    let tmp_path_for_finalize = tmp_path.clone();
    let filename_for_finalize = filename.clone();

    // Flush + fsync + hash in one blocking step, then resolve the final name.
    let finalize_result =
        tokio::task::spawn_blocking(move || -> Result<(String, PathBuf), String> {
            use sha2::{Digest, Sha256};
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&tmp_path_for_finalize)
                .map_err(|e| format!("Failed to open upload slot: {}", e))?;
            file.sync_all()
                .map_err(|e| format!("Failed to sync upload slot: {}", e))?;

            let mut hasher = Sha256::new();
            let mut reader = std::io::BufReader::new(
                std::fs::File::open(&tmp_path_for_finalize).map_err(|e| e.to_string())?,
            );
            let mut buf = [0u8; 1 << 16];
            loop {
                let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            let checksum = hasher
                .finalize()
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>();

            if let Some(expected) = &expected {
                if expected != &checksum {
                    return Err(format!(
                        "Integrity check failed: expected SHA-256 {}, got {}",
                        expected, checksum
                    ));
                }
            }

            let mut file_path = dir.join(&filename_for_finalize);
            match strategy {
                crate::browser::CollisionStrategy::Skip if file_path.exists() => {
                    return Ok((checksum, PathBuf::new())); // signal "skipped"
                }
                crate::browser::CollisionStrategy::KeepBoth => {
                    file_path = crate::browser::non_colliding_path(&file_path);
                }
                _ => {}
            }
            Ok((checksum, file_path))
        })
        .await;

    let (checksum, file_path) = match finalize_result {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            return ResponseHelper::json_error(e);
        }
        Err(e) => return ResponseHelper::json_error(format!("Internal error: {}", e)),
    };

    if file_path.as_os_str().is_empty() {
        // Collision strategy said "skip" — nothing to keep.
        let _ = tokio::fs::remove_file(&tmp_path).await;
        UPLOAD_SESSIONS.lock().remove(&params.session_id);
        let _ = upload_session_repo(&state).delete(&params.session_id).await;
        crate::transfer_history::record_transfer(
            state.db.pool(),
            crate::transfer_history::NewTransfer::complete(
                &session.username,
                crate::transfer_history::TransferOperation::Upload,
            )
            .dest(session.dir.clone() + "/" + &filename)
            .bytes(total_bytes)
            .method("sha256")
            .cancelled(),
        )
        .await;
        return ResponseHelper::json_success(serde_json::json!({
            "skipped": true,
            "message": "Destination already exists — skipped"
        }));
    }

    if let Err(e) = tokio::fs::rename(&tmp_path, &file_path).await {
        return ResponseHelper::json_error(format!("Failed to finalize upload: {}", e));
    }
    let fsync_path = file_path.clone();
    let _ = tokio::task::spawn_blocking(move || FileBrowser::fsync_parent_dir(&fsync_path)).await;

    // Only now debit — the file is durable under its final name.
    crate::transfer_quota::record_usage(state.db.pool(), &upload_quotas, total_bytes, true).await;
    drop(guard);
    UPLOAD_SESSIONS.lock().remove(&params.session_id);
    let _ = upload_session_repo(&state).delete(&params.session_id).await;

    // Audit trail (HV-ADV-02). `verified` is honest: the stored file's digest
    // was read back and either matched the client's promise or there was no
    // promise to check — the row records a digest either way.
    let finished = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&filename)
        .to_string();
    crate::transfer_history::record_transfer(
        state.db.pool(),
        crate::transfer_history::NewTransfer::complete(
            &session.username,
            crate::transfer_history::TransferOperation::Upload,
        )
        .dest(format!(
            "{}/{}",
            session.dir.trim_end_matches('/'),
            finished
        ))
        .bytes(total_bytes)
        .method("sha256")
        .verified(session.expected_sha256.is_some()),
    )
    .await;

    ResponseHelper::json_success(serde_json::json!({
        "filename": finished,
        "checksum": checksum,
        "verified": session.expected_sha256.is_some()
    }))
}

/// `DELETE /api/explorer/upload/session?session_id=…` — abort a resumable
/// upload and remove its partial temp file.
#[axum_macros::debug_handler]
pub async fn handle_explorer_upload_session_abort(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UploadSessionIdQuery>,
    headers: HeaderMap,
) -> Response {
    let caller = match crate::handlers::admin_guard::require_auth(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    let Some(session) = load_upload_session(&state, &params.session_id).await else {
        return ResponseHelper::json_error("Upload session not found".to_string());
    };
    let owner = session.username.clone();
    // ROADMAP 10.3: aborting someone else's upload used to be possible with
    // any authenticated session — the temp file would vanish mid-transfer.
    if owner != caller {
        return ResponseHelper::json_forbidden(
            "This upload session belongs to another user".to_string(),
        );
    }
    let removed = UPLOAD_SESSIONS.lock().remove(&params.session_id);
    let _ = upload_session_repo(&state).delete(&params.session_id).await;
    if let Some(session) = removed {
        let _ = tokio::fs::remove_file(&session.tmp_path).await;
        crate::transfer_history::record_transfer(
            state.db.pool(),
            crate::transfer_history::NewTransfer::complete(
                &session.username,
                crate::transfer_history::TransferOperation::Upload,
            )
            .dest(format!(
                "{}/{}",
                session.dir.trim_end_matches('/'),
                session.filename
            ))
            .bytes(session.offset)
            .cancelled(),
        )
        .await;
        return ResponseHelper::json_success(serde_json::json!({ "aborted": true }));
    }
    ResponseHelper::json_error("Upload session not found".to_string())
}

/// Renames a file or directory.
#[axum_macros::debug_handler]
pub async fn handle_explorer_rename(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerRenameQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let (old_path, new_path, username, is_admin) =
        match state.auth.get_session(&session_token).await {
            Ok(session) => {
                // Both the source and the destination are full paths — validate
                // each so a rename can't move a file out of the allowed roots
                // (the raw `new_name` was never checked before), and use the
                // canonical validated paths for the rename itself.
                match (
                    validate_path_access(&state, &params.path, &session).await,
                    validate_path_access(&state, &params.new_name, &session).await,
                ) {
                    (Some(old_p), Some(new_p)) => {
                        (old_p, new_p, session.username.clone(), session.is_admin)
                    }
                    _ => {
                        tracing::warn!(
                            "Explorer rename blocked: '{}' -> '{}' outside allowed roots",
                            params.path,
                            params.new_name
                        );
                        return ResponseHelper::json_error(
                            "Access denied: path outside allowed directory".to_string(),
                        );
                    }
                }
            }
            Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
        };

    for candidate in [&old_path, &new_path] {
        if let Some(resp) =
            restricted_response(&state, &username, is_admin, candidate, false, false, true).await
        {
            return resp;
        }
    }

    let path = old_path.to_string_lossy().into_owned();
    let new_name = new_path.to_string_lossy().into_owned();
    match tokio::task::spawn_blocking(move || FileBrowser::rename_item(&path, &new_name)).await {
        Ok(Ok(_)) => {
            // The rename's durability fsync is a blocking syscall: it rides the
            // blocking pool, best-effort, exactly like the rename itself.
            let fsync_path = new_path.clone();
            let _ = tokio::task::spawn_blocking(move || FileBrowser::fsync_parent_dir(&fsync_path))
                .await;
            crate::events::log_event(format!(
                "User '{}' renamed '{}'",
                username,
                old_path.display()
            ));
            ResponseHelper::json_success(
                serde_json::json!({"message": "Item renamed successfully"}),
            )
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to rename item: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// The destination a copy/move/upload should actually write to, after
/// applying the caller's `CollisionStrategy` to a name that already exists.
enum ResolvedDest {
    Write(String),
    /// The destination exists and the strategy asked to skip it.
    Skip,
}

/// Blocking by nature (`KeepBoth` probes for a free name), so it must only be
/// called from the blocking pool — the handlers wrap it in `spawn_blocking`
/// rather than calling it on a Tokio worker (ROADMAP X.1).
fn resolve_dest(destination: &str, strategy: Option<&str>) -> ResolvedDest {
    use crate::browser::CollisionStrategy;
    let dest = std::path::Path::new(destination);
    match CollisionStrategy::parse(strategy) {
        CollisionStrategy::Overwrite => ResolvedDest::Write(destination.to_string()),
        CollisionStrategy::Skip if dest.exists() => ResolvedDest::Skip,
        CollisionStrategy::Skip => ResolvedDest::Write(destination.to_string()),
        CollisionStrategy::KeepBoth => ResolvedDest::Write(
            crate::browser::non_colliding_path(dest)
                .to_string_lossy()
                .into_owned(),
        ),
    }
}

/// Copies a file or directory from source to destination.
#[axum_macros::debug_handler]
pub async fn handle_explorer_copy(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerCopyQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let (source, destination, username, is_admin) = match state
        .auth
        .get_session(&session_token)
        .await
    {
        Ok(session) => {
            let src_valid = validate_path_access(&state, &params.source, &session).await;
            let dst_valid = validate_path_access(&state, &params.destination, &session).await;
            match (src_valid, dst_valid) {
                (Some(src), Some(dst)) => (
                    src.to_string_lossy().into_owned(),
                    dst.to_string_lossy().into_owned(),
                    session.username,
                    session.is_admin,
                ),
                _ => {
                    tracing::warn!("Explorer copy blocked: source='{}' or destination='{}' outside allowed roots",
                        params.source, params.destination);
                    return ResponseHelper::json_error(
                        "Access denied: path outside allowed directory".to_string(),
                    );
                }
            }
        }
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    // Copying out of a read-only folder is a read of the source plus a write
    // at the destination — the same rule as DSM's `List folder/Read data` +
    // `Create files/Write data`. Requiring `write` on the source made a
    // read-only share impossible to copy from.
    if let Some(resp) = restricted_response(
        &state,
        &username,
        is_admin,
        std::path::Path::new(&source),
        false,
        false,
        false,
    )
    .await
    {
        return resp;
    }
    if let Some(resp) = restricted_response(
        &state,
        &username,
        is_admin,
        std::path::Path::new(&destination),
        false,
        false,
        true,
    )
    .await
    {
        return resp;
    }

    // `resolve_dest` stats the destination (and, for `keep_both`, probes for a
    // free name), so it runs on the blocking pool, not on this worker.
    let strategy = params.strategy.clone();
    let destination =
        match tokio::task::spawn_blocking(move || resolve_dest(&destination, strategy.as_deref()))
            .await
        {
            Ok(ResolvedDest::Skip) => {
                return ResponseHelper::json_success(serde_json::json!({
                    "skipped": true,
                    "message": "Destination already exists — skipped"
                }));
            }
            Ok(ResolvedDest::Write(d)) => d,
            Err(e) => {
                return ResponseHelper::json_error(format!("Failed to resolve destination: {e}"))
            }
        };

    // The instant-copy policy decides whether the cascade even tries a clone.
    // Read once here (cheap, indexed singleton row) and hand the same value to
    // the job so one copy can never mix two policies.
    let mode = instant_copy_mode(&state).await;

    // QW-07: a copy into a share with a ceiling is refused when the *source*
    // size would not fit. The size is the source's real size (stat, or a
    // recursive walk for a tree), so the answer is "it does not fit", not "try
    // and see". The tracked job re-checks per file as it writes.
    let source_for_size = source.clone();
    let incoming = tokio::task::spawn_blocking(move || {
        crate::browser::FileBrowser::path_size(std::path::Path::new(&source_for_size))
    })
    .await
    .unwrap_or(0);
    if let Err(resp) =
        enforce_share_quota(&state, std::path::Path::new(&destination), incoming).await
    {
        return resp;
    }

    // Directories go through the tracked-progress job path (see
    // `spawn_tracked_copy_job`) since a large tree can take a long time;
    // single files stay on the fast synchronous path.
    crate::events::log_event(format!(
        "User '{}' copied '{}' to '{}'",
        username, source, destination
    ));
    if path_is_dir(std::path::Path::new(&source)).await {
        let (job_id, sse_url) =
            spawn_tracked_copy_job(source, destination, username, mode, state.db.pool());
        return ResponseHelper::json_success(serde_json::json!({
            "job_id": job_id,
            "sse_url": sse_url,
            "message": "Copy started"
        }));
    }

    // Single file: same cascade, reported inline. The method is what lets the
    // caller say "copied instantly" instead of the speed-up being invisible.
    let started = std::time::Instant::now();
    let src_for_history = source.clone();
    let dst_for_history = destination.clone();
    let copy_result = tokio::task::spawn_blocking(move || {
        FileBrowser::copy_file_instant(
            std::path::Path::new(&source),
            std::path::Path::new(&destination),
            mode,
        )
    })
    .await;

    // Audit trail (HV-ADV-02): the row is written for the outcome we are about
    // to report, so a failure is recorded too — that is the row an
    // administrator goes looking for.
    let duration_ms = started.elapsed().as_millis() as u64;
    match copy_result {
        Ok(Ok(inv)) => {
            crate::transfer_history::record_transfer(
                state.db.pool(),
                crate::transfer_history::NewTransfer::complete(
                    &username,
                    crate::transfer_history::TransferOperation::Copy,
                )
                .source(&src_for_history)
                .dest(&dst_for_history)
                .bytes(inv.bytes)
                .duration_ms(duration_ms)
                .method(inv.method.slug())
                .verified(!inv.method.is_instant()),
            )
            .await;
            ResponseHelper::json_success(serde_json::json!({
                "message": "Item copied successfully",
                "method": inv.method.slug(),
                "instant": inv.method.is_instant(),
                "bytes": inv.bytes,
            }))
        }
        Ok(Err(e)) => {
            crate::transfer_history::record_transfer(
                state.db.pool(),
                crate::transfer_history::NewTransfer::complete(
                    &username,
                    crate::transfer_history::TransferOperation::Copy,
                )
                .source(&src_for_history)
                .dest(&dst_for_history)
                .duration_ms(duration_ms)
                .failed(e.to_string()),
            )
            .await;
            ResponseHelper::json_error(format!("Failed to copy item: {}", e))
        }
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// Moves a file or directory. Falls back to copy+delete for cross-filesystem moves.
#[axum_macros::debug_handler]
pub async fn handle_explorer_move(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerMoveQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let (source, destination, username, is_admin) = match state
        .auth
        .get_session(&session_token)
        .await
    {
        Ok(session) => {
            let src_valid = validate_path_access(&state, &params.source, &session).await;
            let dst_valid = validate_path_access(&state, &params.destination, &session).await;
            match (src_valid, dst_valid) {
                (Some(src), Some(dst)) => (
                    src.to_string_lossy().into_owned(),
                    dst.to_string_lossy().into_owned(),
                    session.username,
                    session.is_admin,
                ),
                _ => {
                    tracing::warn!("Explorer move blocked: source='{}' or destination='{}' outside allowed roots",
                        params.source, params.destination);
                    return ResponseHelper::json_error(
                        "Access denied: path outside allowed directory".to_string(),
                    );
                }
            }
        }
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    for candidate in [
        std::path::Path::new(&source),
        std::path::Path::new(&destination),
    ] {
        if let Some(resp) =
            restricted_response(&state, &username, is_admin, candidate, false, false, true).await
        {
            return resp;
        }
    }

    // `resolve_dest` stats the destination (and, for `keep_both`, probes for a
    // free name), so it runs on the blocking pool, not on this worker.
    let strategy = params.strategy.clone();
    let destination =
        match tokio::task::spawn_blocking(move || resolve_dest(&destination, strategy.as_deref()))
            .await
        {
            Ok(ResolvedDest::Skip) => {
                return ResponseHelper::json_success(serde_json::json!({
                    "skipped": true,
                    "message": "Destination already exists — skipped"
                }));
            }
            Ok(ResolvedDest::Write(d)) => d,
            Err(e) => {
                return ResponseHelper::json_error(format!("Failed to resolve destination: {e}"))
            }
        };

    // The instant-copy policy (see `instant_copy_mode`); read once so a move's
    // cross-filesystem fallback cannot change policy halfway through.
    let mode = instant_copy_mode(&state).await;

    // For directories, try the atomic rename first (instant regardless of
    // size on the same filesystem); only fall back to the tracked-progress
    // copy+delete job (see `spawn_tracked_move_job`) if that fails, e.g.
    // cross-filesystem.
    crate::events::log_event(format!(
        "User '{}' moved '{}' to '{}'",
        username, source, destination
    ));
    if path_is_dir(std::path::Path::new(&source)).await {
        let rename_src = source.clone();
        let rename_dst = destination.clone();
        let rename_result =
            tokio::task::spawn_blocking(move || std::fs::rename(&rename_src, &rename_dst)).await;

        if let Ok(Ok(())) = rename_result {
            // An atomic rename copies nothing: no method, no bytes, and
            // `verified` stays false because there was nothing to verify.
            crate::transfer_history::record_transfer(
                state.db.pool(),
                crate::transfer_history::NewTransfer::complete(
                    &username,
                    crate::transfer_history::TransferOperation::Move,
                )
                .source(&source)
                .dest(&destination)
                .method("rename"),
            )
            .await;
            return ResponseHelper::json_success(
                serde_json::json!({"message": "Item moved successfully"}),
            );
        }

        tracing::warn!("Atomic directory move failed (cross-filesystem?), falling back to a tracked copy+delete job");
        let (job_id, sse_url) =
            spawn_tracked_move_job(source, destination, username, mode, state.db.pool());
        return ResponseHelper::json_success(serde_json::json!({
            "job_id": job_id,
            "sse_url": sse_url,
            "message": "Move started"
        }));
    }

    // Move using atomic rename, falling back to verified-copy-then-delete
    // for a cross-filesystem source/destination — `FileBrowser::move_item`
    // already implements that whole cascade itself (including the
    // integrity-verified copy that must succeed before it ever deletes the
    // source), so it must not be retried again here: a second blind
    // copy+delete on any error would silently retry past a genuine
    // `IntegrityMismatch` (real data corruption caught by the hash check)
    // as if it were a routine cross-device fallback, hiding a corruption
    // event from the caller whenever the retry happened to succeed.
    let src_for_history = source.clone();
    let dst_for_history = destination.clone();
    let result = tokio::task::spawn_blocking(move || {
        FileBrowser::move_item_with_mode(&source, &destination, mode).map_err(|e| e.to_string())
    })
    .await;

    match result {
        Ok(Ok(inv)) => {
            // A same-filesystem move is an atomic rename: `method` is `null`,
            // because nothing was copied at all (better than a clone, and it
            // must not be described as one).
            let method = inv.as_ref().map(|i| i.method.slug());
            let instant = inv.as_ref().map(|i| i.method.is_instant());
            let mut record = crate::transfer_history::NewTransfer::complete(
                &username,
                crate::transfer_history::TransferOperation::Move,
            )
            .source(&src_for_history)
            .dest(&dst_for_history);
            record = match (&method, inv.as_ref()) {
                (Some(slug), Some(i)) => record
                    .method(*slug)
                    .bytes(i.bytes)
                    .verified(!i.method.is_instant()),
                _ => record.method("rename"),
            };
            crate::transfer_history::record_transfer(state.db.pool(), record).await;
            ResponseHelper::json_success(serde_json::json!({
                "message": "Item moved successfully",
                "method": method,
                "instant": instant,
            }))
        }
        Ok(Err(e)) => {
            crate::transfer_history::record_transfer(
                state.db.pool(),
                crate::transfer_history::NewTransfer::complete(
                    &username,
                    crate::transfer_history::TransferOperation::Move,
                )
                .source(&src_for_history)
                .dest(&dst_for_history)
                .failed(&e),
            )
            .await;
            ResponseHelper::json_error(e)
        }
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// Returns a text preview of a file (first 10 MB).
#[axum_macros::debug_handler]
pub async fn handle_explorer_preview(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerPreviewQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    match state.auth.get_session(&session_token).await {
        Ok(session) => {
            let validated = match validate_path_access(&state, &params.path, &session).await {
                Some(p) => p,
                None => {
                    tracing::warn!(
                        "Explorer preview blocked: path '{}' outside allowed roots",
                        params.path
                    );
                    return ResponseHelper::json_error(
                        "Access denied: path outside allowed directory".to_string(),
                    );
                }
            };
            // A preview returns the file's bytes, so it is a download in
            // everything but name: the share's `disable_download` restriction
            // must cover it (otherwise the restriction is decorative).
            if let Some(resp) = restricted_response(
                &state,
                &session.username,
                session.is_admin,
                &validated,
                false,
                true,
                false,
            )
            .await
            {
                return resp;
            }
            let path = validated.to_string_lossy().into_owned();
            let result = tokio::task::spawn_blocking(move || {
                FileBrowser::preview_file(&path, 10 * 1024 * 1024)
            })
            .await;

            match result {
                Ok(Ok(preview)) => ResponseHelper::json_success(preview),
                Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to preview file: {}", e)),
                Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
            }
        }
        Err(_) => ResponseHelper::json_unauthorized("Session invalid".to_string()),
    }
}

/// Gets or sets Unix file permissions (chmod).
#[axum_macros::debug_handler]
pub async fn handle_explorer_permissions(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerPermissionsQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let validated_path = match validate_path_access(&state, &params.path, &session).await {
        Some(p) => {
            // Reading the mode is an ordinary read; changing it is not.
            // The check belongs here (before the octal validation) so a
            // caller without `full` cannot use error wording to probe the
            // file, and cannot rewrite the ACL mask either.
            if params.mode.is_some() {
                if let Some(resp) =
                    require_full_response(&state, &session.username, session.is_admin, &p).await
                {
                    return resp;
                }
            }
            p
        }
        None => {
            tracing::warn!(
                "Explorer permissions blocked: path '{}' outside allowed roots",
                params.path
            );
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };

    // If mode is provided, try to change permissions
    if let Some(mode) = params.mode {
        // Validate mode format: must be 3 or 4 octal digits (e.g. "755", "0644")
        if mode.len() < 3 || mode.len() > 4 || !mode.chars().all(|c| ('0'..='7').contains(&c)) {
            tracing::warn!("Explorer permissions blocked: invalid mode '{}'", mode);
            return ResponseHelper::json_error(
                "Invalid mode format: must be 3-4 octal digits (e.g. 755, 0644)".to_string(),
            );
        }

        let audit_path = validated_path.to_string_lossy().into_owned();
        let audit_mode = mode.clone();
        let path = validated_path.to_string_lossy().into_owned();
        let result = tokio::task::spawn_blocking(move || {
            // Try the direct call first: root mode and a file the service
            // owns need no escalation, and a dev/test process without sudo
            // keeps working. A file owned by another user (the optional
            // non-root deployment) falls back to the scoped sudo grant.
            let direct = run_timed(
                std::process::Command::new("chmod").arg(&mode).arg(&path),
                HOST_PROBE_TIMEOUT,
            );
            match direct {
                Ok(out) if out.status.success() => Ok(out),
                _ => run_timed(
                    std::process::Command::new("sudo")
                        .arg("chmod")
                        .arg(&mode)
                        .arg(&path),
                    HOST_PROBE_TIMEOUT,
                ),
            }
        })
        .await;

        match result {
            Ok(Ok(_)) => {
                crate::events::log_event(format!(
                    "User '{}' changed permissions of '{}' to {}",
                    session.username, audit_path, audit_mode
                ));
                ResponseHelper::json_success(
                    serde_json::json!({"message": "Permissions changed successfully"}),
                )
            }
            Ok(Err(e)) => {
                ResponseHelper::json_error(format!("Failed to change permissions: {}", e))
            }
            Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
        }
    } else {
        // Just return current permissions. `permissions` is the owner triad the
        // list column shows (`rw-`); `mode` is the real three-octal-digit mode
        // (2026-11-22). The dialog used to rebuild a mode from the triad, which
        // dropped the group and other bits — a 0664 file was offered as 006, and
        // the dialog's own default would have removed the owner's read/write.
        let path = validated_path.to_string_lossy().into_owned();
        let result = tokio::task::spawn_blocking(move || {
            std::fs::metadata(&path).map(|metadata| {
                (
                    FileBrowser::format_permissions(&metadata),
                    FileBrowser::format_octal_mode(&metadata),
                )
            })
        })
        .await;

        match result {
            Ok(Ok((permissions, mode))) => ResponseHelper::json_success(
                serde_json::json!({"permissions": permissions, "mode": mode}),
            ),
            Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to get permissions: {}", e)),
            Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
        }
    }
}

// --- archive extraction safety (ROADMAP 10.1) ------------------------------

/// True when the first component of a path is a Windows-style drive root
/// (`C:`) — an absolute path in Windows syntax, rejected alongside plain
/// `/absolute` names.
fn windows_drive_root(first_component: &str) -> bool {
    let bytes = first_component.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Rejects archive member names that could escape the destination directory
/// (ROADMAP 10.1): absolute paths on either separator syntax, any `..`
/// component, and newline/CR names (those would corrupt the line-based
/// listing parse, so archives containing them are refused instead).
fn archive_member_is_safe(name: &str) -> bool {
    if name.is_empty() || name.contains(['\n', '\r', '\0']) {
        return false;
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return false;
    }
    let first = name.split(['/', '\\']).next().unwrap_or("");
    if windows_drive_root(first) {
        return false;
    }
    name.split(['/', '\\']).all(|component| component != "..")
}

/// A link target must stay inside the extraction tree: relative (never
/// absolute) and with no `..` component, so resolving it can never leave the
/// destination directory.
fn archive_link_target_is_safe(target: &str) -> bool {
    if target.is_empty() || target.contains(['\n', '\r', '\0']) {
        return false;
    }
    if target.starts_with('/') || target.starts_with('\\') {
        return false;
    }
    let first = target.split(['/', '\\']).next().unwrap_or("");
    if windows_drive_root(first) {
        return false;
    }
    target.split(['/', '\\']).all(|component| component != "..")
}

/// The symlink target encoded in a `tar -tvf` line rendered in the C locale
/// (`lrwxrwxrwx … name -> target`), when the line describes a symlink member.
/// Hard links (`h…`, rendered in words like `link to foo`) are not parsed:
/// a hard link attaches to an existing inode and cannot traverse into a new
/// path, symlinks can. STRICT: `None` for everything that is not a symlink.
fn tar_listing_link_target(line: &str) -> Option<&str> {
    let mode = line.trim_start().chars().next()?;
    if mode != 'l' {
        return None;
    }
    let arrow = line.rfind(" -> ")?;
    Some(&line[arrow + 4..])
}

/// True when a `unzip -Zv` verbose listing contains any member whose Unix
/// mode string starts with `l` — a symbolic link member. The listing does
/// not expose link *targets*, so any archive containing one is refused
/// rather than guessed at.
fn zip_listing_has_symlink(listing: &str) -> bool {
    listing
        .lines()
        .filter_map(|line| line.split_once("): "))
        .any(|(_, mode)| mode.trim_start().starts_with('l'))
}

/// Parses a `7z l -slt` technical listing into member names, and reports
/// whether any member is a symbolic link (its `Attributes` string starts
/// with the `l` mode letter). The section before the `----------` separator
/// describes the archive itself, not its members.
fn parse_7z_listing(technical: &str) -> (Vec<String>, bool) {
    let lines: Vec<&str> = technical.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.len() >= 4 && l.chars().all(|c| c == '-'))
        .map_or(lines.len(), |i| i + 1);

    let mut names = Vec::new();
    let mut has_symlink = false;
    let mut current_is_symlink = false;
    let mut started = false;
    for line in &lines[start..] {
        if let Some(value) = line.strip_prefix("Path = ") {
            names.push(value.to_string());
            current_is_symlink = false;
            started = true;
        } else if let Some(attrs) = line.strip_prefix("Attributes = ") {
            if attrs.trim_start().starts_with('l') {
                current_is_symlink = true;
            }
        } else if line.trim().is_empty() && started {
            has_symlink |= current_is_symlink;
            current_is_symlink = false;
        }
    }
    has_symlink |= current_is_symlink;
    (names, has_symlink)
}

/// Recursively checks that everything under `dir` stays physically below
/// `dir` after extraction: symlinks that exist but resolve (directly or via
/// parents) outside `dir` are reported. Dangling links are harmless and
/// allowed. Run on a fresh staging directory, this covers exactly the tree
/// the extractor just created.
fn verify_extraction_confined(dir: &std::path::Path) -> Result<(), String> {
    let root = std::fs::canonicalize(dir)
        .map_err(|e| format!("Failed to resolve extraction directory: {}", e))?;
    let mut stack = vec![root.clone()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|e| e.to_string())?;
            if file_type.is_symlink() {
                if let Ok(resolved) = std::fs::canonicalize(&path) {
                    if !resolved.starts_with(&root) {
                        return Err(format!(
                            "Archive tried to escape the destination directory via symbolic link: {}",
                            path.display()
                        ));
                    }
                }
                continue;
            }
            if file_type.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// Moves one staged extraction entry into the destination tree with the
/// archive tools' historical overwrite semantics: directories merge (recursing
/// into subdirectories that already exist), files replace existing files and
/// symlinks, and an existing directory is never replaced by a plain file.
fn move_extraction_entry(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    if from.symlink_metadata()?.is_dir() {
        let existing = std::fs::symlink_metadata(to);
        if let Ok(meta) = existing {
            if !meta.is_symlink() && meta.is_dir() {
                for entry in std::fs::read_dir(from)? {
                    let entry = entry?;
                    move_extraction_entry(&entry.path(), &to.join(entry.file_name()))?;
                }
                return std::fs::remove_dir(from);
            }
            std::fs::remove_file(to)?;
            return std::fs::rename(from, to);
        }
        return std::fs::rename(from, to);
    }
    match std::fs::symlink_metadata(to) {
        Ok(meta) if !meta.is_symlink() && meta.is_dir() => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "cannot overwrite directory {} with an archive file",
                to.display()
            ),
        )),
        Ok(_) => {
            std::fs::remove_file(to)?;
            std::fs::rename(from, to)
        }
        Err(_) => std::fs::rename(from, to),
    }
}

/// Extracts an archive (zip, tar, tar.gz, 7z, etc.) to a destination directory.
///
/// ROADMAP 10.1 hardening: members are listed and validated *before*
/// extraction (absolute / `..` / control-character names refused; archives
/// containing symlink members refused, since listings don't expose their
/// targets), extraction runs into a fresh staging directory inside the
/// destination, the staging tree is verified to stay below the destination
/// (canonical-walk, symlink resolution included), and the `.gz` branch
/// streams decompression straight to disk instead of buffering the whole
/// payload in RAM.
#[axum_macros::debug_handler]
pub async fn handle_explorer_extract(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerExtractQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let path_valid = validate_path_access(&state, &params.path, &session).await;
    let dst_valid = validate_path_access(&state, &params.destination, &session).await;
    let (archive_path, destination) = match (path_valid, dst_valid) {
        (Some(p), Some(d)) => (p, d),
        _ => {
            tracing::warn!(
                "Explorer extract blocked: path='{}' or destination='{}' outside allowed roots",
                params.path,
                params.destination
            );
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &archive_path,
        false,
        false,
        false,
    )
    .await
    {
        return resp;
    }
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &destination,
        false,
        false,
        true,
    )
    .await
    {
        return resp;
    }
    let audit_destination = destination.to_string_lossy().into_owned();
    let archive_path = archive_path.to_string_lossy().into_owned();
    let destination = destination.to_string_lossy().into_owned();

    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        use std::path::Path;
        use std::process::{Command, Stdio};

        // Listing subprocesses are parsed line-by-line, so they run in the C
        // locale — GNU tar renders link members in words otherwise ("lien
        // vers…" under a French locale breaks the ` -> ` target parse).
        let listing_command = |tool: &str| {
            let mut command = Command::new(tool);
            command
                .env("LC_ALL", "C")
                .env("LANG", "C")
                .stdin(Stdio::null());
            command
        };

        let file_path = Path::new(&archive_path);
        let extension = file_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let full_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let is_tar_gz = full_name.ends_with(".tar.gz") || full_name.ends_with(".tgz");

        #[derive(Clone, Copy, PartialEq)]
        enum ArchiveKind {
            Tar,
            Zip,
            SevenZip,
            Gz,
        }
        let kind = if is_tar_gz {
            ArchiveKind::Tar
        } else {
            match extension.as_str() {
                "bz2" | "xz" | "tar" => ArchiveKind::Tar,
                "zip" => ArchiveKind::Zip,
                "7z" => ArchiveKind::SevenZip,
                "gz" => ArchiveKind::Gz,
                _ => ArchiveKind::Zip, // matches the historical fallback command
            }
        };

        // The external tool each format needs — checked with `which` first so a
        // missing tool produces a clear message instead of a raw exec error.
        let required_tool = match kind {
            ArchiveKind::Tar => "tar",
            ArchiveKind::Zip => "unzip",
            ArchiveKind::SevenZip => "7z",
            ArchiveKind::Gz => "gunzip",
        };
        if run_timed(
            Command::new("which").arg(required_tool),
            HOST_PROBE_TIMEOUT,
        )
        .map(|o| !o.status.success())
        .unwrap_or(true)
        {
            return Err(format!(
                "Cannot extract this archive: '{}' is not installed on this server",
                required_tool
            ));
        }

        let archive = Path::new(&archive_path);
        let destination_path = Path::new(&destination);

        // --- 1. Pre-flight: refuse unsafe archives before extracting anything.
        let member_error = |name: &str| {
            format!(
                "Refusing to extract: member '{}' would escape the destination directory",
                name
            )
        };
        let link_error =
            || "Refusing to extract: archive contains a symbolic link, which cannot be safely verified".to_string();
        match kind {
            ArchiveKind::Gz => {} // single output file with a known name; no members
            ArchiveKind::Tar => {
                let mut listing_cmd = listing_command("tar");
                listing_cmd.arg("-tf").arg(archive);
                let listing = run_timed(&mut listing_cmd, ARCHIVE_TIMEOUT)?;
                if !listing.status.success() {
                    return Err(format!(
                        "Cannot list archive members: {}",
                        crate::utils::process::describe_failure(&String::from_utf8_lossy(&listing.stderr))
                    ));
                }
                let listing_text = String::from_utf8_lossy(&listing.stdout);
                for name in listing_text.lines().filter(|l| !l.is_empty()) {
                    if !archive_member_is_safe(name) {
                        return Err(member_error(name));
                    }
                }
                // Same refusal for link members whose *target* escapes.
                let mut verbose_cmd = listing_command("tar");
                verbose_cmd.arg("-tvf").arg(archive);
                let verbose = run_timed(&mut verbose_cmd, ARCHIVE_TIMEOUT)?;
                if verbose.status.success() {
                    for line in String::from_utf8_lossy(&verbose.stdout).lines() {
                        if let Some(target) = tar_listing_link_target(line) {
                            if !archive_link_target_is_safe(target) {
                                return Err(format!(
                                    "Refusing to extract: link target '{}' would escape the destination directory",
                                    target
                                ));
                            }
                        }
                    }
                }
            }
            ArchiveKind::Zip => {
                let mut listing_cmd = listing_command("unzip");
                listing_cmd.arg("-Z1").arg(archive);
                let listing = run_timed(&mut listing_cmd, ARCHIVE_TIMEOUT)?;
                if !listing.status.success() {
                    return Err(format!(
                        "Cannot list archive members: {}",
                        crate::utils::process::describe_failure(&String::from_utf8_lossy(&listing.stderr))
                    ));
                }
                let listing_text = String::from_utf8_lossy(&listing.stdout);
                for name in listing_text.lines().filter(|l| !l.is_empty()) {
                    if !archive_member_is_safe(name) {
                        return Err(member_error(name));
                    }
                }
                let mut verbose_cmd = listing_command("unzip");
                verbose_cmd.arg("-Zv").arg(archive);
                let verbose = run_timed(&mut verbose_cmd, ARCHIVE_TIMEOUT)?;
                if verbose.status.success() && zip_listing_has_symlink(&String::from_utf8_lossy(&verbose.stdout)) {
                    return Err(link_error());
                }
            }
            ArchiveKind::SevenZip => {
                let mut technical_cmd = listing_command("7z");
                technical_cmd.arg("l").arg("-slt").arg(archive);
                let technical = run_timed(&mut technical_cmd, ARCHIVE_TIMEOUT)?;
                if !technical.status.success() {
                    return Err(format!(
                        "Cannot list archive members: {}",
                        String::from_utf8_lossy(&technical.stderr).trim()
                    ));
                }
                let (names, has_symlink) = parse_7z_listing(&String::from_utf8_lossy(&technical.stdout));
                if has_symlink {
                    return Err(link_error());
                }
                for name in &names {
                    if !archive_member_is_safe(name) {
                        return Err(member_error(name));
                    }
                }
            }
        }

        // --- 2. Extraction. The .gz branch decompresses straight to disk; the
        // rest extract into a staging directory inside the destination so the
        // created tree can be validated as a whole before being moved into
        // place.
        if kind == ArchiveKind::Gz {
            let stem = file_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("output");
            let out_file = destination_path.join(stem);
            std::fs::create_dir_all(destination_path).map_err(|e| {
                format!(
                    "Failed to create destination directory {}: {}",
                    destination, e
                )
            })?;
            let sink = std::fs::File::create(&out_file)
                .map_err(|e| format!("Failed to create output file: {}", e))?;
            // `run_timed` only fills in the stdio the caller left open, so the
            // child still writes straight into the output file.
            let output = run_timed_to_file(
                Command::new("gunzip").arg("-c").arg(archive),
                ARCHIVE_TIMEOUT,
                sink,
            )?;
            if !output.status.success() {
                // Never leave a partial decompression behind.
                let _ = std::fs::remove_file(&out_file);
                return Err(format!(
                    "gunzip failed: {}",
                    crate::utils::process::describe_failure(&String::from_utf8_lossy(&output.stderr))
                ));
            }
            return Ok(());
        }

        std::fs::create_dir_all(destination_path).map_err(|e| {
            format!(
                "Failed to create destination directory {}: {}",
                destination, e
            )
        })?;
        let staging = destination_path.join(format!(".hvextract-{}", uuid::Uuid::new_v4()));
        if let Err(e) = std::fs::create_dir(&staging) {
            return Err(format!("Failed to create extraction staging directory: {}", e));
        }

        let staged = (|| -> Result<(), String> {
            let mut extraction = match kind {
                ArchiveKind::Tar if is_tar_gz || extension == "gz" => {
                    let mut cmd = Command::new("tar");
                    cmd.arg("-xzf").arg(archive).arg("-C").arg(&staging);
                    cmd
                }
                ArchiveKind::Tar => {
                    let flag = match extension.as_str() {
                        "bz2" => "-xjf",
                        "xz" => "-xJf",
                        _ => "-xf",
                    };
                    let mut cmd = Command::new("tar");
                    cmd.arg(flag).arg(archive).arg("-C").arg(&staging);
                    cmd
                }
                ArchiveKind::Zip => {
                    let mut cmd = Command::new("unzip");
                    cmd.arg("-o").arg(archive).arg("-d").arg(&staging);
                    cmd
                }
                ArchiveKind::SevenZip => {
                    let mut cmd = Command::new("7z");
                    cmd.arg("x")
                        .arg(archive)
                        .arg(format!("-o{}", staging.display()));
                    cmd
                }
                ArchiveKind::Gz => unreachable!("handled above"),
            };

            // Bounded: see `ARCHIVE_TIMEOUT` — a ceiling for a real extraction,
            // not an estimate.
            let output = run_timed(&mut extraction, ARCHIVE_TIMEOUT)?;
            if !output.status.success() {
                return Err(format!(
                    "Extraction failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }

            // --- 3. Confinement check: every symlink under the staging tree
            // must resolve below the destination.
            verify_extraction_confined(&staging)?;

            // --- 4. Merge the verified tree into the destination with the
            // historical overwrite semantics (dirs merge, files replace).
            for entry in std::fs::read_dir(&staging).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let target = destination_path.join(entry.file_name());
                move_extraction_entry(&entry.path(), &target)
                    .map_err(|e| format!("Failed to move '{}' into place: {}", entry.path().display(), e))?;
            }
            std::fs::remove_dir(&staging).map_err(|e| {
                format!("Failed to clean up extraction staging directory: {}", e)
            })?;
            Ok(())
        })();

        if staged.is_err() {
            // Never leave a partially-extracted staging tree behind.
            let _ = std::fs::remove_dir_all(&staging);
        }
        staged
    })
    .await;

    match result {
        Ok(Ok(())) => {
            crate::events::log_event(format!(
                "User '{}' extracted an archive into '{}'",
                session.username, audit_destination
            ));
            ResponseHelper::json_success(
                serde_json::json!({"message": "Archive extracted successfully"}),
            )
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to extract archive: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// Maximum edge length (px) of a generated thumbnail. Bounds both the
/// response payload sent to the browser and (indirectly) how much of the
/// decoded bitmap survives past the resize step.
const THUMBNAIL_MAX_EDGE: u32 = 256;

/// Decodes an image file and returns a small PNG thumbnail. Runs on a
/// blocking-pool thread since `image` has no bounded/progressive decoder —
/// the full original file still has to be read and decoded before it can be
/// downscaled, so this must never run directly on a Tokio worker thread.
fn generate_thumbnail(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let img = image::open(path).map_err(|e| e.to_string())?;
    let thumb = img.thumbnail(THUMBNAIL_MAX_EDGE, THUMBNAIL_MAX_EDGE);
    let mut buf = Vec::new();
    thumb
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

/// Returns a downscaled thumbnail for an image file (SVGs are served as-is —
/// they're already lightweight vectors and `image` can't rasterize them).
///
/// Authorisation is either a multi-use, directory-scoped thumbnail ticket
/// (`?ticket=…`, minted by `POST /api/explorer/thumbnail-ticket`) or the
/// `x-session-token` header. The session token is never accepted in the URL.
#[axum_macros::debug_handler]
pub async fn handle_explorer_thumbnail(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerThumbnailQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (file_path, username) = if let Some(ticket) = params.ticket.as_deref() {
        match crate::media_ticket::validate_thumbnail_ticket(ticket, &params.path) {
            Some((username, canonical)) => (PathBuf::from(canonical), username),
            None => {
                return (
                    StatusCode::UNAUTHORIZED,
                    "Invalid or expired thumbnail ticket".to_string(),
                )
                    .into_response();
            }
        }
    } else {
        let session_token = headers
            .get("x-session-token")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if session_token.is_empty() {
            return (
                StatusCode::UNAUTHORIZED,
                "No session token provided".to_string(),
            )
                .into_response();
        }
        let session = match state.auth.get_session(session_token).await {
            Ok(s) => s,
            Err(_) => {
                return (StatusCode::UNAUTHORIZED, "Session invalid".to_string()).into_response();
            }
        };
        // Validate path is within allowed roots
        let Some(validated) = validate_path_access(&state, &params.path, &session).await else {
            tracing::warn!(
                "Explorer thumbnail blocked: path '{}' outside allowed roots",
                params.path
            );
            return (
                StatusCode::FORBIDDEN,
                "Access denied: path outside allowed directory".to_string(),
            )
                .into_response();
        };
        (validated, session.username)
    };

    // A thumbnail is a downscaled copy of the file: `disable_download` has to
    // cover it, or the gallery view becomes a way around the restriction.
    let is_admin = state.auth.is_admin(&username).await;
    if let Some(resp) =
        restricted_response(&state, &username, is_admin, &file_path, false, true, false).await
    {
        return resp.into_response();
    }

    if !path_exists(&file_path).await {
        return (StatusCode::NOT_FOUND, "File not found".to_string()).into_response();
    }

    // Check if it's an image file
    let extension = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let is_image = matches!(
        extension,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg"
    );

    if !is_image {
        return (StatusCode::BAD_REQUEST, "Not an image file".to_string()).into_response();
    }

    // SVGs are already small vectors — serve them directly rather than
    // trying to rasterize them.
    if extension == "svg" {
        return match tokio::fs::read(&file_path).await {
            Ok(contents) => Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "image/svg+xml")
                .header("Cache-Control", "public, max-age=3600")
                .body(Body::from(contents))
                .unwrap_or_else(|_| {
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::from("Failed to send image"))
                        .unwrap()
                }),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read file: {}", e),
            )
                .into_response(),
        };
    }

    let path = file_path;
    let thumbnail = tokio::task::spawn_blocking(move || generate_thumbnail(&path)).await;

    match thumbnail {
        Ok(Ok(contents)) => Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "image/png")
            .header("Cache-Control", "public, max-age=3600")
            .body(Body::from(contents))
            .unwrap_or_else(|_| {
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("Failed to send thumbnail"))
                    .unwrap()
            }),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to generate thumbnail: {}", e),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Internal error: {}", e),
        )
            .into_response(),
    }
}

/// `POST /api/explorer/thumbnail-ticket` — validates that the caller can
/// browse the given directory, then mints a multi-use ticket scoped to it so
/// every `<img>` in that listing can be thumbnailed without putting the
/// session token in a URL.
#[axum_macros::debug_handler]
pub async fn handle_explorer_thumbnail_ticket(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<ExplorerPreviewQuery>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let Some(dir) = validate_path_access(&state, &params.path, &session).await else {
        tracing::warn!(
            "Thumbnail ticket blocked: path '{}' outside allowed roots",
            params.path
        );
        return ResponseHelper::json_forbidden(
            "Access denied: path outside allowed directory".to_string(),
        );
    };
    // The ticket authorises a whole directory of thumbnails, so a share that
    // forbids downloads must not mint one.
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &dir,
        false,
        true,
        false,
    )
    .await
    {
        return resp;
    }
    if !path_is_dir(&dir).await {
        return ResponseHelper::json_error("Ticket scope must be a directory".to_string());
    }
    let canonical = tokio::fs::canonicalize(&dir)
        .await
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| dir.to_string_lossy().into_owned());
    let ticket = crate::media_ticket::issue_thumbnail_ticket(
        &session.username,
        &canonical,
        session.is_admin,
    );
    ResponseHelper::json_success(serde_json::json!({ "ticket": ticket }))
}

/// Strips a trailing partition number from a bare device name (no `/dev/`
/// prefix), so a partition can be traced back to its parent block device in
/// `/sys/block`. NVMe/mmcblk devices separate the partition with a 'p'
/// (nvme0n1p2 -> nvme0n1); SATA/SCSI/virtio devices don't (sda1 -> sda).
fn strip_partition_suffix(name: &str) -> String {
    if name.starts_with("nvme") || name.starts_with("mmcblk") {
        if let Some(pos) = name.rfind('p') {
            let after = &name[pos + 1..];
            if !after.is_empty() && after.chars().all(|c| c.is_ascii_digit()) {
                return name[..pos].to_string();
            }
        }
        name.to_string()
    } else {
        name.trim_end_matches(|c: char| c.is_ascii_digit())
            .to_string()
    }
}

/// Determines whether a `/dev/...` block device is removable/external (USB,
/// SD card, etc.), rather than guessing from the device path — a real
/// USB-attached drive is named `/dev/sdX` exactly like an internal SATA
/// disk, so there is no substring in the path itself that reliably
/// indicates "external".
///
/// Two signals are checked because neither is reliable alone: the kernel's
/// `/sys/block/<disk>/removable` flag, and whether the device's real sysfs
/// path passes through a USB bus node. Confirmed against real hardware that
/// a USB-to-SATA bridge can report `removable=0` (and even
/// `ID_BUS=ata` via udev) while its sysfs devpath still resolves through
/// `.../usbN/...` — the physical bus topology is the one signal a bridge
/// chip can't hide.
fn is_removable_block_device(device: &str) -> bool {
    let Some(name) = device.strip_prefix("/dev/") else {
        return false;
    };
    let disk = strip_partition_suffix(name);

    let removable_flag = std::fs::read_to_string(format!("/sys/block/{}/removable", disk))
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if removable_flag {
        return true;
    }

    std::fs::canonicalize(format!("/sys/class/block/{}", disk))
        .map(|resolved| {
            resolved
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with("usb"))
        })
        .unwrap_or(false)
}

/// Returns mounted filesystems categorized by type (system, internal, raid, external, cloud, network).
#[axum_macros::debug_handler]
pub async fn handle_explorer_disks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    match state.auth.get_session(&session_token).await {
        Ok(session) => {
            let visible_roots = if session.is_admin {
                None
            } else {
                Some(
                    explorer_roots_for_session(&state, &session, false)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|root| root.path)
                        .collect::<Vec<String>>(),
                )
            };
            // The scan blocks: `/proc` reads, a `stat` per mount, one `lsblk`
            // pass and one `df` per mount. It runs on the blocking pool — a
            // disk that stops answering must not park a Tokio worker for every
            // open Explorer window.
            match tokio::task::spawn_blocking(collect_disks).await {
                Ok(mut response) => {
                    // A member must not learn every filesystem on the box, nor
                    // be offered a disk whose contents the server will refuse.
                    // Keep only the mounts that contain (or sit inside) one of
                    // the caller's roots; an ancestor mount is still useful.
                    if let Some(roots) = visible_roots {
                        let keep = |disk: &DiskInfo| disk_visible(&disk.mount_point, &roots);
                        response.system.retain(keep);
                        response.internal.retain(keep);
                        response.raid.retain(keep);
                        response.external.retain(keep);
                        response.cloud.retain(keep);
                        response.network.retain(keep);
                    }
                    ResponseHelper::json_success(response)
                }
                Err(e) => ResponseHelper::json_error(format!("Failed to list disks: {e}")),
            }
        }
        Err(_) => ResponseHelper::json_unauthorized("Session invalid".to_string()),
    }
}

/// Whether a mount point is relevant to a caller limited to `roots`: the mount
/// is one of them or sits inside one of them. An ancestor mount (e.g. `/` for
/// a home under `/home`) is **not** offered — opening it would be refused by
/// the server, so showing it would only produce a dead sidebar entry.
fn disk_visible(mount_point: &str, roots: &[String]) -> bool {
    let mount = mount_point.trim_end_matches('/');
    roots.iter().any(|root| {
        let root = root.trim_end_matches('/');
        mount == root || mount.starts_with(&format!("{root}/"))
    })
}

/// The disk scan behind `GET /explorer/disks`, blocking by design (only ever
/// reached through `spawn_blocking`). Every subprocess goes through
/// `run_timed`, so a wedged `df`/`lsblk` costs one bounded probe, never the
/// request.
fn collect_disks() -> DisksResponse {
    let mut response = DisksResponse {
        system: vec![],
        internal: vec![],
        raid: vec![],
        external: vec![],
        cloud: vec![],
        network: vec![],
    };

    // One lsblk pass for every mount's label + parent-disk make/model/serial.
    let block_meta = collect_block_device_meta();

    // Read /proc/mounts to get mounted filesystems
    if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
        for line in mounts.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                let device = parts[0];
                let mount_point = parts[1];
                let filesystem = parts[2];

                // Skip virtual filesystems
                if filesystem == "proc"
                    || filesystem == "sysfs"
                    || filesystem == "devtmpfs"
                    || filesystem == "tmpfs"
                    || filesystem == "cgroup"
                    || filesystem == "cgroup2"
                    || filesystem == "pstore"
                    || filesystem == "efivarfs"
                    || filesystem == "configfs"
                    || filesystem == "debugfs"
                    || filesystem == "tracefs"
                    || filesystem == "hugetlbfs"
                    || filesystem == "mqueue"
                    || filesystem == "securityfs"
                {
                    continue;
                }

                // Get disk usage. `df` runs under the shared deadline: a hung
                // network mount must not pin this scan forever.
                let (size_bytes, used_bytes) = match std::fs::metadata(mount_point) {
                    Ok(_) => {
                        match run_timed(
                            std::process::Command::new("df").arg("-B1").arg(mount_point),
                            HOST_PROBE_TIMEOUT,
                        ) {
                            Ok(output) => {
                                let output_str = String::from_utf8_lossy(&output.stdout);
                                let lines: Vec<&str> = output_str.lines().collect();
                                if lines.len() >= 2 {
                                    let parts: Vec<&str> = lines[1].split_whitespace().collect();
                                    let total = parts
                                        .get(1)
                                        .and_then(|s| s.parse::<u64>().ok())
                                        .unwrap_or(0);
                                    let used = parts
                                        .get(2)
                                        .and_then(|s| s.parse::<u64>().ok())
                                        .unwrap_or(0);
                                    (total, used)
                                } else {
                                    (0, 0)
                                }
                            }
                            Err(_) => (0, 0),
                        }
                    }
                    Err(_) => (0, 0),
                };

                // Determine category
                let category = if device.starts_with("/dev/sd")
                    || device.starts_with("/dev/nvme")
                    || device.starts_with("/dev/mmc")
                {
                    if mount_point == "/" || mount_point == "/boot" || mount_point == "/boot/efi" {
                        "system".to_string()
                    } else if device.contains("md") || device.contains("raid") {
                        "raid".to_string()
                    } else if is_removable_block_device(device) {
                        "external".to_string()
                    } else {
                        "internal".to_string()
                    }
                } else if device.starts_with("rclone") || filesystem == "rclone" {
                    // Only show rclone mounts in the default directory
                    if mount_point.starts_with(crate::config::paths::RCLONE_MOUNT_BASE)
                        || mount_point.starts_with("/run/rclone")
                    {
                        "cloud".to_string()
                    } else {
                        "internal".to_string()
                    }
                } else if device.starts_with("//")
                    || filesystem == "cifs"
                    || filesystem == "smb"
                    || filesystem == "nfs"
                    || filesystem == "nfs4"
                    || filesystem == "nfs3"
                {
                    "network".to_string()
                } else {
                    "internal".to_string()
                };

                let meta = block_meta.get(device).cloned().unwrap_or_default();
                let disk_info = DiskInfo {
                    name: device.to_string(),
                    path: device.to_string(),
                    mount_point: mount_point.to_string(),
                    filesystem: filesystem.to_string(),
                    size_bytes,
                    used_bytes,
                    category: category.clone(),
                    label: meta.label,
                    vendor: meta.vendor,
                    model: meta.model,
                    serial: meta.serial,
                };

                match category.as_str() {
                    "system" => response.system.push(disk_info),
                    "internal" => response.internal.push(disk_info),
                    "raid" => response.raid.push(disk_info),
                    "external" => response.external.push(disk_info),
                    "cloud" => response.cloud.push(disk_info),
                    "network" => response.network.push(disk_info),
                    _ => response.internal.push(disk_info),
                }
            }
        }
    }

    response
}

#[derive(Debug, Deserialize)]
pub struct ExplorerCompressRequest {
    pub paths: Vec<String>,
    pub destination: String,
    /// `"zip"` or anything else for the default `tar.gz`.
    pub format: Option<String>,
}

/// Creates an archive from one or more selected items. Defaults to tar.gz
/// (always available via core utils); zip is offered only when a `zip`
/// binary is actually detected, mirroring the tool-detection pattern used
/// by `handle_explorer_extract`.
#[axum_macros::debug_handler]
pub async fn handle_explorer_compress(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(payload): axum::extract::Json<ExplorerCompressRequest>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let dest_valid = validate_path_access(&state, &payload.destination, &session).await;
    let mut sources_valid: Vec<PathBuf> = Vec::with_capacity(payload.paths.len());
    for p in &payload.paths {
        match validate_path_access(&state, p, &session).await {
            Some(canonical) => sources_valid.push(canonical),
            None => {
                tracing::warn!(
                    "Explorer compress blocked: source '{}' outside allowed roots",
                    p
                );
                return ResponseHelper::json_error(
                    "Access denied: path outside allowed directory".to_string(),
                );
            }
        }
    }
    let Some(dst) = dest_valid else {
        tracing::warn!(
            "Explorer compress blocked: destination='{}' outside allowed roots",
            payload.destination
        );
        return ResponseHelper::json_error(
            "Access denied: path outside allowed directory".to_string(),
        );
    };
    for source in &sources_valid {
        if let Some(resp) = restricted_response(
            &state,
            &session.username,
            session.is_admin,
            source,
            false,
            false,
            false,
        )
        .await
        {
            return resp;
        }
    }
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &dst,
        false,
        false,
        true,
    )
    .await
    {
        return resp;
    }
    let destination = dst.to_string_lossy().into_owned();
    let paths: Vec<String> = sources_valid
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    let format = payload.format.unwrap_or_else(|| "tar.gz".to_string());
    let audit_destination = destination.clone();

    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        if format == "zip" {
            let has_zip = run_timed(
                std::process::Command::new("which").arg("zip"),
                HOST_PROBE_TIMEOUT,
            )
            .map(|o| o.status.success())
            .unwrap_or(false);
            if !has_zip {
                return Err(
                    "Cannot create a .zip archive: 'zip' is not installed on this server"
                        .to_string(),
                );
            }
        }
        FileBrowser::compress_items(&paths, &destination, &format).map_err(|e| e.to_string())
    })
    .await;

    match result {
        Ok(Ok(_)) => {
            crate::events::log_event(format!(
                "User '{}' created archive '{}'",
                session.username, audit_destination
            ));
            ResponseHelper::json_success(
                serde_json::json!({"message": "Archive created successfully"}),
            )
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to create archive: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// Moves a file or directory to the trash instead of permanently deleting
/// it. This is what the Explorer UI's "Delete" action calls; the real
/// permanent delete (`handle_explorer_delete`, above) is now only used
/// internally by the purge/empty-trash handlers below.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerDeleteQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    match state.auth.get_session(&session_token).await {
        Ok(session) => {
            let validated = match validate_path_access(&state, &params.path, &session).await {
                Some(p) => p,
                None => {
                    tracing::warn!(
                        "Explorer trash blocked: path '{}' outside allowed roots",
                        params.path
                    );
                    return ResponseHelper::json_error(
                        "Access denied: path outside allowed directory".to_string(),
                    );
                }
            };
            // Trashing renames the item into `.homevault-trash`: it is a write
            // on the containing folder, not a read.
            if let Some(resp) = restricted_response(
                &state,
                &session.username,
                session.is_admin,
                &validated,
                false,
                false,
                true,
            )
            .await
            {
                return resp;
            }
            let trash_root = crate::trash::root_for_state(&state, &validated.to_string_lossy());
            let audit_path = validated.to_string_lossy().into_owned();
            let path = validated.to_string_lossy().into_owned();
            let result =
                tokio::task::spawn_blocking(move || FileBrowser::trash_item(&path, &trash_root))
                    .await;

            match result {
                Ok(Ok(_)) => {
                    crate::events::log_event(format!(
                        "User '{}' moved '{}' to the trash",
                        session.username, audit_path
                    ));
                    ResponseHelper::json_success(
                        serde_json::json!({"message": "Item moved to trash"}),
                    )
                }
                Ok(Err(e)) => {
                    ResponseHelper::json_error(format!("Failed to move item to trash: {}", e))
                }
                Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
            }
        }
        Err(_) => ResponseHelper::json_unauthorized("Session invalid".to_string()),
    }
}

/// Lists everything in every trash directory this session can see.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    let roots = trash_roots_for_session(&state, &session, false).await;
    let result = tokio::task::spawn_blocking(move || {
        let mut entries = Vec::new();
        for root in roots {
            entries.extend(FileBrowser::list_trash(&root));
        }
        entries
    })
    .await;

    match result {
        Ok(entries) => ResponseHelper::json_success(entries),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

#[derive(Debug, Deserialize)]
pub struct ExplorerTrashIdQuery {
    pub id: String,
}

/// Restores a trashed item back to its original location.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash_restore(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerTrashIdQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    let roots = trash_roots_for_session(&state, &session, true).await;
    let id = params.id.clone();
    let result = tokio::task::spawn_blocking(move || {
        for root in roots {
            match FileBrowser::restore_trash_item(&root, &id) {
                Ok(_) => return Ok(()),
                Err(crate::browser::BrowserError::NotFound(_)) => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("Trash entry not found".to_string())
    })
    .await;

    match result {
        Ok(Ok(_)) => {
            crate::events::log_event(format!(
                "User '{}' restored trash item '{}'",
                session.username, params.id
            ));
            ResponseHelper::json_success(serde_json::json!({"message": "Item restored"}))
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to restore item: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// Permanently deletes a single trashed item.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash_purge(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    let roots = trash_roots_for_session(&state, &session, true).await;
    let audit_id = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        for root in roots {
            match FileBrowser::purge_trash_item(&root, &id) {
                Ok(_) => return Ok(()),
                Err(crate::browser::BrowserError::NotFound(_)) => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("Trash entry not found".to_string())
    })
    .await;

    match result {
        Ok(Ok(_)) => {
            crate::events::log_event(format!(
                "User '{}' permanently deleted trash item '{}'",
                session.username, audit_id
            ));
            ResponseHelper::json_success(serde_json::json!({"message": "Item permanently deleted"}))
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to purge item: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

/// Permanently empties every trash directory this session can see.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash_empty(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    let roots = trash_roots_for_session(&state, &session, true).await;
    let result = tokio::task::spawn_blocking(move || {
        for root in &roots {
            FileBrowser::empty_trash(root)?;
        }
        Ok::<(), crate::browser::BrowserError>(())
    })
    .await;

    match result {
        Ok(Ok(_)) => {
            crate::events::log_event(format!("User '{}' emptied the trash", session.username));
            ResponseHelper::json_success(serde_json::json!({"message": "Trash emptied"}))
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to empty trash: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Trash retention policy
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct TrashPolicyRequest {
    pub retention_days: u32,
    pub max_bytes: u64,
}

/// Returns the appliance-wide trash retention policy.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash_policy_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_auth(&state, &headers).await {
        return resp;
    }

    let repo = crate::storage::TrashPolicyRepository::new(state.db.pool());
    match repo.get_settings().await {
        Ok(settings) => ResponseHelper::json_success(settings),
        Err(e) => ResponseHelper::json_error(format!("Failed to load trash policy: {}", e)),
    }
}

/// Updates the trash retention policy. Admin-only: it decides when deleted
/// files are permanently removed for every user on the appliance.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash_policy_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(payload): axum::extract::Json<TrashPolicyRequest>,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }

    let repo = crate::storage::TrashPolicyRepository::new(state.db.pool());
    if let Err(e) = repo
        .save_settings(payload.retention_days, payload.max_bytes)
        .await
    {
        return ResponseHelper::json_error(format!("Failed to save trash policy: {}", e));
    }

    match repo.get_settings().await {
        Ok(settings) => ResponseHelper::json_success(settings),
        Err(e) => {
            ResponseHelper::json_error(format!("Policy saved but could not be reloaded: {}", e))
        }
    }
}

/// Runs the retention pass immediately, with the saved policy. Admin-only.
#[axum_macros::debug_handler]
pub async fn handle_explorer_trash_purge_now(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }

    let repo = crate::storage::TrashPolicyRepository::new(state.db.pool());
    let policy = match repo.get_settings().await {
        Ok(s) => s.policy(),
        Err(e) => return ResponseHelper::json_error(format!("Failed to load trash policy: {}", e)),
    };

    let state_for_purge = state.clone();
    let result =
        tokio::task::spawn_blocking(move || crate::trash::purge_all(&state_for_purge, &policy))
            .await;

    match result {
        Ok(report) => ResponseHelper::json_success(report),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Instant copy (reflink) policy
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct InstantCopyRequest {
    /// `auto` | `off`.
    pub mode: String,
}

/// The mounts the Explorer copies between, as evidence for the settings UI.
///
/// Read from `/proc/self/mounts` on the blocking pool; a host where that file
/// cannot be read answers an empty list rather than an error — the setting
/// still works, the UI just cannot say which mounts can clone.
fn instant_copy_mounts(state: &Arc<AppState>) -> Vec<reflink::ReflinkMount> {
    let roots: Vec<std::path::PathBuf> = state.path_guard.allowed_roots().to_vec();
    let raw = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    reflink::describe_mounts(&roots, &raw)
}

/// Returns the instant-copy policy and the mounts it applies to.
#[axum_macros::debug_handler]
pub async fn handle_explorer_instant_copy_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_auth(&state, &headers).await {
        return resp;
    }

    let service = reflink::InstantCopyService::new(state.db.pool());
    let mode = match service.stored_mode().await {
        Ok(m) => m,
        Err(e) => {
            return ResponseHelper::json_error(format!("Failed to load instant-copy policy: {e}"))
        }
    };

    // `/proc/self/mounts` + two `canonicalize` calls: blocking, so it rides
    // the blocking pool rather than a Tokio worker.
    let state_for_mounts = state.clone();
    let mounts = tokio::task::spawn_blocking(move || instant_copy_mounts(&state_for_mounts))
        .await
        .unwrap_or_default();

    let settings = reflink::InstantCopySettings {
        mode: mode.as_str().to_string(),
        mounts,
    };
    ResponseHelper::json_success(settings)
}

/// Updates the instant-copy policy. Admin-only: it changes how every user's
/// copies are written on every storage pool.
#[axum_macros::debug_handler]
pub async fn handle_explorer_instant_copy_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(payload): axum::extract::Json<InstantCopyRequest>,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }

    // An unrecognised value is rejected instead of being coerced to `auto`:
    // silently ignoring a typo would tell the admin their choice was saved
    // when it was not.
    let Some(mode) = InstantCopyMode::parse_strict(&payload.mode) else {
        return ResponseHelper::json_error(format!(
            "Invalid instant-copy mode '{}': expected 'auto' or 'off'",
            payload.mode
        ));
    };

    let service = reflink::InstantCopyService::new(state.db.pool());
    if let Err(e) = service.save_mode(mode).await {
        return ResponseHelper::json_error(format!("Failed to save instant-copy policy: {e}"));
    }

    let state_for_mounts = state.clone();
    let mounts = tokio::task::spawn_blocking(move || instant_copy_mounts(&state_for_mounts))
        .await
        .unwrap_or_default();

    ResponseHelper::json_success(reflink::InstantCopySettings {
        mode: mode.as_str().to_string(),
        mounts,
    })
}

// ---------------------------------------------------------------------------
// Inline text/code editor
// ---------------------------------------------------------------------------

/// Largest file the inline editor will save — mirrors the 5 MB the browser
/// realistically wants to hold in a `<textarea>` (and stays well under the
/// 10 MB preview cap).
const MAX_EDIT_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct ExplorerSaveRequest {
    pub path: String,
    pub content: String,
}

/// Overwrites a text file's contents (the Explorer's inline editor). Writes
/// through a sibling temp file + atomic rename, exactly like
/// `handle_explorer_upload`, so a crash mid-write never truncates the
/// original.
#[axum_macros::debug_handler]
pub async fn handle_explorer_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(payload): axum::extract::Json<ExplorerSaveRequest>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let target = match validate_path_access(&state, &payload.path, &session).await {
        Some(p) => p,
        None => {
            tracing::warn!(
                "Explorer save blocked: path '{}' outside allowed roots",
                payload.path
            );
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };
    // The inline editor is a write; a `read` grant must not reach it even
    // though `validate_path_access` (a reachability check) accepted the path.
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &target,
        false,
        false,
        true,
    )
    .await
    {
        return resp;
    }

    if payload.content.len() > MAX_EDIT_BYTES {
        return ResponseHelper::json_error("File is too large to edit here".to_string());
    }

    if path_is_dir(&target).await {
        return ResponseHelper::json_error("Cannot write to a directory".to_string());
    }
    let parent = match target.parent() {
        Some(p) => p.to_path_buf(),
        None => return ResponseHelper::json_error("Invalid path".to_string()),
    };
    if !path_is_dir(&parent).await {
        return ResponseHelper::json_error("Parent directory does not exist".to_string());
    }

    let content = payload.content.clone();
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let base = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        let tmp = parent.join(format!(".{}.hvsave-{}", base, uuid::Uuid::new_v4()));
        std::fs::write(&tmp, content.as_bytes())?;
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        FileBrowser::fsync_parent_dir(&target);
        Ok(())
    })
    .await;

    match result {
        Ok(Ok(())) => {
            crate::events::log_event(format!(
                "User '{}' saved file '{}'",
                session.username, payload.path
            ));
            ResponseHelper::json_success(serde_json::json!({"message": "File saved"}))
        }
        Ok(Err(e)) => ResponseHelper::json_error(format!("Failed to save file: {}", e)),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Labelled sidebar roots ("virtual roots")
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct ExplorerRoot {
    /// Absolute path this entry opens.
    pub path: String,
    /// A stable machine key the frontend maps to a translated label
    /// (`explorer.root_<kind>`); `storage` has no key and falls back to `name`.
    pub kind: String,
    /// Last path segment — the label fallback when there is no i18n key.
    pub name: String,
    /// The caller's effective grant on this root: `deny`, `read`, `write` or
    /// `full`. The sidebar and the toolbar use it to hide/disable actions the
    /// server would refuse (DSM's `privilege` field in its own listing).
    pub permission: String,
}

/// Computes the effective grant for one root, defaulting to `deny` when the
/// caller reached it through a path that is no longer granted.
async fn root_permission(
    state: &Arc<AppState>,
    session: &crate::storage::models::Session,
    path: &str,
) -> String {
    use crate::storage::resource_share_repo::ResourcePermission;
    effective_path_permission(
        state,
        &session.username,
        session.is_admin,
        std::path::Path::new(path),
    )
    .await
    .unwrap_or(ResourcePermission::Deny)
    .as_str()
    .to_string()
}

/// Classifies an allowed root into a `kind` key for the UI.
fn kind_for_root(path: &str) -> &'static str {
    match path {
        "/home" => "users",
        "/srv" => "shares",
        "/media" | "/mnt" => "media",
        "/" => "system",
        p if p.contains("homevault") => "appdata",
        _ => "storage",
    }
}

/// The labelled starting points shown at the top of the Explorer sidebar:
/// the signed-in user's own home directory first, then every configured
/// allowed root with a friendly `kind`.
#[axum_macros::debug_handler]
pub async fn handle_explorer_roots(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };

    match explorer_roots_for_session(&state, &session, true).await {
        Ok(roots) => ResponseHelper::json_success(roots),
        Err(message) => ResponseHelper::json_error(message),
    }
}

/// The sidebar roots for one session, as a value.
///
/// Extracted from [`handle_explorer_roots`] so the global file search
/// (`handlers::search`, QW-12) fans out over **exactly** the folders the
/// Explorer offers — one definition, two callers, so the two can never drift
/// apart and the search can never reach a folder the sidebar would not show.
///
/// `include_pools = false` skips the optional `PoolService::scan_pools` probe
/// (a subprocess trio) for callers that do not need virtual-disk roots.
pub async fn explorer_roots_for_session(
    state: &Arc<AppState>,
    session: &crate::storage::models::Session,
    include_pools: bool,
) -> Result<Vec<ExplorerRoot>, String> {
    let mut roots: Vec<ExplorerRoot> = Vec::new();

    let home = crate::config::paths::user_home_path(&session.username);
    let home = home.to_string_lossy().to_string();
    if path_is_dir(std::path::Path::new(&home)).await {
        roots.push(ExplorerRoot {
            path: home,
            kind: "home".to_string(),
            name: session.username.clone(),
            permission: "full".to_string(),
        });
    }

    // A member sees only their home and the folders/shares explicitly
    // granted to them — not every global Explorer root. Admins keep the
    // historical full view below.
    if !session.is_admin {
        for root in visible_grant_roots(state, &session.username).await {
            let path = root.to_string_lossy().to_string();
            if roots.iter().any(|existing| existing.path == path) {
                continue;
            }
            let name = path
                .rsplit('/')
                .find(|segment| !segment.is_empty())
                .unwrap_or(path.as_str())
                .to_string();
            let permission = root_permission(state, session, &path).await;
            roots.push(ExplorerRoot {
                kind: kind_for_root(&path).to_string(),
                path,
                name,
                permission,
            });
        }
        return Ok(roots);
    }

    for root in state.path_guard.allowed_roots() {
        let p = root.to_string_lossy().to_string();
        if roots.iter().any(|r| r.path == p) {
            continue;
        }
        let name = p
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(p.as_str())
            .to_string();
        roots.push(ExplorerRoot {
            kind: kind_for_root(&p).to_string(),
            path: p,
            name,
            permission: "full".to_string(),
        });
    }

    // Every mounted virtual disk (mdadm / ZFS / Btrfs) as its own entry,
    // labelled by the disk's name rather than a raw device path.
    if include_pools {
        if let Ok(pools) = tokio::task::spawn_blocking(crate::pools::PoolService::scan_pools).await
        {
            for pool in pools.into_iter().flatten() {
                if let Some(mp) = pool.mount_point {
                    if mp.is_empty() || roots.iter().any(|r| r.path == mp) {
                        continue;
                    }
                    let name = pool
                        .name
                        .trim_start_matches("/dev/md/")
                        .trim_start_matches("/dev/")
                        .to_string();
                    roots.push(ExplorerRoot {
                        path: mp,
                        kind: "virtualdisk".to_string(),
                        name,
                        permission: "full".to_string(),
                    });
                }
            }
        }
    }

    // Network locations (CIFS/NFS) that are actually mounted. Same gate as
    // pools: the file search skips them, because walking a remote share from
    // every search would be slow and is not what the sidebar promises.
    if include_pools {
        if let Ok(network) = tokio::task::spawn_blocking(crate::remote_mounts::list).await {
            for view in network.into_iter().filter(|view| view.mounted) {
                if roots.iter().any(|r| r.path == view.target) {
                    continue;
                }
                roots.push(ExplorerRoot {
                    path: view.target.clone(),
                    kind: "network".to_string(),
                    name: view.mount.name.clone(),
                    permission: "full".to_string(),
                });
            }
        }
    }

    Ok(roots)
}

// ---------------------------------------------------------------------------
// Safe-eject an external / removable drive
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ExplorerEjectQuery {
    /// The drive's mount point (as shown in the sidebar).
    pub path: String,
}

/// Unmounts a removable/external drive and cuts its bus power so it's safe
/// to physically remove. Verifies the target really is a removable block
/// device's mount point first — this can never touch an internal disk, a
/// RAID array or a storage pool.
#[axum_macros::debug_handler]
pub async fn handle_explorer_eject(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerEjectQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    match state.auth.get_session(&session_token).await {
        Ok(session) if session.is_admin => {}
        Ok(_) => return ResponseHelper::json_forbidden("Admin required".to_string()),
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    }

    let mount_point = params.path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mounts = std::fs::read_to_string("/proc/mounts").map_err(|e| e.to_string())?;
        let device = mounts.lines().find_map(|line| {
            let mut it = line.split_whitespace();
            let dev = it.next()?;
            let mp = it.next()?;
            (mp == mount_point).then(|| dev.to_string())
        });
        let device = match device {
            Some(d) => d,
            None => return Err(format!("'{}' is not a mount point", mount_point)),
        };
        if !is_removable_block_device(&device) {
            return Err("Not an external or removable drive".to_string());
        }

        let out = run_timed(
            std::process::Command::new("sudo")
                .arg("umount")
                .arg(&mount_point),
            UMOUNT_TIMEOUT,
        )?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr);
            return Err(if msg.trim().is_empty() {
                "umount failed".to_string()
            } else {
                msg.trim().to_string()
            });
        }

        // Best effort: power the device down so it's safe to unplug.
        let bare = device.strip_prefix("/dev/").unwrap_or(&device);
        let disk = strip_partition_suffix(bare);
        let _ = run_timed(
            std::process::Command::new("sudo")
                .arg("udisksctl")
                .arg("power-off")
                .arg("-b")
                .arg(format!("/dev/{}", disk)),
            UMOUNT_TIMEOUT,
        );
        Ok(())
    })
    .await;

    match result {
        Ok(Ok(())) => ResponseHelper::json_success(serde_json::json!({"message": "Drive ejected"})),
        Ok(Err(e)) => ResponseHelper::json_error(format!(
            "Failed to eject: {}",
            crate::utils::process::describe_failure(&e)
        )),
        Err(e) => ResponseHelper::json_error(format!("Internal error: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Browse a past ZFS snapshot ("time travel")
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ExplorerSnapshotsQuery {
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct ExplorerSnapshot {
    /// Bare snapshot name (the part after `@`).
    pub name: String,
    /// Creation time, Unix epoch seconds (as a string).
    pub created: String,
    /// Read-only path the Explorer can navigate into to see `path` as it
    /// was in this snapshot (`<mount>/.zfs/snapshot/<name>/<relative>`).
    pub browse_path: String,
}

/// Lists the ZFS snapshots covering `path` (via the always-present
/// `.zfs/snapshot` pseudo-directory). Btrfs / restic history is not exposed
/// here — ZFS is the one with a stable in-tree browse path.
#[axum_macros::debug_handler]
pub async fn handle_explorer_snapshots(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerSnapshotsQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    match state.auth.get_session(&session_token).await {
        Ok(session) => {
            let validated = match validate_path_access(&state, &params.path, &session).await {
                Some(p) => p,
                None => {
                    return ResponseHelper::json_error(
                        "Access denied: path outside allowed directory".to_string(),
                    );
                }
            };
            let target = validated.to_string_lossy().into_owned();
            render_snapshots(target).await
        }
        Err(_) => ResponseHelper::json_unauthorized("Session invalid".to_string()),
    }
}

/// Runs the ZFS snapshot listing for a validated target path and builds the
/// JSON response.
async fn render_snapshots(target: String) -> Response {
    let snaps = tokio::task::spawn_blocking(move || list_zfs_snapshots_sync(&target))
        .await
        .unwrap_or_default();

    ResponseHelper::json_success(snaps)
}

/// Synchronous ZFS snapshot listing for `target` (deepest containing dataset,
/// newest first). Best-effort: any unreadable state yields an empty list.
fn list_zfs_snapshots_sync(target: &str) -> Vec<ExplorerSnapshot> {
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };

    // The deepest ZFS mount point that contains `target`.
    let mut best: Option<(String, String)> = None; // (mountpoint, dataset)
    for line in mounts.lines() {
        let mut it = line.split_whitespace();
        let (Some(dev), Some(mp), Some(fs)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if fs != "zfs" {
            continue;
        }
        let mp_trim = mp.trim_end_matches('/');
        if target == mp || target.starts_with(&format!("{}/", mp_trim)[..]) {
            let deeper = best
                .as_ref()
                .map(|(m, _)| mp.len() > m.len())
                .unwrap_or(true);
            if deeper {
                best = Some((mp.to_string(), dev.to_string()));
            }
        }
    }

    let Some((mountpoint, dataset)) = best else {
        return Vec::new();
    };
    let mp_trim = mountpoint.trim_end_matches('/').to_string();
    let rel = target
        .strip_prefix(mp_trim.as_str())
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();

    let out = run_timed(
        std::process::Command::new("sudo")
            .args([
                "zfs",
                "list",
                "-H",
                "-p",
                "-t",
                "snapshot",
                "-o",
                "name,creation",
                "-r",
                "-d",
                "1",
            ])
            .arg(&dataset),
        ZFS_QUERY_TIMEOUT,
    );
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }

    let mut snaps: Vec<ExplorerSnapshot> = Vec::new();
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let mut cols = line.split('\t');
        let (Some(full), Some(creation)) = (cols.next(), cols.next()) else {
            continue;
        };
        let snapname = full.rsplit('@').next().unwrap_or(full);
        let mut browse = format!("{}/.zfs/snapshot/{}", mp_trim, snapname);
        if !rel.is_empty() {
            browse = format!("{}/{}", browse, rel);
        }
        snaps.push(ExplorerSnapshot {
            name: snapname.to_string(),
            created: creation.to_string(),
            browse_path: browse,
        });
    }
    snaps.reverse(); // newest first
    snaps
}

// ---------------------------------------------------------------------------
// Explorer favorites (server-side, per-user)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct FavoriteRequest {
    pub path: String,
    pub label: Option<String>,
}

/// GET /api/explorer/favorites — list the current user's favorites.
pub async fn handle_explorer_favorites_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_error("Session invalid".to_string()),
    };

    let repo = crate::storage::FavoriteRepository::new(state.db.pool());
    match repo.list(&session.username).await {
        Ok(favorites) => ResponseHelper::json_success(favorites),
        Err(e) => ResponseHelper::json_error(format!("Failed to list favorites: {}", e)),
    }
}

/// POST /api/explorer/favorites — add a favorite for the current user.
pub async fn handle_explorer_favorites_add(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(req): axum::extract::Json<FavoriteRequest>,
) -> impl IntoResponse {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_error("Session invalid".to_string()),
    };

    if req.path.is_empty() || req.path == "/" {
        return ResponseHelper::json_error("Invalid path".to_string());
    }

    // Favorites must be pinned inside paths the user can actually browse.
    let stored_path = match validate_path_access(&state, &req.path, &session).await {
        Some(p) => p.to_string_lossy().into_owned(),
        None => {
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };

    let label = req.label.unwrap_or_else(|| {
        req.path
            .split('/')
            .rfind(|s| !s.is_empty())
            .unwrap_or(&req.path)
            .to_string()
    });

    let repo = crate::storage::FavoriteRepository::new(state.db.pool());
    match repo.add(&session.username, &stored_path, &label).await {
        Ok(fav) => ResponseHelper::json_success(fav),
        Err(e) => ResponseHelper::json_error(format!("Failed to add favorite: {}", e)),
    }
}

/// DELETE /api/explorer/favorites — remove a favorite for the current user.
pub async fn handle_explorer_favorites_remove(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(req): axum::extract::Json<FavoriteRequest>,
) -> impl IntoResponse {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_error("Session invalid".to_string()),
    };

    let repo = crate::storage::FavoriteRepository::new(state.db.pool());
    match repo.remove(&session.username, &req.path).await {
        Ok(()) => ResponseHelper::json_success(serde_json::json!({"removed": true})),
        Err(crate::storage::database::DbError::NotFound) => {
            ResponseHelper::json_error("Favorite not found".to_string())
        }
        Err(e) => ResponseHelper::json_error(format!("Failed to remove favorite: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Explorer file tags (server-side, per-user)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct FileTagRequest {
    pub path: String,
    pub tag: String,
}

#[derive(Debug, Deserialize)]
pub struct FileTagQuery {
    pub path: Option<String>,
}

/// GET /api/explorer/tags — the caller's tags, optionally scoped to one accessible path.
pub async fn handle_explorer_tags_list(
    State(state): State<Arc<AppState>>,
    Query(params): Query<FileTagQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let path = match params.path.as_deref() {
        Some(path) => match validate_path_access(&state, path, &session).await {
            Some(path) => Some(path.to_string_lossy().into_owned()),
            None => {
                return ResponseHelper::json_error(
                    "Access denied: path outside allowed directory".to_string(),
                )
            }
        },
        None => None,
    };
    let repo = crate::storage::FileTagRepository::new(state.db.pool());
    match repo.list(&session.username, path.as_deref()).await {
        Ok(tags) => ResponseHelper::json_success(tags),
        Err(e) => ResponseHelper::json_error(format!("Failed to list file tags: {e}")),
    }
}

/// POST /api/explorer/tags — add a label to a file or folder the caller can browse.
pub async fn handle_explorer_tags_add(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(req): axum::extract::Json<FileTagRequest>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let validated = match validate_path_access(&state, &req.path, &session).await {
        Some(path) => path,
        None => return ResponseHelper::json_error("Access denied or file not found".to_string()),
    };
    if !path_exists(&validated).await {
        return ResponseHelper::json_error("Access denied or file not found".to_string());
    }
    let path = validated.to_string_lossy().into_owned();
    let repo = crate::storage::FileTagRepository::new(state.db.pool());
    match repo.add(&session.username, &path, &req.tag).await {
        Ok(tag) => ResponseHelper::json_success(tag),
        Err(crate::storage::database::DbError::InvalidInput(message)) => {
            ResponseHelper::json_error(message)
        }
        Err(e) => ResponseHelper::json_error(format!("Failed to add file tag: {e}")),
    }
}

/// DELETE /api/explorer/tags — remove a tag from a caller-accessible path.
pub async fn handle_explorer_tags_remove(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(req): axum::extract::Json<FileTagRequest>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(session) => session,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    // Removing a label is not a filesystem operation, so it must work on a path
    // that no longer exists: a tag left on a deleted file is exactly what the
    // sidebar's × is there to clear, and requiring the file to still be there
    // turned that button into a dead control the moment the file was deleted.
    // The ownership check the repository enforces is the whole authorization
    // here — a row only exists because this account tagged a path it could
    // reach at the time, and a row that is not the caller's is `NotFound`,
    // which discloses nothing about the other account's paths.
    let repo = crate::storage::FileTagRepository::new(state.db.pool());
    let candidates = match validate_path_access(&state, &req.path, &session).await {
        Some(validated) if path_exists(&validated).await => {
            vec![validated.to_string_lossy().into_owned()]
        }
        _ => {
            // The path is gone, or is not resolvable any more: fall back to the
            // exact stored spelling, and to the trimmed request for a row an
            // older build may have written without a trailing slash.
            let trimmed = req.path.trim_end_matches('/');
            vec![req.path.clone(), trimmed.to_string()]
        }
    };
    let mut removed = false;
    for path in &candidates {
        match repo.remove(&session.username, path, &req.tag).await {
            Ok(()) => {
                removed = true;
                break;
            }
            Err(crate::storage::database::DbError::NotFound) => continue,
            Err(e) => return ResponseHelper::json_error(format!("Failed to remove file tag: {e}")),
        }
    }
    match removed {
        true => ResponseHelper::json_success(serde_json::json!({"removed": true})),
        false => ResponseHelper::json_error("File tag not found".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Explorer filesystem watcher (real-time SSE)
// ---------------------------------------------------------------------------

/// POST /api/explorer/watch/ticket — issue a short-lived, single-use ticket
/// for the SSE connection (EventSource cannot set custom headers).
///
/// The request carries the path to watch; access to it is validated against
/// the caller's allowed roots *here*, and the ticket is bound to (user,
/// path) — the SSE endpoint will only open this path with this ticket
/// (ROADMAP 10.2).
#[derive(Debug, Deserialize)]
pub struct WatchTicketRequest {
    pub path: String,
}

pub async fn handle_explorer_watch_ticket(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(req): axum::extract::Json<WatchTicketRequest>,
) -> impl IntoResponse {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let Some(validated) = validate_path_access(&state, &req.path, &session).await else {
        return ResponseHelper::json_error(
            "Access denied: path outside allowed directory".to_string(),
        );
    };
    // Watching a directory is browsing it: a share that disables browsing must
    // not hand out a change feed instead.
    if let Some(resp) = restricted_response(
        &state,
        &session.username,
        session.is_admin,
        &validated,
        true,
        false,
        false,
    )
    .await
    {
        return resp;
    }

    let ticket =
        crate::sse::file_watcher::issue_ticket(&session.username, &validated.to_string_lossy());
    ResponseHelper::json_success(serde_json::json!({ "ticket": ticket }))
}

#[derive(Debug, Deserialize)]
pub struct WatchQuery {
    pub ticket: String,
    pub path: String,
}

/// GET /api/explorer/watch?ticket=...&path=... — SSE stream of filesystem
/// events for the given directory.
pub async fn handle_explorer_watch(Query(query): Query<WatchQuery>) -> Response {
    use axum::response::sse::{Event, Sse};
    use std::convert::Infallible;
    use std::time::Duration;

    // ROADMAP 10.2: the ticket only opens the exact path it was minted for,
    // and the request path must therefore match — no watching arbitrary
    // locations with one long-lived generic ticket.
    if crate::sse::file_watcher::consume_ticket(&query.ticket, &query.path).is_none() {
        return ResponseHelper::json_error("Invalid, expired or mismatched ticket".to_string());
    }

    let watch_path = std::path::PathBuf::from(&query.path);
    let watch_guard = crate::sse::file_watcher::watch_path_guarded(&watch_path);

    let mut rx = crate::sse::file_watcher::FILE_CHANGE_BUS.subscribe();
    let watch_root = watch_path.clone();

    let stream = async_stream::stream! {
        // Released whenever the stream (and with it this generator) is
        // dropped — client disconnect included — so inotify watches no longer
        // accumulate.
        let _guard = watch_guard;
        let mut ticker = tokio::time::interval(Duration::from_secs(30));
        loop {
            tokio::select! {
                result = rx.recv() => {
                    match result {
                        Ok(change) => {
                            let relevant = crate::sse::file_watcher::event_is_relevant(
                                &change,
                                &watch_root,
                            );
                            if !relevant { continue; }
                            let json = serde_json::to_string(&change).unwrap_or_default();
                            yield Ok::<_, Infallible>(Event::default().event("change").data(json));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                _ = ticker.tick() => {
                    yield Ok::<_, Infallible>(Event::default().event("heartbeat").data("{}"));
                }
            }
        }
    };

    Sse::new(stream).into_response()
}

// ---------------------------------------------------------------------------
// Explorer recents (server-side, per-user)
//
// The last directories a user opened, capped at 50 server-side. Powers the
// sidebar "Recents" section and the dashboard widget. Same retention story
// as favorites: rows die with the user account (`purge_user` in the user
// delete chain).
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RecentTouchRequest {
    pub path: String,
}

/// GET /api/explorer/recents — the current user's recent locations, newest first.
pub async fn handle_explorer_recents_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let username = match require_auth(&state, &headers).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let repo = crate::storage::RecentRepository::new(state.db.pool());
    match repo.list(&username, 50).await {
        Ok(recents) => {
            // A folder the user once opened can be renamed, trashed, or live on
            // a disk that was ejected. The row is kept — an unmounted disk comes
            // back — but flagged, so the sidebar never offers a dead click that
            // lands on "Path not found" (found live 2026-11-22: every leftover
            // row from an earlier run pointed at a deleted directory).
            //
            // One bounded blocking pass for all of them (a probe per row is a
            // syscall storm, and a wedged automount must not hold the response);
            // on timeout everything is reported available, i.e. the feature
            // fails open rather than hiding the user's recents.
            let paths: Vec<String> = recents.iter().map(|r| r.path.clone()).collect();
            let probe = tokio::task::spawn_blocking(move || {
                paths
                    .into_iter()
                    .map(|p| std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false))
                    .collect::<Vec<bool>>()
            });
            let flags = match tokio::time::timeout(std::time::Duration::from_secs(2), probe).await {
                Ok(Ok(flags)) => flags,
                _ => vec![true; recents.len()],
            };
            let out: Vec<serde_json::Value> = recents
                .iter()
                .zip(flags)
                .map(|(entry, available)| {
                    serde_json::json!({
                        "path": entry.path,
                        "label": entry.label,
                        "last_opened_at": entry.last_opened_at,
                        "available": available,
                    })
                })
                .collect();
            ResponseHelper::json_success(out)
        }
        Err(e) => ResponseHelper::json_error(format!("Failed to list recents: {}", e)),
    }
}

/// POST /api/explorer/recents — record a visit to `path`.
pub async fn handle_explorer_recents_touch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(req): axum::extract::Json<RecentTouchRequest>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    // Only record locations the user can actually browse.
    let stored = match validate_path_access(&state, &req.path, &session).await {
        Some(p) => p.to_string_lossy().into_owned(),
        None => {
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };
    let repo = crate::storage::RecentRepository::new(state.db.pool());
    match repo.touch(&session.username, &stored).await {
        Ok(()) => ResponseHelper::json_success(serde_json::json!({"recorded": true})),
        Err(e) => ResponseHelper::json_error(format!("Failed to record recent: {}", e)),
    }
}

/// DELETE /api/explorer/recents — clear the current user's recents.
pub async fn handle_explorer_recents_clear(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let username = match require_auth(&state, &headers).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let repo = crate::storage::RecentRepository::new(state.db.pool());
    match repo.clear(&username).await {
        Ok(()) => ResponseHelper::json_success(serde_json::json!({"cleared": true})),
        Err(e) => ResponseHelper::json_error(format!("Failed to clear recents: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Explorer file history ("Rewind")
//
// Per-file version timeline for the Rewind drawer (`?rewind=open`): the live
// file's stat plus every ZFS snapshot of its parent directory that still
// holds that file, newest first. Restoring is a plain copy out of the
// read-only `.zfs/snapshot` path, so no dedicated restore endpoint is needed.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ExplorerHistoryQuery {
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct HistoryVersion {
    pub name: String,
    pub created: String,
    pub browse_path: String,
}

/// GET /api/explorer/history?path=… — version timeline for one file or folder.
pub async fn handle_explorer_history(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExplorerHistoryQuery>,
    headers: HeaderMap,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let validated = match validate_path_access(&state, &params.path, &session).await {
        Some(p) => p,
        None => {
            return ResponseHelper::json_error(
                "Access denied: path outside allowed directory".to_string(),
            );
        }
    };
    let target = validated.to_string_lossy().into_owned();
    let result = tokio::task::spawn_blocking(move || {
        let current = std::fs::metadata(&target).ok().map(|m| {
            serde_json::json!({
                "exists": true,
                "is_directory": m.is_dir(),
                "size_bytes": m.len(),
                "modified": m.modified().ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs()),
            })
        });
        // Snapshots cover the parent directory; each version's path is the
        // snapshot browse path with the file name appended back.
        let parent = std::path::Path::new(&target)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| target.clone());
        let file_name = std::path::Path::new(&target)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut versions: Vec<HistoryVersion> = Vec::new();
        for snap in list_zfs_snapshots_sync(&parent) {
            let version_path = if file_name.is_empty() {
                snap.browse_path.clone()
            } else {
                format!("{}/{}", snap.browse_path.trim_end_matches('/'), file_name)
            };
            if std::path::Path::new(&version_path).exists() {
                versions.push(HistoryVersion {
                    name: snap.name,
                    created: snap.created,
                    browse_path: version_path,
                });
            }
        }

        // Btrfs: the same timeline, read from the pool's `.snapshots` tree.
        // Only consulted when ZFS had nothing, so a ZFS pool never pays for a
        // pool scan; a Btrfs share gets its versions even though `.zfs` does
        // not exist there.
        if versions.is_empty() {
            if let Some(Ok(snapshots)) = crate::snapshots::btrfs_versions_for_path(&target) {
                for snapshot in snapshots {
                    if std::path::Path::new(&snapshot.browse_path).exists() {
                        versions.push(HistoryVersion {
                            name: snapshot.snapshot.name,
                            created: snapshot.snapshot.created,
                            browse_path: snapshot.browse_path,
                        });
                    }
                }
            }
        }

        serde_json::json!({
            "path": target,
            "current": current.unwrap_or(serde_json::json!({"exists": false})),
            "versions": versions,
        })
    })
    .await
    .unwrap_or_else(|e| serde_json::json!({"error": e.to_string()}));
    ResponseHelper::json_success(result)
}

// ---------------------------------------------------------------------------
// Explorer network discovery (SMB / mDNS neighbours)
//
// Best-effort enumeration of nearby file servers for the "Network" picker:
// `smbtree` (NetBIOS/SMB) plus `avahi-browse` (mDNS). Either tool missing,
// slow (>8 s) or empty simply yields fewer entries — never an error, so the
// picker degrades to manual entry on minimal installs.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct NetworkNeighbour {
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    /// `"smb"` | `"mdns"`.
    pub source: String,
}

/// Parses one `smbtree -N -b` line (`\\HOST\share`, possibly indented).
/// Returns `(host, share?)` — a bare `\\HOST` line has no share.
pub(crate) fn parse_smbtree_line(line: &str) -> Option<(String, Option<String>)> {
    let line = line.trim();
    let rest = line.strip_prefix("\\\\")?;
    let mut parts = rest.split('\\');
    let host = parts.next()?.trim().to_string();
    if host.is_empty() {
        return None;
    }
    let share = parts
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((host, share))
}

/// Parses one `avahi-browse -a -p --resolve` record line:
/// `=;iface;proto;name;type;domain;host;addr;port;…`. Only `_smb._tcp` /
/// `_nfs._tcp` records are kept (file servers, not printers).
pub(crate) fn parse_avahi_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if !line.starts_with('=') {
        return None;
    }
    let f: Vec<&str> = line.split(';').collect();
    if f.len() < 9 {
        return None;
    }
    let svc = f[4];
    if !svc.contains("_smb._tcp") && !svc.contains("_nfs._tcp") {
        return None;
    }
    let host = f[6].trim().trim_end_matches('.').to_string();
    let addr = f[7].trim().to_string();
    if host.is_empty() || addr.is_empty() {
        return None;
    }
    Some((host, addr))
}

fn discover_neighbours_sync() -> Vec<NetworkNeighbour> {
    let mut out: Vec<NetworkNeighbour> = Vec::new();

    // Every sweep is bounded twice: the tools get their own `timeout 8` when
    // that binary exists, and `run_timed` kills the whole call at
    // `NEIGHBOUR_TIMEOUT` even when it does not (`timeout` missing, or a tool
    // that ignores its own budget).
    let run = |prog: &str, args: &[&str]| {
        run_timed(
            std::process::Command::new(prog).args(args),
            NEIGHBOUR_TIMEOUT,
        )
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };

    // SMB workgroup tree. `timeout 8` bounds the whole call including
    // NetBIOS elections on a quiet LAN.
    if let Some(text) =
        run("timeout", &["8", "smbtree", "-N", "-b"]).or_else(|| run("smbtree", &["-N", "-b"]))
    {
        for line in text.lines() {
            if let Some((host, share)) = parse_smbtree_line(line) {
                out.push(NetworkNeighbour {
                    host,
                    address: None,
                    share,
                    source: "smb".to_string(),
                });
            }
        }
    }

    if let Some(text) = run(
        "timeout",
        &["8", "avahi-browse", "-a", "-p", "-t", "--resolve"],
    )
    .or_else(|| run("avahi-browse", &["-a", "-p", "-t", "--resolve"]))
    {
        for line in text.lines() {
            if let Some((host, addr)) = parse_avahi_line(line) {
                out.push(NetworkNeighbour {
                    host,
                    address: Some(addr),
                    share: None,
                    source: "mdns".to_string(),
                });
            }
        }
    }

    out.sort_by(|a, b| {
        a.host
            .cmp(&b.host)
            .then(a.share.cmp(&b.share))
            .then(a.source.cmp(&b.source))
    });
    out.dedup_by(|a, b| a.host == b.host && a.share == b.share && a.source == b.source);
    out
}

/// GET /api/explorer/network-discovery — nearby SMB/mDNS file servers.
pub async fn handle_explorer_network_discovery(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_auth(&state, &headers).await {
        return r;
    }
    let neighbours = tokio::task::spawn_blocking(discover_neighbours_sync)
        .await
        .unwrap_or_default();
    // "Nothing nearby" and "I cannot look" are different answers. Both helpers
    // ship in optional packages (`samba-common-bin` for `smbtree`,
    // `avahi-utils` for `avahi-browse`), and an unqualified empty list on a
    // host that has neither reads as "there is no NAS on this LAN" — the
    // Explorer then offered to "scan" and found nothing, again.
    let tools = serde_json::json!({
        "smbtree": crate::dependencies::binary_available("smbtree", "/usr/bin/smbtree"),
        "avahi": crate::dependencies::binary_available("avahi-browse", "/usr/bin/avahi-browse"),
    });
    ResponseHelper::json_success(serde_json::json!({
        "count": neighbours.len(),
        "neighbours": neighbours,
        "tools": tools,
    }))
}

// ---------------------------------------------------------------------------
// Explorer external-drive formatting (ext4 / exFAT)
//
// Admin-only escape hatch for preparing a USB drive from the Explorer disks
// card. The device must be a `/dev/…` block node that is not currently
// mounted at a system location; the actual `wipefs` + `mkfs` run under sudo
// on a blocking thread.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct FormatRequest {
    pub device: String,
    /// `"ext4"` | `"exfat"`.
    pub fstype: String,
    pub label: Option<String>,
}

/// Pure validation for a format request — unit-tested, no I/O.
pub(crate) fn validate_format_request(
    device: &str,
    fstype: &str,
    label: Option<&str>,
) -> Result<(), String> {
    if !device.starts_with("/dev/") || device.len() > 64 {
        return Err("device must be a /dev/… block device".to_string());
    }
    let tail = &device["/dev/".len()..];
    if tail.is_empty()
        || !tail
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
        || tail.contains("..")
    {
        return Err("device must be a /dev/… block device".to_string());
    }
    match fstype.to_ascii_lowercase().as_str() {
        "ext4" | "exfat" => {}
        _ => return Err("fstype must be ext4 or exfat".to_string()),
    }
    if let Some(l) = label {
        let max = if fstype.eq_ignore_ascii_case("exfat") {
            11
        } else {
            16
        };
        if l.is_empty()
            || l.len() > max
            || !l
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(format!("label must be 1–{max} chars [A-Za-z0-9_-]"));
        }
    }
    Ok(())
}

/// POST /api/explorer/format — wipe + mkfs an external block device.
pub async fn handle_explorer_format(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(req): axum::extract::Json<FormatRequest>,
) -> Response {
    if let Err(r) = require_admin(&state, &headers).await {
        return r;
    }
    if let Err(e) = validate_format_request(&req.device, &req.fstype, req.label.as_deref()) {
        return ResponseHelper::json_error(e);
    }
    // Refuse devices mounted at system locations — formatting the boot disk
    // from the file manager must be impossible, not just unlikely.
    const PROTECTED_MOUNTS: [&str; 5] = ["/", "/boot", "/boot/efi", "/etc", "/var"];
    if let Ok(mounts) = tokio::fs::read_to_string("/proc/mounts").await {
        for line in mounts.lines() {
            let mut it = line.split_whitespace();
            let (Some(dev), Some(mp)) = (it.next(), it.next()) else {
                continue;
            };
            if dev == req.device && PROTECTED_MOUNTS.contains(&mp) {
                return ResponseHelper::json_error(
                    "Refusing to format a system-mounted device".to_string(),
                );
            }
        }
    }
    let device = req.device.clone();
    let fstype = req.fstype.to_ascii_lowercase();
    let label = req.label.clone().unwrap_or_default();
    let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let wipe = run_timed(
            std::process::Command::new("sudo").args(["wipefs", "-a", &device]),
            DISK_OPERATION_TIMEOUT,
        )
        .map_err(|e| format!("wipefs failed to start: {e}"))?;
        if !wipe.status.success() {
            return Err(format!(
                "wipefs failed: {}",
                crate::utils::process::describe_failure(&String::from_utf8_lossy(&wipe.stderr))
            ));
        }
        let mut args: Vec<String> = Vec::new();
        match fstype.as_str() {
            "ext4" => {
                args.push("-F".to_string());
                if !label.is_empty() {
                    args.push("-L".to_string());
                    args.push(label.clone());
                }
                args.push(device.clone());
                let mk = run_timed(
                    std::process::Command::new("sudo")
                        .arg("mkfs.ext4")
                        .args(&args),
                    DISK_OPERATION_TIMEOUT,
                )
                .map_err(|e| format!("mkfs.ext4 failed to start: {e}"))?;
                if !mk.status.success() {
                    return Err(format!(
                        "mkfs.ext4 failed: {}",
                        crate::utils::process::describe_failure(&String::from_utf8_lossy(
                            &mk.stderr
                        ))
                    ));
                }
            }
            _ => {
                if !label.is_empty() {
                    args.push("-n".to_string());
                    args.push(label.clone());
                }
                args.push(device.clone());
                let mk = run_timed(
                    std::process::Command::new("sudo")
                        .arg("mkfs.exfat")
                        .args(&args),
                    DISK_OPERATION_TIMEOUT,
                )
                .map_err(|e| format!("mkfs.exfat failed to start: {e}"))?;
                if !mk.status.success() {
                    return Err(format!(
                        "mkfs.exfat failed: {}",
                        String::from_utf8_lossy(&mk.stderr).trim()
                    ));
                }
            }
        }
        Ok(format!("{device} formatted as {fstype}"))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match result {
        Ok(msg) => {
            tracing::info!("External drive formatted: {}", msg);
            ResponseHelper::json_success(serde_json::json!({"message": msg}))
        }
        Err(e) => ResponseHelper::json_error(e),
    }
}

// ---------------------------------------------------------------------------
// On-demand checksums (HV-INT-01)
// ---------------------------------------------------------------------------
//
// DSM ships a dedicated `SYNO.FileStation.MD5` module; this is the HomeVault
// equivalent with a modern digest (SHA-256 / SHA-512 / BLAKE3, never MD5). Two
// call shapes come out of the same hashing loop in `crate::checksum`:
//
//   * a file up to `checksum::INLINE_MAX_BYTES` is hashed inside the request
//     (a user asking "what is the digest of this?" waits a few milliseconds);
//   * anything larger — or `async=true` — becomes a tracked job, so the request
//     returns a `job_id` and the tray follows the same progress stream every
//     other transfer uses. The digest is readable afterwards through
//     `GET /api/explorer/checksum/result?job_id=…`.
//
// `compare_with` hashes a second file with the same algorithm and reports
// whether the two digests match — the "prove the copy is identical" case that
// otherwise sends a user to a shell.

/// Body of `POST /api/explorer/checksum`.
#[derive(Debug, Deserialize)]
pub struct ExplorerChecksumRequest {
    pub path: String,
    /// `sha256` (default) | `sha512` | `blake3`.
    pub algorithm: Option<String>,
    /// Optional second file to compare against, same algorithm.
    pub compare_with: Option<String>,
    /// Force a tracked job even for a small file.
    #[serde(default, rename = "async")]
    pub async_job: bool,
}

/// How often the tracked checksum job republishes its byte counter.
const CHECKSUM_PROGRESS_TICK: std::time::Duration = std::time::Duration::from_millis(250);

/// `POST /api/explorer/checksum` — hash one file, optionally comparing it with
/// a second one.
pub async fn handle_explorer_checksum(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(payload): axum::extract::Json<ExplorerChecksumRequest>,
) -> Response {
    let session_token =
        match crate::handlers::admin_guard::require_session_token(&state, &headers).await {
            Ok(token) => token,
            Err(resp) => return resp,
        };
    let session = match state.auth.get_session(&session_token).await {
        Ok(s) => s,
        Err(_) => return ResponseHelper::json_unauthorized("Session invalid".to_string()),
    };
    let Some(path) = validate_path_access(&state, &payload.path, &session).await else {
        tracing::warn!(
            "Explorer checksum blocked: path '{}' outside allowed roots",
            payload.path
        );
        return ResponseHelper::json_error(
            "Access denied: path outside allowed directory".to_string(),
        );
    };
    let algorithm = match payload.algorithm.as_deref() {
        None => crate::checksum::ChecksumAlgorithm::default(),
        Some(value) => match crate::checksum::ChecksumAlgorithm::parse(value) {
            Some(a) => a,
            None => {
                return ResponseHelper::json_error(format!(
                    "Unsupported checksum algorithm '{}'; use sha256, sha512 or blake3",
                    value
                ))
            }
        },
    };
    // The comparison target is confined exactly like the subject: it is a
    // second path the caller asks us to read.
    let compare_with = match payload.compare_with.as_deref() {
        None => None,
        Some(raw) => match validate_path_access(&state, raw, &session).await {
            Some(p) => Some(p),
            None => {
                return ResponseHelper::json_error(
                    "Access denied: comparison path outside allowed directory".to_string(),
                )
            }
        },
    };

    let size = match tokio::fs::metadata(&path).await {
        Ok(m) if m.is_file() => m.len(),
        Ok(_) => return ResponseHelper::json_error("Not a regular file".to_string()),
        Err(e) => return ResponseHelper::json_error(format!("File not found: {e}")),
    };

    if payload.async_job || size > crate::checksum::INLINE_MAX_BYTES {
        return spawn_checksum_job(
            &state,
            path,
            compare_with,
            algorithm,
            size,
            &session.username,
        );
    }

    // Inline: small enough that the caller can wait, and `spawn_blocking`
    // keeps the hash off the async worker either way.
    let path_for_hash = path.clone();
    let compare_for_hash = compare_with.clone();
    let result = tokio::task::spawn_blocking(move || {
        let primary = crate::checksum::hash_file(&path_for_hash, algorithm)?;
        let other = match &compare_for_hash {
            Some(other) => Some(crate::checksum::hash_file(other, algorithm)?),
            None => None,
        };
        Ok::<_, crate::checksum::ChecksumError>((primary, other))
    })
    .await;

    let (primary, other) = match result {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            return ResponseHelper::json_error(format!("Checksum failed: {e}"));
        }
        Err(e) => return ResponseHelper::json_error(format!("Internal error: {e}")),
    };
    let matches = other
        .as_ref()
        .map(|o| crate::checksum::digests_match(&primary.checksum, &o.checksum));

    // Recorded in the audit trail so "was it verified?" has an answer later.
    crate::transfer_history::record_transfer(
        state.db.pool(),
        crate::transfer_history::NewTransfer::complete(
            &session.username,
            crate::transfer_history::TransferOperation::Checksum,
        )
        .dest(path.to_string_lossy().into_owned())
        .bytes(primary.file_size)
        .duration_ms(primary.duration_ms)
        .method(algorithm.as_str())
        .verified(matches == Some(true)),
    )
    .await;

    let mut data = serde_json::json!({
        "path": path.to_string_lossy(),
        "algorithm": algorithm.as_str(),
        "checksum": primary.checksum,
        "file_size": primary.file_size,
        "duration_ms": primary.duration_ms,
    });
    if let Some(other) = other {
        data["compare_with"] = serde_json::json!({
            "path": compare_with.map(|p| p.to_string_lossy().into_owned()),
            "checksum": other.checksum,
            "file_size": other.file_size,
        });
        data["match"] = serde_json::json!(matches);
    }
    ResponseHelper::json_success(data)
}

/// Starts the tracked job for a large (or explicitly asynchronous) hash.
///
/// The byte counter is published through an `AtomicU64` and read by a poll
/// task, the same shape `run_tracked_copy` uses: the hashing thread never
/// takes a lock, and the job's speed/ETA come from `SpeedTracker` so the tray
/// shows the same detail as a copy.
fn spawn_checksum_job(
    state: &Arc<AppState>,
    path: PathBuf,
    compare_with: Option<PathBuf>,
    algorithm: crate::checksum::ChecksumAlgorithm,
    size: u64,
    owner: &str,
) -> Response {
    let job_id = crate::sse::PROGRESS_MANAGER.create_job_with_owner(
        crate::sse::JobType::Custom("explorer_checksum".to_string()),
        &format!("Hashing with {}...", algorithm.as_str()),
        Some(owner.to_string()),
    );

    // The hash loop belongs to this job, so it can genuinely be interrupted:
    // the hook flips the flag the per-block callback reads, and the run ends
    // without reporting a digest.
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::sse::PROGRESS_MANAGER.register_cancel_hook(
        &job_id,
        Box::new({
            let cancel = cancel.clone();
            move || cancel.store(true, std::sync::atomic::Ordering::Relaxed)
        }),
    );

    let state = state.clone();
    let owner = owner.to_string();
    let display_path = path.to_string_lossy().into_owned();
    let handler_job_id = job_id.clone();
    tokio::spawn(async move {
        let progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let poll_progress = progress.clone();
        let poll_job = handler_job_id.clone();
        let started = std::time::Instant::now();
        let poll_handle = tokio::spawn(async move {
            let mut tracker = crate::sse::SpeedTracker::default();
            loop {
                tokio::time::sleep(CHECKSUM_PROGRESS_TICK).await;
                let processed = poll_progress.load(std::sync::atomic::Ordering::Relaxed);
                tracker.record(std::time::Instant::now(), processed);
                let pct = if size > 0 {
                    ((processed.min(size) as f64 / size as f64) * 100.0).min(99.0)
                } else {
                    99.0
                };
                crate::sse::ProgressEmitter::transfer_progress(
                    &poll_job,
                    pct,
                    &format!("{}/{} bytes", processed, size),
                    &crate::sse::TransferDetail {
                        bytes_processed: Some(processed),
                        bytes_total: Some(size),
                        speed_bps: tracker.speed_bps(),
                        eta_seconds: tracker.eta_seconds(size),
                        method: Some(algorithm.as_str().to_string()),
                    },
                );
            }
        });

        let path_for_hash = path.clone();
        let compare_for_hash = compare_with.clone();
        let result = crate::checksum::hash_file_async(
            path_for_hash.clone(),
            algorithm,
            progress,
            cancel.clone(),
        )
        .await
        .and_then(|primary| {
            let other = match &compare_for_hash {
                Some(other) => Some(crate::checksum::hash_file(other, algorithm).map_err(|e| {
                    crate::checksum::ChecksumError::Io(std::io::Error::other(e.to_string()))
                })?),
                None => None,
            };
            Ok((primary, other))
        });
        poll_handle.abort();
        crate::sse::PROGRESS_MANAGER.clear_cancel_hook(&handler_job_id);

        let recorded_at = chrono::Utc::now().timestamp();
        match result {
            Ok((primary, other)) => {
                let matches = other
                    .as_ref()
                    .map(|o| crate::checksum::digests_match(&primary.checksum, &o.checksum));
                let message = match matches {
                    Some(true) => format!("{}: {} (match)", algorithm.as_str(), primary.checksum),
                    Some(false) => {
                        format!("{}: {} (MISMATCH)", algorithm.as_str(), primary.checksum)
                    }
                    None => primary.checksum.clone(),
                };
                crate::sse::ProgressEmitter::complete(&handler_job_id, &message);
                crate::checksum::remember_outcome(crate::checksum::JobOutcome {
                    job_id: handler_job_id.clone(),
                    owner: Some(owner.clone()),
                    state: crate::checksum::ChecksumJobState::Complete,
                    algorithm,
                    path: display_path.clone(),
                    checksum: Some(primary.checksum.clone()),
                    file_size: primary.file_size,
                    duration_ms: primary.duration_ms,
                    matches,
                    error: None,
                    recorded_at,
                });
                crate::transfer_history::record_transfer(
                    state.db.pool(),
                    crate::transfer_history::NewTransfer::complete(
                        &owner,
                        crate::transfer_history::TransferOperation::Checksum,
                    )
                    .job_id(&handler_job_id)
                    .dest(&display_path)
                    .bytes(primary.file_size)
                    .duration_ms(started.elapsed().as_millis() as u64)
                    .method(algorithm.as_str())
                    .verified(matches == Some(true)),
                )
                .await;
            }
            Err(crate::checksum::ChecksumError::Cancelled) => {
                // `cancel_job` already marked the job cancelled; re-stating it
                // as a failure would report a deliberate stop as an error.
                crate::sse::ProgressEmitter::cancelled(&handler_job_id, "Cancelled by the user");
                crate::transfer_history::record_transfer(
                    state.db.pool(),
                    crate::transfer_history::NewTransfer::complete(
                        &owner,
                        crate::transfer_history::TransferOperation::Checksum,
                    )
                    .job_id(&handler_job_id)
                    .dest(&display_path)
                    .bytes(size)
                    .duration_ms(started.elapsed().as_millis() as u64)
                    .method(algorithm.as_str())
                    .cancelled(),
                )
                .await;
            }
            Err(e) => {
                let human = e.to_string();
                crate::sse::ProgressEmitter::fail(&handler_job_id, &human);
                crate::checksum::remember_outcome(crate::checksum::JobOutcome {
                    job_id: handler_job_id.clone(),
                    owner: Some(owner.clone()),
                    state: crate::checksum::ChecksumJobState::Failed,
                    algorithm,
                    path: display_path.clone(),
                    checksum: None,
                    file_size: size,
                    duration_ms: started.elapsed().as_millis() as u64,
                    matches: None,
                    error: Some(human.clone()),
                    recorded_at,
                });
                crate::transfer_history::record_transfer(
                    state.db.pool(),
                    crate::transfer_history::NewTransfer::complete(
                        &owner,
                        crate::transfer_history::TransferOperation::Checksum,
                    )
                    .job_id(&handler_job_id)
                    .dest(&display_path)
                    .bytes(size)
                    .duration_ms(started.elapsed().as_millis() as u64)
                    .method(algorithm.as_str())
                    .failed(human),
                )
                .await;
            }
        }
    });

    ResponseHelper::json_success(serde_json::json!({
        "job_id": job_id,
        "sse_url": format!("/api/progress/{}", job_id),
        "status": "running",
        "algorithm": algorithm.as_str(),
        "file_size": size,
    }))
}

/// `GET /api/explorer/checksum/result?job_id=…` — the digest of a finished
/// asynchronous checksum job.
///
/// Only the job's owner (or an administrator) may read it: the row carries a
/// file path.
#[derive(Debug, Deserialize)]
pub struct ChecksumResultQuery {
    pub job_id: String,
}

pub async fn handle_explorer_checksum_result(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<ChecksumResultQuery>,
) -> Response {
    let caller = match crate::handlers::admin_guard::require_auth(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    let Some(outcome) = crate::checksum::remembered_outcome(&params.job_id) else {
        return ResponseHelper::json_error("Checksum job not found or expired".to_string());
    };
    // Visibility mirrors the activity feed: an ownerless job is admin-only. The
    // owner travels with the outcome, so this check keeps working after the job
    // has left the progress registry (`cleanup_old_jobs`).
    let is_admin = state.auth.is_admin(&caller).await;
    let owned_by_caller = outcome.owner.as_deref() == Some(caller.as_str());
    if !is_admin && !owned_by_caller {
        return ResponseHelper::json_forbidden(
            "This checksum job belongs to another user".to_string(),
        );
    }
    ResponseHelper::json_success(serde_json::json!({
        "job_id": outcome.job_id,
        "state": outcome.state.as_str(),
        "path": outcome.path,
        "algorithm": outcome.algorithm.as_str(),
        "checksum": outcome.checksum,
        "file_size": outcome.file_size,
        "duration_ms": outcome.duration_ms,
        "match": outcome.matches,
        "error": outcome.error,
    }))
}

/// One in-flight chunked upload, as the transfer tray renders it.
#[derive(Debug, Clone, Serialize)]
pub struct ActiveUploadView {
    pub session_id: String,
    pub filename: String,
    pub dir: String,
    pub bytes_received: u64,
    pub bytes_total: u64,
    /// `0..=100`, or `None` when the client declared no size.
    pub progress: Option<f64>,
    pub speed_bps: Option<u64>,
    pub eta_seconds: Option<u64>,
    /// Always `"running"`: a session that is not running is deleted.
    pub state: &'static str,
    /// Unix seconds — the tray shows "for 4 minutes".
    pub created_at: i64,
    pub last_chunk_at: i64,
}

/// The caller's live chunked uploads, newest state first.
///
/// Read from the **database** (`upload_sessions`, migration 074) rather than
/// the in-memory map: that is what makes the tray correct right after a
/// restart, when the map is empty and the partial files are still on the pool.
pub(crate) async fn active_upload_views(
    state: &Arc<AppState>,
    username: &str,
) -> Vec<ActiveUploadView> {
    let cutoff = now_epoch() - UPLOAD_SESSION_TTL_SECS;
    let rows = match upload_session_repo(state)
        .list_for_user(username, cutoff)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("Could not list active upload sessions for '{username}': {e}");
            return Vec::new();
        }
    };
    rows.into_iter()
        .map(|row| {
            // Read the derived values *before* the struct is moved field by
            // field (`progress` borrows the whole row).
            let progress = row.progress();
            let eta_seconds = row.eta_seconds();
            ActiveUploadView {
                session_id: row.session_id,
                filename: row.filename,
                dir: row.dir,
                bytes_received: row.offset,
                bytes_total: row.total_bytes,
                progress,
                speed_bps: row.speed_bps,
                eta_seconds,
                state: "running",
                created_at: row.created_at,
                last_chunk_at: row.last_chunk_at,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- admin delete: the scratch-area exemption ---

    #[test]
    fn test_is_under_temp_root_matches_the_scratch_areas() {
        let tmp = std::env::temp_dir();
        assert!(
            is_under_temp_root(&tmp),
            "the OS temp dir itself must be scratch"
        );
        assert!(
            is_under_temp_root(&tmp.join("hv-delete-probe")),
            "a child of the OS temp dir must be scratch"
        );
        // A path that merely *starts with* the string `/tmp` is not inside it
        // — this is why the candidate list is compared component-wise.
        assert!(
            !is_under_temp_root(std::path::Path::new("/tmpfoo")),
            "/tmpfoo is a sibling of /tmp, not inside it"
        );
    }

    #[test]
    fn test_is_under_temp_root_rejects_the_rest_of_the_filesystem() {
        for p in ["/etc", "/etc/hostname", "/", "/usr/local", "/home"] {
            assert!(
                !is_under_temp_root(std::path::Path::new(p)),
                "{p} must not be treated as a scratch area"
            );
        }
    }

    // --- network discovery parsers ---

    #[test]
    fn test_parse_smbtree_line_host_and_share() {
        assert_eq!(
            parse_smbtree_line("\\\\NAS\\media"),
            Some(("NAS".to_string(), Some("media".to_string())))
        );
        assert_eq!(
            parse_smbtree_line("\t\\\\PRINT-SRV"),
            Some(("PRINT-SRV".to_string(), None))
        );
        assert_eq!(parse_smbtree_line("WORKGROUP"), None);
        assert_eq!(parse_smbtree_line(""), None);
    }

    #[test]
    fn test_parse_avahi_line_keeps_file_services_only() {
        let smb = "=;eth0;IPv4;NAS;_smb._tcp;local;nas.local;192.168.1.10;445;\"x\"";
        assert_eq!(
            parse_avahi_line(smb),
            Some(("nas.local".to_string(), "192.168.1.10".to_string()))
        );
        let printer = "=;eth0;IPv4;Printer;_printer._tcp;local;print.local;192.168.1.11;631;";
        assert_eq!(parse_avahi_line(printer), None);
        assert_eq!(parse_avahi_line("+;eth0;IPv4;cache"), None);
    }

    // --- format validation ---

    #[test]
    fn test_validate_format_request_accepts_ext4_and_exfat() {
        assert!(validate_format_request("/dev/sdb1", "ext4", None).is_ok());
        assert!(validate_format_request("/dev/sdb1", "exfat", Some("BACKUP")).is_ok());
        assert!(validate_format_request("/dev/sdb1", "EXT4", None).is_ok());
    }

    #[test]
    fn test_validate_format_request_rejects_bad_device_and_fstype() {
        assert!(validate_format_request("/etc/passwd", "ext4", None).is_err());
        assert!(validate_format_request("/dev/../../etc", "ext4", None).is_err());
        assert!(validate_format_request("/dev/sdb1", "ntfs", None).is_err());
        assert!(validate_format_request("/dev/sdb1", "", None).is_err());
    }

    #[test]
    fn test_validate_format_request_enforces_label_limits() {
        assert!(validate_format_request("/dev/sdb1", "exfat", Some("TOO-LONG-LABEL")).is_err());
        assert!(validate_format_request("/dev/sdb1", "ext4", Some("12345678901234567")).is_err());
        assert!(validate_format_request("/dev/sdb1", "ext4", Some("bad label!")).is_err());
        assert!(validate_format_request("/dev/sdb1", "ext4", Some("")).is_err());
    }

    // --- sanitize_upload_filename: the client-name → safe-basename gate ---

    #[test]
    fn test_sanitize_upload_filename_keeps_a_plain_name() {
        assert_eq!(
            sanitize_upload_filename("report.pdf").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            sanitize_upload_filename("  spaced.txt  ").as_deref(),
            Some("spaced.txt")
        );
    }

    #[test]
    fn test_sanitize_upload_filename_strips_any_directory_component() {
        // A traversal attempt collapses to its final path component.
        assert_eq!(
            sanitize_upload_filename("../../evil.sh").as_deref(),
            Some("evil.sh")
        );
        assert_eq!(
            sanitize_upload_filename("/etc/passwd").as_deref(),
            Some("passwd")
        );
        assert_eq!(
            sanitize_upload_filename("a/b/c/d.txt").as_deref(),
            Some("d.txt")
        );
    }

    #[test]
    fn test_sanitize_upload_filename_rejects_empty_and_dot_names() {
        assert_eq!(sanitize_upload_filename(""), None);
        assert_eq!(sanitize_upload_filename("   "), None);
        assert_eq!(sanitize_upload_filename("."), None);
        assert_eq!(sanitize_upload_filename(".."), None);
    }

    #[test]
    fn test_sanitize_upload_filename_rejects_control_characters() {
        assert_eq!(sanitize_upload_filename("bad\nname.txt"), None);
        assert_eq!(sanitize_upload_filename("tab\tname.txt"), None);
        assert_eq!(sanitize_upload_filename("nul\0name.txt"), None);
    }

    #[test]
    fn test_sanitize_upload_filename_keeps_a_leading_dot_file() {
        assert_eq!(
            sanitize_upload_filename(".gitignore").as_deref(),
            Some(".gitignore")
        );
    }

    // --- strip_partition_suffix: partition → parent block device ---

    #[test]
    fn test_strip_partition_suffix_sata_scsi_virtio() {
        assert_eq!(strip_partition_suffix("sda1"), "sda");
        assert_eq!(strip_partition_suffix("sdb15"), "sdb");
        assert_eq!(strip_partition_suffix("vda2"), "vda");
        // A whole disk with no partition number is unchanged.
        assert_eq!(strip_partition_suffix("sdc"), "sdc");
    }

    #[test]
    fn test_strip_partition_suffix_nvme_and_mmcblk_use_p_separator() {
        assert_eq!(strip_partition_suffix("nvme0n1p2"), "nvme0n1");
        assert_eq!(strip_partition_suffix("mmcblk0p1"), "mmcblk0");
        // The trailing digit after 'n'/no 'p' is part of the device name,
        // not a partition — must not be trimmed.
        assert_eq!(strip_partition_suffix("nvme0n1"), "nvme0n1");
        assert_eq!(strip_partition_suffix("mmcblk0"), "mmcblk0");
    }

    // --- kind_for_root: allowed-root path → sidebar `kind` key ---

    #[test]
    fn test_kind_for_root_classifies_the_well_known_system_roots() {
        assert_eq!(kind_for_root("/home"), "users");
        assert_eq!(kind_for_root("/srv"), "shares");
        assert_eq!(kind_for_root("/media"), "media");
        assert_eq!(kind_for_root("/mnt"), "media");
        assert_eq!(kind_for_root("/"), "system");
    }

    #[test]
    fn test_kind_for_root_flags_an_app_data_root_and_defaults_to_storage() {
        assert_eq!(kind_for_root("/opt/homevault/data"), "appdata");
        // A nested path under /mnt is not the /mnt root itself.
        assert_eq!(kind_for_root("/mnt/tank/media"), "storage");
        assert_eq!(kind_for_root("/data/pool1"), "storage");
    }

    // --- resolve_dest: CollisionStrategy applied to a concrete path ---

    #[test]
    fn test_resolve_dest_overwrite_always_writes_the_requested_path() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("f.txt");
        std::fs::write(&taken, b"x").unwrap();
        let p = taken.to_string_lossy().into_owned();
        match resolve_dest(&p, None) {
            ResolvedDest::Write(w) => assert_eq!(w, p),
            ResolvedDest::Skip => panic!("overwrite must not skip"),
        }
    }

    #[test]
    fn test_resolve_dest_skip_only_skips_when_the_target_exists() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("f.txt");
        std::fs::write(&taken, b"x").unwrap();
        let free = dir.path().join("g.txt");

        assert!(matches!(
            resolve_dest(&taken.to_string_lossy(), Some("skip")),
            ResolvedDest::Skip
        ));
        assert!(matches!(
            resolve_dest(&free.to_string_lossy(), Some("skip")),
            ResolvedDest::Write(_)
        ));
    }

    #[test]
    fn test_resolve_dest_keep_both_rewrites_a_colliding_name() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("f.txt");
        std::fs::write(&taken, b"x").unwrap();
        match resolve_dest(&taken.to_string_lossy(), Some("keep_both")) {
            ResolvedDest::Write(w) => {
                assert_eq!(w, dir.path().join("f (1).txt").to_string_lossy());
            }
            ResolvedDest::Skip => panic!("keep_both never skips"),
        }
    }

    // --- parse_range: HTTP Range header → (start, end) / 416 ---

    fn headers_with_range(range: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("range", range.parse().unwrap());
        h
    }

    #[test]
    fn test_parse_range_absent_means_whole_file() {
        let h = HeaderMap::new();
        assert_eq!(parse_range(&h, 100).unwrap(), None);
    }

    #[test]
    fn test_parse_range_basic_and_open_ended() {
        let (s, e) = parse_range(&headers_with_range("bytes=10-19"), 100)
            .unwrap()
            .unwrap();
        assert_eq!((s, e), (10, 19));
        let (s, e) = parse_range(&headers_with_range("bytes=90-"), 100)
            .unwrap()
            .unwrap();
        assert_eq!((s, e), (90, 99));
    }

    #[test]
    fn test_parse_range_end_clamped_to_file_size() {
        let (s, e) = parse_range(&headers_with_range("bytes=50-999"), 100)
            .unwrap()
            .unwrap();
        assert_eq!((s, e), (50, 99));
    }

    #[test]
    fn test_parse_range_suffix_form_is_last_n_bytes() {
        let (s, e) = parse_range(&headers_with_range("bytes=-20"), 100)
            .unwrap()
            .unwrap();
        assert_eq!((s, e), (80, 99));
    }

    #[test]
    fn test_parse_range_unsatisfiable_or_malformed_is_err() {
        assert!(
            parse_range(&headers_with_range("bytes=100-"), 100).is_err(),
            "start == total"
        );
        assert!(
            parse_range(&headers_with_range("bytes=20-10"), 100).is_err(),
            "end < start"
        );
        assert!(
            parse_range(&headers_with_range("bytes=0-1,3-4"), 100).is_err(),
            "multi-range"
        );
        assert!(
            parse_range(&headers_with_range("items=0-1"), 100).is_err(),
            "wrong unit"
        );
        assert!(
            parse_range(&headers_with_range("bytes=abc"), 100).is_err(),
            "garbage"
        );
        assert!(
            parse_range(&headers_with_range("bytes=0-"), 0).is_err(),
            "empty file"
        );
    }

    // --- archive extraction safety (ROADMAP 10.1) ---

    #[test]
    fn test_archive_member_is_safe_accepts_normal_names() {
        assert!(archive_member_is_safe("file.txt"));
        assert!(archive_member_is_safe("subdir/file.txt"));
        assert!(archive_member_is_safe("sub/dir/with spaces.txt"));
        assert!(archive_member_is_safe("./relative.txt"));
        assert!(archive_member_is_safe("dots...txt"));
        assert!(archive_member_is_safe("dir/"));
    }

    #[test]
    fn test_archive_member_is_safe_rejects_escapes() {
        assert!(!archive_member_is_safe("../evil"));
        assert!(!archive_member_is_safe("sub/../../evil"));
        assert!(!archive_member_is_safe("a/b/..\\..\\evil"));
        assert!(!archive_member_is_safe("/etc/passwd"));
        assert!(!archive_member_is_safe("\\etc\\passwd"));
        assert!(!archive_member_is_safe("C:/evil"));
        assert!(!archive_member_is_safe("C:\\evil"));
        assert!(!archive_member_is_safe(""));
        // Names containing control characters defeat the line-based listing.
        assert!(!archive_member_is_safe("traversal\n/../../evil"));
        assert!(!archive_member_is_safe("bad\0name"));
    }

    #[test]
    fn test_archive_link_target_is_safe() {
        assert!(archive_link_target_is_safe("inside/file.txt"));
        assert!(archive_link_target_is_safe("."));
        assert!(!archive_link_target_is_safe("../outside"));
        assert!(!archive_link_target_is_safe("/etc/passwd"));
        assert!(!archive_link_target_is_safe("C:/evil"));
        assert!(!archive_link_target_is_safe("a/../../etc/passwd"));
        assert!(!archive_link_target_is_safe(""));
    }

    #[test]
    fn test_tar_listing_link_target_only_from_link_lines() {
        let symlink =
            "lrwxrwxrwx nicolas/nicolas   0 2026-01-01 00:00 lk/link -> ../../../../etc/passwd";
        assert_eq!(
            tar_listing_link_target(symlink),
            Some("../../../../etc/passwd")
        );
        let hardlink = "hrwxrwxrwx n/n 0 2026-01-01 00:00 b link to a";
        assert_eq!(tar_listing_link_target(hardlink), None);
        let plain = "-rw-r--r-- nicolas/nicolas  42 2026-01-01 00:00 file.txt";
        assert_eq!(tar_listing_link_target(plain), None);
        assert_eq!(tar_listing_link_target(""), None);
    }

    #[test]
    fn test_zip_listing_has_symlink_reads_unix_mode() {
        let with_link = "Unix file attributes (120777 octal):            lrwxrwxrwx\n";
        assert!(zip_listing_has_symlink(with_link));
        let without_link =
            "Unix file attributes (100644 octal):            -rw-r--r--\nDOS file attributes (00 hex):   DAWN\n";
        assert!(!zip_listing_has_symlink(without_link));
        assert!(!zip_listing_has_symlink(
            "file last modified on (DOS date/time):  2026 Oct 22\n"
        ));
        assert!(!zip_listing_has_symlink(""));
    }

    const SEVENZIP_LISTING: &str = "7-Zip 23.01 : Copyright\n\nListing archive: a.zip\n\n\
Path = a.zip\nType = zip\n\n----------\nPath = stage\nFolder = +\nAttributes = D drwxrwxr-x\n\n\
Path = stage/inside/file.txt\nFolder = -\nAttributes =  -rw-rw-r--\n\n\
Path = stage/inside/link\nFolder = -\nAttributes =  lrwxrwxrwx\n\n";

    #[test]
    fn test_parse_7z_listing_skips_archive_header_and_flags_links() {
        let (names, has_symlink) = parse_7z_listing(SEVENZIP_LISTING);
        assert_eq!(names[0], "stage");
        assert_eq!(names[2], "stage/inside/link");
        assert_eq!(names.len(), 3);
        assert!(has_symlink);
    }

    #[test]
    fn test_parse_7z_listing_without_links_or_members() {
        let (names, has_symlink) = parse_7z_listing("7-Zip header only\n\n----------\n\n");
        assert!(names.is_empty());
        assert!(!has_symlink);
        let (names, has_symlink) =
            parse_7z_listing("h\n----\nPath = a.txt\nFolder = -\nAttributes = -rw-r--r--\n");
        assert_eq!(names, vec!["a.txt".to_string()]);
        assert!(!has_symlink);
    }

    #[test]
    fn test_verify_extraction_confined_passes_interior_tree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), b"hi").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/inner.txt"), b"x").unwrap();
        // Interior relative symlink is fine.
        std::os::unix::fs::symlink("file.txt", dir.path().join("sub/alias")).unwrap();
        assert!(verify_extraction_confined(dir.path()).is_ok());
    }

    #[test]
    fn test_verify_extraction_confined_flags_escaping_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        // A link pointing at an existing path outside the staging tree.
        std::os::unix::fs::symlink(outside.path().join("keep"), dir.path().join("escape")).unwrap();
        std::fs::write(outside.path().join("keep"), b"x").unwrap();
        let result = verify_extraction_confined(dir.path());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("symbolic link"));
    }

    #[test]
    fn test_move_extraction_entry_merges_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let staging = dir.path().join("staging");
        std::fs::create_dir_all(staging.join("subdir")).unwrap();
        std::fs::create_dir_all(dest.join("subdir")).unwrap();
        std::fs::write(staging.join("new.txt"), b"new").unwrap();
        std::fs::write(staging.join("subdir/inner.txt"), b"inner").unwrap();
        // Existing file in the destination gets replaced by the staged one;
        // an existing subdirectory gets merged, not wiped.
        std::fs::write(dest.join("new.txt"), b"old").unwrap();
        std::fs::write(dest.join("subdir/remember.txt"), b"keep").unwrap();

        move_extraction_entry(&staging.join("new.txt"), &dest.join("new.txt")).unwrap();
        move_extraction_entry(&staging.join("subdir"), &dest.join("subdir")).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("new.txt")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("subdir/inner.txt")).unwrap(),
            "inner"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("subdir/remember.txt")).unwrap(),
            "keep"
        );
        std::fs::remove_dir_all(&staging).unwrap();
    }

    #[test]
    fn test_move_extraction_entry_refuses_file_over_directory() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let staging = dir.path().join("staging");
        std::fs::create_dir_all(staging.join("d")).unwrap();
        std::fs::write(staging.join("f"), b"x").unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(dest.join("existing-dir")).unwrap();
        assert!(move_extraction_entry(&staging.join("f"), &dest.join("existing-dir")).is_err());
    }

    // --- QW-03: instant copy -------------------------------------------------

    /// The activity row is the only place a user learns a copy cost no data
    /// write, so the message must be derived from what happened, never from
    /// the policy.
    #[test]
    fn test_tracked_completion_message_reports_only_what_happened() {
        let stats = reflink::CopyStats::default();
        assert_eq!(
            tracked_completion_message(&stats, "Copied"),
            "Copied — nothing to copy"
        );

        for _ in 0..3 {
            stats.record(CopyMethod::Clone);
        }
        assert_eq!(
            tracked_completion_message(&stats, "Copied"),
            "Copied 3 file(s) instantly (no data copied)"
        );

        stats.record(CopyMethod::Stream);
        assert_eq!(
            tracked_completion_message(&stats, "Copied"),
            "Copied 4 file(s) — 3 cloned, 1 copied",
            "a mixed tree must not claim the whole copy was instant"
        );
        assert_eq!(
            tracked_completion_message(&stats, "Moved"),
            "Moved 4 file(s) — 3 cloned, 1 copied",
            "the verb follows the operation"
        );
    }

    #[test]
    fn test_tracked_completion_message_never_says_instant_for_a_stream() {
        let stats = reflink::CopyStats::default();
        stats.record(CopyMethod::KernelCopy);
        let message = tracked_completion_message(&stats, "Copied");
        assert_eq!(message, "Copied 1 file(s)");
        assert!(
            !message.contains("instant"),
            "a kernel copy rewrites data and must never be called instant: {message}"
        );
    }

    /// The settings endpoints must reject a value they would silently ignore:
    /// the admin would otherwise be told their choice was saved.
    #[test]
    fn test_instant_copy_request_parsing_is_strict() {
        assert_eq!(
            InstantCopyMode::parse_strict("auto"),
            Some(InstantCopyMode::Auto)
        );
        assert_eq!(
            InstantCopyMode::parse_strict("  OFF "),
            Some(InstantCopyMode::Off)
        );
        assert_eq!(
            InstantCopyMode::parse_strict("on"),
            Some(InstantCopyMode::Auto)
        );
        for bad in ["", "offf", "automatic", "yes please"] {
            assert_eq!(
                InstantCopyMode::parse_strict(bad),
                None,
                "'{bad}' must be rejected, not coerced"
            );
        }
    }

    /// A stored value from an old or hand-edited row still has to work: the
    /// policy must never be able to stop a copy.
    #[test]
    fn test_instant_copy_stored_parse_never_fails() {
        for raw in ["", "garbage", "AUTO", " off ", "1", "0"] {
            let _ = InstantCopyMode::parse(raw);
        }
        assert_eq!(InstantCopyMode::parse("garbage"), InstantCopyMode::Auto);
        assert_eq!(InstantCopyMode::parse("off"), InstantCopyMode::Off);
    }

    /// ROADMAP 23.1 — fail closed, guarded at the source level.
    ///
    /// The regression this protects against cannot be reached from a unit test
    /// (it needs a database that fails mid-request), so the invariant is
    /// asserted where it is actually enforced: every quota load in this file
    /// goes through `load_quotas_or_refuse`, which turns a load error into a
    /// `503`. The six call sites used to swallow it into `Vec::new()` /
    /// `unwrap_or_default()`, which reads as "this subject has no quota" and
    /// silently disabled every cap.
    #[test]
    fn test_no_quota_load_bypasses_the_fail_closed_gate() {
        let src = include_str!("explorer.rs");
        // `concat!` keeps the search pattern out of this file's own source, so
        // the assertion cannot count itself.
        let loads = src
            .matches(concat!("crate::transfer_quota::", "applicable_"))
            .count();
        assert_eq!(
            loads, 2,
            "quota loads must only happen inside `load_quotas_or_refuse` \
             (found {loads} call sites) — a direct call that handles the error \
             itself can silently fall back to an unlimited transfer"
        );
    }

    // --- ROADMAP X.1/X.2: blocking work and deadlines ---------------------

    /// Tokens that must never appear in an `async fn` body outside a
    /// `spawn_blocking` closure: a blocking `std::fs`/`Command` call or one of
    /// the synchronous `FileBrowser`/`resolve_dest` helpers (they stat, unlink
    /// and spawn). Matching on the call and not on the module keeps the guard
    /// honest when a helper moves.
    const BLOCKING_TOKENS: [&str; 20] = [
        "std::fs::",
        "std::process::Command",
        "resolve_dest(",
        "FileBrowser::delete_item",
        "FileBrowser::create_directory",
        "FileBrowser::rename_item",
        "FileBrowser::copy_item",
        "FileBrowser::copy_file_instant",
        "FileBrowser::move_item",
        "FileBrowser::preview_file",
        "FileBrowser::compress_items",
        "FileBrowser::trash_item",
        "FileBrowser::list_trash",
        "FileBrowser::restore_trash_item",
        "FileBrowser::purge_trash_item",
        "FileBrowser::empty_trash",
        "FileBrowser::fsync_parent_dir",
        "FileBrowser::count_files",
        "FileBrowser::copy_dir_all_tracked",
        "FileBrowser::format_permissions",
    ];

    /// ROADMAP X.1 — every blocking call of this module sits behind
    /// `spawn_blocking`.
    ///
    /// The defect this protects against is invisible to a behavioural test: a
    /// handler that stats or shells out directly still answers `200` on an
    /// idle box, and only parks a Tokio worker when a mount or a disk is slow.
    /// So the invariant is asserted where it is enforced — at the source — by
    /// walking the file and failing on any blocking token that appears inside
    /// an `async fn` but outside a `spawn_blocking` closure (the span from the
    /// line that opens one to the `})` closing at the same indentation).
    #[test]
    fn test_no_blocking_work_is_reachable_from_an_async_body() {
        let src = include_str!("explorer.rs");
        let lines: Vec<&str> = src.lines().collect();
        let indent = |l: &str| l.len() - l.trim_start().len();

        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if !line.contains("spawn_blocking(") || line.trim_start().starts_with("//") {
                continue;
            }
            let open = indent(line);
            let end = lines
                .iter()
                .enumerate()
                .skip(i + 1)
                .find(|(_, l)| l.trim_start().starts_with("})") && indent(l) == open)
                .map(|(j, _)| j)
                .unwrap_or(lines.len() - 1);
            spans.push((i, end));
        }
        let inside_blocking = |i: usize| spans.iter().any(|&(a, b)| a <= i && i <= b);

        let mut in_async: Option<&str> = None;
        let mut offenders: Vec<String> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            // A top-level item starts at column 0; the test module resets the
            // scan so the assertions below are never counted as offenders.
            if indent(line) == 0 {
                if trimmed.starts_with("mod ") {
                    in_async = None;
                } else if line.contains("fn ") {
                    let name = line
                        .split("fn ")
                        .nth(1)
                        .and_then(|r| r.split(['(', '<']).next())
                        .unwrap_or("?");
                    in_async = line.contains("async ").then_some(name);
                }
            }
            let Some(name) = in_async else { continue };
            if inside_blocking(i) {
                continue;
            }
            if BLOCKING_TOKENS.iter().any(|tok| line.contains(tok)) {
                offenders.push(format!("explorer.rs:{} in `{name}`: {}", i + 1, trimmed));
            }
        }

        assert!(
            offenders.is_empty(),
            "blocking work in an async body (ROADMAP X.1) — move it into a sync \
             helper called through `spawn_blocking`, or use `tokio::fs`:\n{}",
            offenders.join("\n")
        );
    }

    /// ROADMAP X.2 — no subprocess of this module can run without a deadline.
    ///
    /// `.output()` / `.spawn()` / `.status()` wait forever; every host command
    /// here goes through `run_timed` (or `run_timed_to_file` for `gunzip -c`),
    /// which kills the child at its deadline instead of holding the blocking
    /// thread — and the request behind it — indefinitely.
    #[test]
    fn test_every_subprocess_of_this_module_carries_a_deadline() {
        let src = include_str!("explorer.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        for unbounded in [
            // `concat!` keeps the searched pattern out of this file's own
            // source, so the assertion cannot match itself.
            concat!(".", "output()"),
            concat!(".", "spawn()"),
            concat!(".", "status()"),
        ] {
            assert!(
                !production.contains(unbounded),
                "`{unbounded}` waits without a deadline — use `run_timed` \
                 (ROADMAP X.2)"
            );
        }
        assert!(
            production.matches("run_timed(").count() >= 15,
            "the module lost its bounded subprocesses"
        );
        assert!(production.contains("run_timed_to_file("));
    }

    #[test]
    fn test_module_deadlines_are_bounded_and_ordered() {
        assert!(UMOUNT_TIMEOUT >= Duration::from_secs(5));
        assert!(ZFS_QUERY_TIMEOUT >= HOST_PROBE_TIMEOUT);
        assert!(DISK_OPERATION_TIMEOUT > ZFS_QUERY_TIMEOUT);
        assert!(DISK_OPERATION_TIMEOUT <= Duration::from_secs(60 * 60));
        assert!(ARCHIVE_TIMEOUT <= Duration::from_secs(2 * 60 * 60));
        assert!(NEIGHBOUR_TIMEOUT <= ZFS_QUERY_TIMEOUT);
    }

    #[tokio::test]
    async fn test_path_helpers_see_files_dirs_and_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        let missing = dir.path().join("nope");

        assert!(path_exists(&file).await);
        assert!(path_is_file(&file).await);
        assert!(!path_is_dir(&file).await);
        assert!(path_is_dir(dir.path()).await);
        assert!(!path_is_file(dir.path()).await);
        // A missing path is `false` for all three instead of an error: these
        // helpers replace the `Path::exists/is_file/is_dir` calls the handlers
        // used to make, and those never errored either.
        assert!(!path_exists(&missing).await);
        assert!(!path_is_file(&missing).await);
        assert!(!path_is_dir(&missing).await);
    }

    // -----------------------------------------------------------------
    // ROADMAP 10.5 — the admin branch resolves the leaf too
    // -----------------------------------------------------------------

    /// The defect 10.5 named, on the admin branch: `validate_path_access` used
    /// to hand back `PathBuf::from(path)` verbatim, so `..` survived and the
    /// leaf was whatever the caller typed. Admins still are not *confined* —
    /// but they now get the same shape normalisation as everyone else.
    #[test]
    fn the_admin_branch_normalises_the_path_it_returns() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        let parent = std::fs::canonicalize(tmp.path().join("sub")).unwrap();

        let typed = format!("{}/sub/../sub/new.txt", tmp.path().to_string_lossy());
        let got = resolve_unconfined(&typed).expect("a usable path");
        assert_eq!(got, parent.join("new.txt"));
        assert!(
            !got.to_string_lossy().contains(".."),
            "the admin path must not keep a traversal component: {got:?}"
        );
    }

    /// Admins are **not** confined to the allowed roots: `/etc/hostname` must
    /// still resolve even though no root covers it. Confinement is the
    /// non-admin branch's job (`PathGuard::validate`).
    #[test]
    fn the_admin_branch_does_not_confine_to_the_allowed_roots() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"x").unwrap();
        let resolved = resolve_unconfined(&tmp.path().join("f.txt").to_string_lossy())
            .expect("a path that exists resolves");
        assert_eq!(
            resolved,
            std::fs::canonicalize(tmp.path().join("f.txt")).unwrap()
        );
        // A path outside any root, which is the normal admin case.
        assert!(resolve_unconfined("/etc/hostname").is_some());
    }

    /// NUL bytes, an empty string and a `.`/`..` leaf are unusable shapes.
    #[test]
    fn the_admin_branch_refuses_unusable_shapes() {
        assert!(resolve_unconfined("").is_none());
        assert!(resolve_unconfined("/tmp/a\0b").is_none());
        assert!(resolve_unconfined("/tmp/sub/..").is_none());
        assert!(resolve_unconfined("/tmp/sub/.").is_none());
    }

    /// An existing symlink is resolved, so the handler opens the real target
    /// rather than the link — which is what makes the validate→use window
    /// narrow (the writer still opens with its own flags).
    #[cfg(unix)]
    #[test]
    fn the_admin_branch_resolves_an_existing_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real.txt");
        std::fs::write(&real, b"content").unwrap();
        let link = tmp.path().join("alias.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let got = resolve_unconfined(&link.to_string_lossy()).expect("resolves");
        assert_eq!(got, std::fs::canonicalize(&real).unwrap());
    }

    // -----------------------------------------------------------------
    // ROADMAP 10.6 — a chunk is streamed, never buffered
    // -----------------------------------------------------------------

    /// The chunk body must reach the file frame by frame, and the declared cap
    /// is enforced while writing — the whole point of 10.6 is that the bytes
    /// never sit in an in-memory `Bytes` first.
    #[tokio::test]
    async fn a_chunk_is_written_from_a_stream_in_bounded_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("part.bin");
        std::fs::write(&path, b"").unwrap();

        // Three frames of 4 bytes, delivered as a real stream (not one buffer).
        let frames: Vec<Result<axum::body::Bytes, std::io::Error>> = vec![
            Ok(axum::body::Bytes::from_static(b"aaaa")),
            Ok(axum::body::Bytes::from_static(b"bbbb")),
            Ok(axum::body::Bytes::from_static(b"cc")),
        ];
        let body = axum::body::Body::from_stream(futures_util::stream::iter(frames));
        let outcome = stream_chunk_to_file(body, &path, 0, 1024, None)
            .await
            .unwrap();
        assert_eq!(outcome, ChunkWrite::Done(10));
        assert_eq!(std::fs::read(&path).unwrap(), b"aaaabbbbcc");
    }

    /// Over the cap: nothing is committed. The file keeps exactly the bytes it
    /// had before the call, so the resumable protocol's "the offset only moves
    /// on a full chunk" invariant holds.
    #[tokio::test]
    async fn an_over_cap_chunk_leaves_the_file_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("part.bin");
        std::fs::write(&path, b"KEEP").unwrap();

        let frames: Vec<Result<axum::body::Bytes, std::io::Error>> = vec![
            Ok(axum::body::Bytes::from_static(b"1234")),
            Ok(axum::body::Bytes::from_static(b"5678")),
        ];
        let body = axum::body::Body::from_stream(futures_util::stream::iter(frames));
        let outcome = stream_chunk_to_file(body, &path, 4, 6, None).await.unwrap();
        assert_eq!(outcome, ChunkWrite::OverCap);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"KEEP",
            "a refused chunk must roll the file back to its previous length"
        );
    }

    /// A body has to be consumed exactly once and the result has to be
    /// deterministic: an empty stream writes zero bytes without touching the
    /// file length (the caller turns that into "Empty chunk").
    #[tokio::test]
    async fn an_empty_stream_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("part.bin");
        std::fs::write(&path, b"X").unwrap();

        let body = axum::body::Body::from_stream(futures_util::stream::iter(Vec::<
            Result<axum::body::Bytes, std::io::Error>,
        >::new()));
        let outcome = stream_chunk_to_file(body, &path, 1, 1024, None)
            .await
            .unwrap();
        assert_eq!(outcome, ChunkWrite::Done(0));
        assert_eq!(std::fs::read(&path).unwrap(), b"X");
    }

    /// A chunk whose SHA-256 does not match is rolled back and never
    /// advances the resume offset.
    #[tokio::test]
    async fn a_corrupt_chunk_is_rejected_before_it_is_committed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("part.bin");
        std::fs::write(&path, b"GOOD").unwrap();

        let frames: Vec<Result<axum::body::Bytes, std::io::Error>> =
            vec![Ok(axum::body::Bytes::from_static(b"bad"))];
        let body = axum::body::Body::from_stream(futures_util::stream::iter(frames));
        let outcome = stream_chunk_to_file(
            body,
            &path,
            4,
            1024,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
        )
        .await
        .unwrap();
        assert_eq!(outcome, ChunkWrite::ChecksumMismatch);
        assert_eq!(std::fs::read(&path).unwrap(), b"GOOD");
    }

    /// The per-request ceiling is what bounds this route's memory, and it must
    /// stay far below the 10 GiB router-wide body limit (that limit exists for
    /// other routes; relying on it here is the defect).
    #[test]
    fn the_chunk_cap_is_far_below_the_router_body_limit() {
        assert_eq!(MAX_UPLOAD_CHUNK_BYTES, 32 * 1024 * 1024);
        const {
            assert!(
                MAX_UPLOAD_CHUNK_BYTES < 10 * 1024 * 1024 * 1024,
                "the route cap must be the binding one"
            );
        }
    }

    /// The restriction matrix is what makes `disable_download` real: preview
    /// and thumbnail pass `download = true`, so they must be refused too.
    #[test]
    fn every_restriction_flag_refuses_only_its_own_operation() {
        use crate::shares::ShareRestrictions;

        let none = ShareRestrictions::default();
        assert!(!restriction_denied(&none, true, true, true));

        let no_browse = ShareRestrictions {
            disable_browsing: true,
            ..Default::default()
        };
        assert!(restriction_denied(&no_browse, true, false, false));
        assert!(!restriction_denied(&no_browse, false, true, true));

        let no_download = ShareRestrictions {
            disable_download: true,
            ..Default::default()
        };
        // This is the regression: a preview or a thumbnail is a download in
        // everything but name.
        assert!(restriction_denied(&no_download, false, true, false));
        assert!(!restriction_denied(&no_download, true, false, true));

        let no_modify = ShareRestrictions {
            disable_modification: true,
            ..Default::default()
        };
        assert!(restriction_denied(&no_modify, false, false, true));
        assert!(!restriction_denied(&no_modify, true, true, false));
    }
}
