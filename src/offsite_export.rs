/* =============================================================================
 * File          : offsite_export.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   Automatic off-machine export of the database + configuration (FIAB-04).
 *   Builds the same archive as the manual config backup, writes it to a
 *   staging directory, pushes it to a configured restic repository, and
 *   records the outcome. A destination that is a local path is refused: the
 *   point is a copy that survives the system disk.
 *
 * Dependencies:
 *   - crate::config_backup, crate::restic, crate::notification_engine
 *
 * Usage:
 *   handlers/offsite_export.rs (status/update/run), the supervised loop in
 *   web/mod.rs; see docs/guides/disaster-recovery.md.
 * =============================================================================
 */

//! Automatic off-machine export of the database and configuration (FIAB-04).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::handlers::AppState;
use crate::restic::{ResticRepo, ResticService};
use crate::storage::json::JsonStorage;
use crate::storage::restic_repo::ResticRepository;

/// Key of `data/offsite_export.json`.
const SETTINGS_KEY: &str = "offsite_export";
/// Key of `data/offsite_export_status.json`.
const STATUS_KEY: &str = "offsite_export_status";
/// Staging directory under `data/`.
const STAGING_DIR: &str = "offsite-export";
/// Tag applied to the restic snapshot, so a restore can find it.
pub const EXPORT_TAG: &str = "homevault-offsite";
/// Notification event id (reuses the backup group's toggle).
const EVENT_ID: &str = "backup.jobs";
/// Minimum and maximum schedule, in hours.
pub const MIN_INTERVAL_HOURS: u32 = 1;
pub const MAX_INTERVAL_HOURS: u32 = 168;
/// One warning per day, not one per scheduler tick.
const WARNING_COOLDOWN_HOURS: i64 = 24;
/// A stuck remote must not pin the export forever. The tracked restic child is
/// cancelled when the deadline expires.
const EXPORT_TIMEOUT: StdDuration = StdDuration::from_secs(30 * 60);
/// Job id used for the restic child, so the timeout can cancel it.
const RESTIC_JOB_ID: &str = "offsite-export";

/// The persisted policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OffsiteExportSettings {
    /// Off until an admin selects a remote repository.
    pub enabled: bool,
    /// `restic_repos.id` of the destination.
    pub repository_id: Option<String>,
    /// Hours between two exports.
    pub interval_hours: u32,
}

impl Default for OffsiteExportSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            repository_id: None,
            interval_hours: 24,
        }
    }
}

/// What the last run did, persisted across restarts.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StoredStatus {
    last_export_at: Option<String>,
    last_snapshot_id: Option<String>,
    last_error: Option<String>,
    last_warning_at: Option<String>,
    destination: Option<String>,
    destination_is_remote: bool,
}

/// The status surfaced to Settings.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OffsiteExportStatus {
    pub settings: OffsiteExportSettings,
    pub last_export_at: Option<String>,
    pub last_snapshot_id: Option<String>,
    pub last_error: Option<String>,
    /// Plain-language reason the copy is not off-machine yet, or `None`.
    pub warning: Option<String>,
    pub destination: Option<String>,
    pub destination_is_remote: bool,
    pub running: bool,
    pub next_due_at: Option<String>,
}

static RUNNING: AtomicBool = AtomicBool::new(false);

struct RunningGuard;

impl Drop for RunningGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

fn storage() -> JsonStorage {
    JsonStorage::new(
        crate::config::paths::base_dir()
            .to_string_lossy()
            .to_string(),
    )
}

async fn load_settings() -> OffsiteExportSettings {
    let store = storage();
    match tokio::task::spawn_blocking(move || store.load::<OffsiteExportSettings>(SETTINGS_KEY))
        .await
    {
        Ok(Ok(Some(saved))) => saved,
        _ => OffsiteExportSettings::default(),
    }
}

async fn save_settings(settings: &OffsiteExportSettings) -> Result<(), String> {
    let store = storage();
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || store.save(SETTINGS_KEY, &settings))
        .await
        .map_err(|e| format!("settings task failed: {e}"))?
        .map_err(|e| format!("the settings could not be saved: {e}"))
}

async fn load_stored_status() -> StoredStatus {
    let store = storage();
    match tokio::task::spawn_blocking(move || store.load::<StoredStatus>(STATUS_KEY)).await {
        Ok(Ok(Some(saved))) => saved,
        _ => StoredStatus::default(),
    }
}

async fn save_stored_status(status: &StoredStatus) -> Result<(), String> {
    let store = storage();
    let status = status.clone();
    tokio::task::spawn_blocking(move || store.save(STATUS_KEY, &status))
        .await
        .map_err(|e| format!("status task failed: {e}"))?
        .map_err(|e| format!("the status could not be saved: {e}"))
}

/// A restic repository string that leaves the machine.
///
/// A bare path (or `local:`) is exactly the single-copy case FIAB-04 is about,
/// so it is refused rather than silently accepted.
pub fn is_remote_repository(repository: &str) -> bool {
    let repository = repository.trim();
    [
        "rest:", "rest+", "s3:", "sftp:", "rclone:", "azure:", "gs:", "b2:", "swift:",
    ]
    .iter()
    .any(|prefix| repository.starts_with(prefix))
}

/// Validate a submitted policy and resolve its repository.
///
/// Public so the handler can reject a bad policy before persisting it.
pub async fn validate_and_resolve(
    state: &Arc<AppState>,
    settings: &OffsiteExportSettings,
) -> Result<Option<ResticRepo>, String> {
    if !(MIN_INTERVAL_HOURS..=MAX_INTERVAL_HOURS).contains(&settings.interval_hours) {
        return Err(format!(
            "The interval must be between {MIN_INTERVAL_HOURS} and {MAX_INTERVAL_HOURS} hours"
        ));
    }
    if !settings.enabled {
        return Ok(None);
    }
    let Some(id) = settings
        .repository_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    else {
        return Err("Choose a destination repository before enabling the export".to_string());
    };
    let repo = ResticRepository::new(state.db.pool())
        .get_by_id(id)
        .await
        .map_err(|e| format!("The repository could not be read: {e}"))?
        .ok_or_else(|| "The selected repository does not exist".to_string())?;
    if !is_remote_repository(&repo.repository) {
        return Err(
            "The selected repository is a local path. Choose a remote repository (rest, sftp, \
             s3, rclone, …) so the copy survives the system disk."
                .to_string(),
        );
    }
    Ok(Some(repo))
}

/// Persist a validated policy.
pub async fn update_settings(
    state: &Arc<AppState>,
    settings: OffsiteExportSettings,
) -> Result<OffsiteExportStatus, String> {
    let repo = validate_and_resolve(state, &settings).await?;
    save_settings(&settings).await?;

    let mut stored = load_stored_status().await;
    stored.destination = repo.as_ref().map(|r| r.repository.clone());
    stored.destination_is_remote = repo
        .as_ref()
        .is_some_and(|r| is_remote_repository(&r.repository));
    if !settings.enabled {
        stored.last_error = None;
    }
    save_stored_status(&stored).await?;
    Ok(status(state).await)
}

fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn is_due(status: &StoredStatus, interval_hours: u32) -> bool {
    let Some(last) = status.last_export_at.as_deref().and_then(parse_rfc3339) else {
        return true;
    };
    Utc::now() >= last + Duration::hours(i64::from(interval_hours))
}

fn compute_warning(
    settings: &OffsiteExportSettings,
    stored: &StoredStatus,
    repo: Option<&ResticRepo>,
) -> Option<String> {
    if !settings.enabled {
        return Some(
            "Off-machine export is disabled: the database and configuration exist only on this \
             machine."
                .to_string(),
        );
    }
    let Some(repo) = repo else {
        return Some(
            "No destination repository is selected for the off-machine export.".to_string(),
        );
    };
    if !is_remote_repository(&repo.repository) {
        return Some(
            "The destination repository is a local path; the copy would not survive the system \
             disk."
                .to_string(),
        );
    }
    if let Some(error) = stored.last_error.as_deref().filter(|e| !e.is_empty()) {
        return Some(format!("The last off-machine export failed: {error}"));
    }
    let interval = i64::from(settings.interval_hours.max(MIN_INTERVAL_HOURS));
    if let Some(last) = stored.last_export_at.as_deref().and_then(parse_rfc3339) {
        if Utc::now() > last + Duration::hours(interval * 2) {
            return Some("The last successful off-machine export is overdue.".to_string());
        }
    }
    None
}

async fn load_repo(state: &Arc<AppState>, id: Option<&str>) -> Option<ResticRepo> {
    let id = id?.trim();
    if id.is_empty() {
        return None;
    }
    ResticRepository::new(state.db.pool())
        .get_by_id(id)
        .await
        .ok()
        .flatten()
}

/// Current status, including the live repository destination.
pub async fn status(state: &Arc<AppState>) -> OffsiteExportStatus {
    let settings = load_settings().await;
    let stored = load_stored_status().await;
    let repo = load_repo(state, settings.repository_id.as_deref()).await;

    let destination = repo
        .as_ref()
        .map(|r| r.repository.clone())
        .or_else(|| stored.destination.clone());
    let destination_is_remote = repo
        .as_ref()
        .map(|r| is_remote_repository(&r.repository))
        .unwrap_or(stored.destination_is_remote);
    let warning = compute_warning(&settings, &stored, repo.as_ref());

    let next_due_at = if settings.enabled {
        Some(
            stored
                .last_export_at
                .as_deref()
                .and_then(parse_rfc3339)
                .map(|last| {
                    (last + Duration::hours(i64::from(settings.interval_hours))).to_rfc3339()
                })
                .unwrap_or_else(|| Utc::now().to_rfc3339()),
        )
    } else {
        None
    };

    OffsiteExportStatus {
        settings,
        last_export_at: stored.last_export_at,
        last_snapshot_id: stored.last_snapshot_id,
        last_error: stored.last_error,
        warning,
        destination,
        destination_is_remote,
        running: RUNNING.load(Ordering::SeqCst),
        next_due_at,
    }
}

fn staging_dir() -> PathBuf {
    crate::config::paths::data_dir().join(STAGING_DIR)
}

fn export_file_name(created_at: &str) -> String {
    let id = created_at
        .replace(':', "-")
        .replace('+', "Z")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>();
    format!("homevault-{id}.hvbak")
}

/// Record a failure without notifying: `warn_if_needed` owns the alert and
/// its 24-hour cooldown, so a scheduler retry cannot spam the notification bell.
async fn record_failure(reason: &str) {
    let mut stored = load_stored_status().await;
    stored.last_error = Some(reason.to_string());
    let _ = save_stored_status(&stored).await;
}

/// Run one export now. Returns the new status, or a named error.
pub async fn export_now(state: &Arc<AppState>) -> Result<OffsiteExportStatus, String> {
    if RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("An off-machine export is already running".to_string());
    }
    let _guard = RunningGuard;

    let settings = load_settings().await;
    let repo = match validate_and_resolve(state, &settings).await {
        Ok(Some(repo)) => repo,
        Ok(None) => {
            return Err("Off-machine export is disabled".to_string());
        }
        Err(reason) => {
            record_failure(&reason).await;
            return Err(reason);
        }
    };

    let built =
        match crate::config_backup::build_export_archive(state.db.clone(), false, None).await {
            Ok(built) => built,
            Err(reason) => {
                record_failure(&reason).await;
                return Err(reason);
            }
        };

    let dir = staging_dir();
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        let reason = format!("The staging directory could not be created: {error}");
        record_failure(&reason).await;
        return Err(reason);
    }
    let path = dir.join(export_file_name(&built.created_at));
    if let Err(error) = crate::storage::AtomicWriter::write_bytes(&path, &built.bytes) {
        let reason = format!("The export archive could not be written: {error}");
        record_failure(&reason).await;
        return Err(reason);
    }

    let repo_for_restic = repo.clone();
    let source = dir.to_string_lossy().to_string();
    let job = RESTIC_JOB_ID.to_string();
    let restic: Result<_, String> = match tokio::time::timeout(
        EXPORT_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            ResticService::create_backup_streaming(
                &repo_for_restic,
                &[source],
                None,
                Some(EXPORT_TAG),
                Some(&job),
                &mut |_| {},
            )
        }),
    )
    .await
    {
        Ok(Ok(Ok(result))) => Ok(result),
        Ok(Ok(Err(error))) => Err(error.to_string()),
        Ok(Err(error)) => Err(format!("the restic task failed: {error}")),
        Err(_) => {
            ResticService::cancel_run(RESTIC_JOB_ID);
            Err(format!(
                "The export did not finish within {} minutes; the restic child was cancelled",
                EXPORT_TIMEOUT.as_secs() / 60
            ))
        }
    };

    let _ = tokio::fs::remove_file(&path).await;

    let mut stored = load_stored_status().await;
    stored.destination = Some(repo.repository.clone());
    stored.destination_is_remote = is_remote_repository(&repo.repository);

    match restic {
        Ok(result) => {
            stored.last_export_at = Some(Utc::now().to_rfc3339());
            stored.last_snapshot_id = Some(result.snapshot_id);
            stored.last_error = None;
            save_stored_status(&stored).await?;
            tracing::info!(
                repository = %repo.repository,
                bytes = built.bytes.len(),
                "Off-machine export completed"
            );
            Ok(status(state).await)
        }
        Err(reason) => {
            stored.last_error = Some(reason.clone());
            let _ = save_stored_status(&stored).await;
            // The daily `warn_if_needed` cooldown owns the notification: a
            // scheduler retry every 15 minutes must not spam the bell.
            Err(format!("The off-machine export failed: {reason}"))
        }
    }
}

/// Raise one warning per cooldown when the only copy is local.
pub async fn warn_if_needed(state: &Arc<AppState>) {
    let current = status(state).await;
    // A fresh install ships with the export disabled; the Settings card states
    // that fact. A daily notification on every default box would be noise
    // (and would move notification badges in unrelated screens). Once an admin
    // enables the export, a failure or an overdue run is worth an alert.
    if !current.settings.enabled {
        return;
    }
    let Some(warning) = current.warning.clone() else {
        return;
    };

    let mut stored = load_stored_status().await;
    let recently_warned = stored
        .last_warning_at
        .as_deref()
        .and_then(parse_rfc3339)
        .is_some_and(|last| Utc::now() < last + Duration::hours(WARNING_COOLDOWN_HOURS));
    if recently_warned {
        return;
    }

    let severity = if stored.last_error.is_some() {
        "error"
    } else {
        "warning"
    };
    crate::notification_engine::notify(
        state,
        EVENT_ID,
        "Off-machine backup is not protecting this box",
        &warning,
        severity,
        "backup",
        "offsite_export",
    )
    .await;
    stored.last_warning_at = Some(Utc::now().to_rfc3339());
    let _ = save_stored_status(&stored).await;
}

/// Supervised loop: export when due, warn once a day otherwise.
pub async fn run_scheduler_loop(state: Arc<AppState>) {
    // Let startup settle before touching the filesystem or restic.
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;

    loop {
        let settings = load_settings().await;
        let stored = load_stored_status().await;
        if settings.enabled && is_due(&stored, settings.interval_hours) {
            if let Err(error) = export_now(&state).await {
                tracing::warn!(error = %error, "Scheduled off-machine export failed");
            }
        }
        warn_if_needed(&state).await;
        tokio::time::sleep(std::time::Duration::from_secs(15 * 60)).await;
    }
}
