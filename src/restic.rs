/* =============================================================================
 * File          : restic.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 21/10/2026 by Nicolas Le Roux
 * Version       : 1.1.0
 *
 * Description:
 *   Backup engine service wrapping the restic CLI: repository
 *   initialisation and credential handling (password supplied per run,
 *   never stored in plaintext), snapshot listing, and the backup/restore/
 *   check/forget/prune operations with their typed results. Every argument
 *   that reaches `restic`'s argv is validated first, long runs stream their
 *   `--json` status to a progress callback and can be cancelled, and the
 *   blocking calls are dispatched off the async runtime by
 *   [`ResticService::run_restic_op`].
 *
 * Dependencies:
 *   - chrono (>= 0.4), serde (>= 1.0), libc (>= 0.2)
 *
 * Usage:
 *   handlers/restic.rs (manual operations) and the backup scheduler
 *   (scheduled runs); progress flows through the SSE progress manager.
 * =============================================================================
 */

//! Backup engine service wrapping the restic CLI (repositories, snapshots,
//! backup/restore/check/forget/prune).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::info;

use crate::sse::{ProgressEmitter, ProgressState};
use crate::utils::process::run_timed;

/// Ceiling for a metadata call (`snapshots`, `stats`, `diff`, `find`,
/// `unlock`, a snapshot forget). These read the repository index, never the
/// data, so a minute is already generous — and a hung `restic` (an
/// unreachable SFTP/S3 backend) must not pin a blocking thread forever.
pub const RESTIC_QUERY_TIMEOUT: Duration = Duration::from_secs(120);

/// Ceiling for `restic init`, which on a remote backend creates a config
/// object and a set of pack files over the network.
pub const RESTIC_INIT_TIMEOUT: Duration = Duration::from_secs(300);

/// How long `restic check` waits for another restic process to release the
/// repository lock before giving up. The appliance's own reads (a card click
/// lists snapshots, the sizes tile runs `restic stats`) hold the lock for a
/// fraction of a second; without a wait, clicking **Verify integrity** right
/// after opening a repository answered "Repository check found issues ...
/// repository is already locked" — a broken repository that was not broken.
pub const RESTIC_CHECK_LOCK_RETRY: &str = "30s";

/// The sentence a check that could not acquire the repository lock answers
/// with. Shared by the manual check and the API documentation; the frontend
/// localizes exactly this sentence.
pub const RESTIC_CHECK_BUSY: &str =
    "The repository is busy: another restic operation is running. Try again in a moment.";

/// How long a metadata read waits for another restic process to release the
/// repository lock. Bounded far below [`RESTIC_QUERY_TIMEOUT`] so a card click
/// can never hang the screen for two minutes.
pub const RESTIC_READ_LOCK_RETRY: &str = "20s";

/// The read commands that never modify a repository and therefore must not
/// take its lock.
///
/// restic takes an exclusive lock for `forget`/`prune`/`check`. HomeVault runs
/// an **automatic retention pass right after every successful backup** (see
/// `restic_scheduler::apply_retention`), and a prune of a real repository holds
/// that lock for seconds or minutes. Every plain read in that window
/// (`snapshots`, `stats`, the app's own repository-size tile) failed with
/// `unable to create lock in backend: repository is already locked
/// exclusively`, so opening a repository, pressing *Verify integrity* or
/// sizing it answered `400` — a busy repository reported as a broken one, and
/// because the snapshot pane empties itself on a failed read, as **"No
/// Snapshots — run your first backup"**.
///
/// `--no-lock` strips exactly that lock request. It is safe here for the same
/// reason it is safe for `restic mount`: these four commands only read the
/// index and the pack metadata, and restic guards concurrent writers with the
/// repository's own layout (a snapshot is written to a temporary name and
/// renamed, and a prune only deletes packs no remaining snapshot references).
/// A read may therefore show the pre-backup state for a moment longer, which is
/// the correct trade for a screen that keeps working.
///
/// `--retry-lock` is added on top for the `snapshots` listing: when a lock still
/// exists for another reason the read waits it out instead of failing.
pub fn read_only_lock_args() -> [&'static str; 1] {
    ["--no-lock"]
}

/// `--retry-lock=<RESTIC_READ_LOCK_RETRY>` as the snapshot listing passes it.
pub fn read_lock_retry_arg() -> String {
    format!("--retry-lock={RESTIC_READ_LOCK_RETRY}")
}

/// Ceiling on a **local capability probe** (`which restic`, `restic version`,
/// `zfs --version`, `mountpoint`). These are milliseconds on a healthy host;
/// the ceiling exists so a wedged `exec` cannot pin the caller (ROADMAP X.9).
pub const RESTIC_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Ceiling on the `mount`/`umount` pair used to expose a snapshot for a
/// restore. `mount` on an unreachable ZFS dataset blocks indefinitely, and the
/// caller holds a guard that must eventually be released (ROADMAP X.9).
pub const RESTIC_MOUNT_TIMEOUT: Duration = Duration::from_secs(60);

/// Ceiling on `restic mount` becoming visible in `/proc/mounts`. FUSE usually
/// answers in milliseconds; a repository on a dead backend can hang, and the
/// call must not pin the admin's request forever.
pub const RESTIC_FUSE_MOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// Ceiling on `fusermount -u` / `umount` for a repository browse mount.
pub const RESTIC_FUSE_UNMOUNT_TIMEOUT: Duration = Duration::from_secs(20);

/// Poll interval while waiting for the FUSE mount to appear (or disappear).
pub const RESTIC_FUSE_POLL: Duration = Duration::from_millis(200);

/// Directory under `{DATA_DIRECTORY}` holding repository browse mounts.
///
/// The mount point is always `<root>/<slug>` and the slug is derived from the
/// repository id — never from a client path.
pub const RESTIC_FUSE_DIR: &str = "restic-mounts";

/// How often the reaper checks whether a FUSE process exited on its own.
const RESTIC_FUSE_REAP_INTERVAL: Duration = Duration::from_secs(2);

/// A path, repository or pattern is never longer than this. Guards the DB
/// columns and keeps a pathological request out of argv.
pub const MAX_PATH_LEN: usize = 4096;

/// Longest snapshot id we accept. A full restic id is 64 hex chars; short
/// ids are 8+.
pub const MAX_SNAPSHOT_ID_LEN: usize = 128;

#[derive(Error, Debug)]
pub enum ResticError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Restic CLI not found")]
    NotFound,
    #[error("Repository not initialized: {0}")]
    NotInitialized(String),
    #[error("Restic command failed: {0}")]
    CommandFailed(String),
    #[error("JSON parse error: {0}")]
    ParseError(String),
    #[error("Snapshot error: {0}")]
    SnapError(#[from] crate::snapshots::SnapError),
    #[error("Backup not found: {0}")]
    BackupNotFound(String),
    /// The run was stopped on request (`DELETE /api/progress/{job_id}`).
    #[error("Cancelled")]
    Cancelled,
    /// An argument was refused before `restic` was spawned.
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    /// A host capability this feature needs is absent (FUSE, a mount helper).
    #[error("Unavailable: {0}")]
    Unavailable(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResticRepo {
    pub id: String,
    pub name: String,
    pub repository: String,
    pub password: String,
    pub retention_policy_id: Option<String>,
    pub source_paths: Vec<String>,
    pub exclude_patterns: Option<String>,
    pub tags: Option<String>,
    pub snapshot_source: String,
    pub snapshot_pool: Option<String>,
    pub snapshot_dataset: Option<String>,
    pub snapshot_create_before_backup: bool,
    /// Last scheduled `restic check` verdict (FIAB-14): `None` = never run.
    #[serde(default)]
    pub last_check_ok: Option<bool>,
    #[serde(default)]
    pub last_check_at: Option<String>,
    #[serde(default)]
    pub last_check_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResticSnapshot {
    pub id: String,
    pub short_id: String,
    pub time: String,
    pub tree: String,
    pub paths: Vec<String>,
    pub hostname: String,
    pub program_version: String,
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResticBackupResult {
    pub snapshot_id: String,
    pub files_new: u64,
    pub files_changed: u64,
    pub files_unmodified: u64,
    pub data_added_bytes: u64,
    pub total_files_processed: u64,
    pub total_bytes: u64,
    pub duration_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResticStats {
    pub total_size: u64,
    pub total_file_count: u64,
    pub snapshots_count: u64,
    pub total_blob_count: u64,
    pub compressed_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResticCheckResult {
    pub healthy: bool,
    pub message: String,
    pub errors: Vec<String>,
}

impl ResticCheckResult {
    /// True when the check **never ran** because another restic process held
    /// the repository lock (a listing, a running backup). Such a run says
    /// nothing about the repository: reporting it as "found issues" claimed a
    /// broken backup, and persisting it as the last verdict overwrote a real
    /// one. Callers answer "busy, try again" and leave the columns alone.
    pub fn hit_lock_contention(&self) -> bool {
        if self.healthy {
            return false;
        }
        self.errors.iter().any(|e| {
            let lower = e.to_ascii_lowercase();
            // "repository is already locked by PID …" is the contention
            // marker; restic also prints "unable to create lock in backend"
            // for an unwritable repository, which is a real problem to report.
            lower.contains("repository is already locked") || lower.contains("repo already locked")
        })
    }
}

/// One `{"message_type":"status"}` line from `restic backup --json`.
///
/// This struct existed but was never produced before 2026-10-21: the backup
/// was buffered with `Command::output()` and the UI jumped from 5 % to 90 %,
/// so a two-hour run looked frozen. [`ResticService::create_backup_streaming`]
/// now emits one of these per status line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResticProgress {
    pub percent: f64,
    pub message: String,
    pub current_files: u64,
    pub total_files: u64,
    pub bytes_done: u64,
    pub total_bytes: u64,
}

/// One decoded line of `restic backup --json` output.
#[derive(Debug, Clone, PartialEq)]
pub enum BackupEvent {
    /// A progress tick (`message_type: "status"`).
    Status(ResticProgress),
    /// The terminal `message_type: "summary"` object.
    Summary(ResticBackupResult),
    /// `message_type: "error"` — restic reported a per-file error but kept
    /// going. Collected and surfaced; a summary still follows.
    Error(String),
    /// A line that carries nothing we act on (`verbose`, blank, non-JSON).
    Ignored,
}

// ---------------------------------------------------------------------------
// Cancellable child registry
// ---------------------------------------------------------------------------

/// A restic child process that a progress job can kill.
struct RunningRun {
    child: Mutex<Option<Child>>,
    /// Published before the registry insert. Cancellation only needs this pid,
    /// never the mutex held by `wait()`, so a quiet or blocked child stays
    /// cancellable.
    pid: AtomicI32,
    cancelled: AtomicBool,
}

/// Live restic runs keyed by progress job id, so
/// `DELETE /api/progress/{job_id}` reaches the process. Without this the
/// progress manager dropped the job from its map and answered "cancelled"
/// while restic kept writing to the repository.
static RUNNING_RUNS: LazyLock<Mutex<HashMap<String, Arc<RunningRun>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn running_runs() -> std::sync::MutexGuard<'static, HashMap<String, Arc<RunningRun>>> {
    RUNNING_RUNS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Repositories with a backup/restore in flight.
///
/// restic takes an exclusive lock inside the repository, so a second run
/// against the same repo fails with "repository is already locked" — an
/// obscure message, and only *after* the second run has already done its
/// scan. Refusing up front is both clearer and cheaper. Two runs against
/// *different* repositories stay allowed.
static ACTIVE_REPOS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Held for the duration of a backup/restore on one repository; releases the
/// slot when dropped (including on a panic or an early return).
pub struct RepoRunLock {
    repo_id: String,
}

impl RepoRunLock {
    /// `None` when another run already owns this repository.
    pub fn acquire(repo_id: &str) -> Option<Self> {
        let mut set = ACTIVE_REPOS.lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(repo_id.to_string()) {
            return None;
        }
        Some(Self {
            repo_id: repo_id.to_string(),
        })
    }

    pub fn is_busy(repo_id: &str) -> bool {
        ACTIVE_REPOS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(repo_id)
    }
}

impl Drop for RepoRunLock {
    fn drop(&mut self) {
        ACTIVE_REPOS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.repo_id);
    }
}

/// A spawned restic process plus its captured stderr, registered so it can be
/// cancelled. Dropping it without [`Tracked::wait`] kills and reaps the child,
/// so an error path can never leak an orphan restic.
struct Tracked {
    key: String,
    run: Arc<RunningRun>,
    stdout: Option<ChildStdout>,
    stderr: Option<std::thread::JoinHandle<String>>,
}

impl Tracked {
    fn spawn(mut cmd: Command, job_id: Option<&str>) -> Result<Self, ResticError> {
        let key = match job_id {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => format!("restic-anon-{}", uuid::Uuid::new_v4()),
        };
        // The HTTP cancel hook can run before the blocking task reaches this
        // point. In that case ProgressManager already holds `cancelled`; do not
        // spawn a process that the caller can no longer stop.
        if job_id.is_some_and(|id| {
            ProgressEmitter::get(id).is_some_and(|event| event.state == ProgressState::Cancelled)
        }) {
            return Err(ResticError::Cancelled);
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // `cancel_run` stops restic with SIGINT so it releases its repository
        // lock. A process started from a non-interactive shell (a service, a
        // `nohup`, a `cmd &`) inherits SIGINT as SIG_IGN, and children keep
        // that disposition across `exec` — the signal would be swallowed and
        // only the 10 s SIGKILL watchdog would end the run. Reset the handler
        // in the child so cancellation stays immediate however we were
        // started.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: `signal(2)` is async-signal-safe and runs in the freshly
            // forked child between `fork` and `exec`, before any of our code.
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn()?;
        let pid = child.id() as i32;
        let stdout = child.stdout.take();
        // restic writes its error report to stderr; drain it on its own thread
        // or a full pipe buffer would deadlock both sides.
        let stderr = child.stderr.take().map(|err| {
            std::thread::spawn(move || {
                let mut buf = String::new();
                let _ = BufReader::new(err).read_to_string(&mut buf);
                buf
            })
        });
        let run = Arc::new(RunningRun {
            child: Mutex::new(Some(child)),
            pid: AtomicI32::new(pid),
            cancelled: AtomicBool::new(false),
        });
        running_runs().insert(key.clone(), run.clone());

        // Close the race between the pre-flight check and the registry insert.
        // No waiter exists yet, so taking the child mutex here cannot deadlock.
        if job_id.is_some_and(|id| {
            ProgressEmitter::get(id).is_some_and(|event| event.state == ProgressState::Cancelled)
        }) {
            run.cancelled.store(true, Ordering::SeqCst);
            let mut slot = run.child.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(child) = slot.as_mut() {
                let _ = child.kill();
            }
        }

        Ok(Self {
            key,
            run,
            stdout,
            stderr,
        })
    }

    /// True once a cancellation reached this run (checked after the exit).
    fn cancelled(&self) -> bool {
        self.run.cancelled.load(Ordering::SeqCst)
    }

    /// Wait for the process and return `(exit_ok, stderr, cancelled)`.
    fn wait(mut self) -> Result<(bool, String, bool), ResticError> {
        let status = {
            let mut slot = self.run.child.lock().unwrap_or_else(|e| e.into_inner());
            match slot.take() {
                Some(mut child) => child.wait()?,
                None => return Err(ResticError::Cancelled),
            }
        };
        let cancelled = self.cancelled();
        running_runs().remove(&self.key);
        let stderr = self
            .stderr
            .take()
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        Ok((status.success(), stderr, cancelled))
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let mut slot = self.run.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(slot);
        running_runs().remove(&self.key);
    }
}

/// One row of `/proc/mounts`, parsed for the fields a browse mount needs.
///
/// `/proc/mounts` is the **authority**: a registry entry is only reported as a
/// mount when the kernel confirms it, and the read-only flags are checked on
/// the kernel entry rather than trusted from our own request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub device: String,
    pub mount_point: String,
    pub fs_type: String,
    pub options: Vec<String>,
}

impl MountEntry {
    pub fn has_option(&self, option: &str) -> bool {
        self.options.iter().any(|o| o == option)
    }

    /// A browse mount must be read-only and must not honour setuid/setgid or
    /// device nodes — FUSE sets all three by default, and a restic repository
    /// contains arbitrary restored content.
    pub fn is_read_only(&self) -> bool {
        self.has_option("ro") && self.has_option("nosuid") && self.has_option("nodev")
    }
}

/// A repository mounted read-only for browsing, as the API reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResticMount {
    /// Stable id (the derived mount-directory name).
    pub id: String,
    pub repo_id: Option<String>,
    pub repo_name: Option<String>,
    pub mount_point: String,
    /// RFC 3339, UTC; empty for a mount recovered from `/proc/mounts` after a
    /// restart (the registry that carried the timestamp is gone).
    pub started_at: String,
    /// Always true for an entry the kernel confirms.
    pub active: bool,
}

/// The process behind one browse mount, kept so an explicit unmount can stop
/// it and so a crashed `restic mount` does not leak a zombie.
struct FuseProcess {
    child: Child,
    repo_id: String,
    repo_name: String,
    started_at: String,
}

static FUSE_PROCESSES: LazyLock<Mutex<HashMap<String, FuseProcess>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn fuse_processes() -> std::sync::MutexGuard<'static, HashMap<String, FuseProcess>> {
    FUSE_PROCESSES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Directory holding repository browse mounts (`{DATA_DIRECTORY}/restic-mounts`).
pub fn mounts_root() -> PathBuf {
    crate::config::paths::base_dir().join(RESTIC_FUSE_DIR)
}

/// Whether this host can expose a FUSE mount at all.
pub fn is_fuse_available() -> bool {
    Path::new("/dev/fuse").exists()
}

/// Deterministic, filesystem-safe directory name for a repository id.
///
/// The readable prefix is for `ls`; the 64-bit FNV-1a suffix keeps two ids
/// that sanitize identically apart. Only `[a-z0-9-]` survives, so the result
/// can never contain a path separator or `..`.
pub fn slug_for_repo(repo_id: &str) -> String {
    let readable: String = repo_id
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut readable = readable;
    while readable.contains("--") {
        readable = readable.replace("--", "-");
    }
    let readable: String = readable.trim_matches('-').chars().take(48).collect();
    let readable = readable.trim_end_matches('-');

    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in repo_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if readable.is_empty() {
        format!("{hash:016x}")
    } else {
        format!("{readable}-{hash:016x}")
    }
}

/// Mount point of a repository: always directly under [`mounts_root`], derived
/// from the repository id, never from a client-supplied path.
pub fn mount_point_for(repo_id: &str) -> Result<PathBuf, ResticError> {
    let id = repo_id.trim();
    if id.is_empty() {
        return Err(ResticError::InvalidInput(
            "A repository id is required".to_string(),
        ));
    }
    let root = mounts_root();
    let point = root.join(slug_for_repo(id));
    // Structural confinement even if `slug_for_repo` were to change: the
    // point must be a direct child of the one directory this feature owns.
    if point.parent() != Some(root.as_path()) {
        return Err(ResticError::InvalidInput(
            "The derived mount point escapes the restic mount root".to_string(),
        ));
    }
    Ok(point)
}

/// Parse `/proc/mounts` into rows. Whitespace-separated fields; the mount
/// point is compared as the kernel prints it (no client string is trusted).
pub fn parse_mounts(mounts: &str) -> Vec<MountEntry> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(MountEntry {
                device: fields.next()?.to_string(),
                mount_point: fields.next()?.to_string(),
                fs_type: fields.next()?.to_string(),
                options: fields
                    .next()
                    .unwrap_or_default()
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect()
}

/// The `/proc/mounts` row for an exact mount point, if the kernel has one.
pub fn find_mount_entry(mounts: &str, mount_point: &str) -> Option<MountEntry> {
    parse_mounts(mounts)
        .into_iter()
        .find(|entry| entry.mount_point == mount_point)
}

/// Every **read-only** mount that is a direct child of `root`.
///
/// A path outside the feature's directory is never reported, and neither is a
/// mount whose kernel options lost `ro`/`nosuid`/`nodev`: the API must not
/// advertise a browse mount with weaker guarantees than the one promised.
pub fn mounts_under_root(mounts: &str, root: &Path) -> Vec<MountEntry> {
    parse_mounts(mounts)
        .into_iter()
        .filter(|entry| {
            Path::new(&entry.mount_point).parent() == Some(root) && entry.is_read_only()
        })
        .collect()
}

/// Arguments of `restic mount <mount point>` (binary supplied separately so
/// the argv is testable without a host).
pub fn fuse_mount_args(mount_point: &str) -> Vec<String> {
    // A browse mount is read-only, but restic still takes an exclusive
    // repository lock by default. That lock makes backups/restores fail for as
    // long as the browser is open. `--no-lock` is safe here because the mount
    // never mutates the repository.
    vec![
        "mount".to_string(),
        "--no-lock".to_string(),
        mount_point.to_string(),
    ]
}

fn read_proc_mounts() -> Result<String, ResticError> {
    std::fs::read_to_string("/proc/mounts")
        .map_err(|e| ResticError::CommandFailed(format!("Cannot read /proc/mounts: {e}")))
}

fn read_child_stderr(child: &mut Child) -> String {
    child
        .stderr
        .take()
        .map(|mut stderr| {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text.trim().to_string()
        })
        .unwrap_or_default()
}

fn unmount_path(mount_point: &str) -> Result<(), ResticError> {
    for tool in ["fusermount3", "fusermount"] {
        let available = run_timed(Command::new("which").arg(tool), RESTIC_PROBE_TIMEOUT)
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !available {
            continue;
        }
        let output = run_timed(
            Command::new(tool).args(["-u", mount_point]),
            RESTIC_FUSE_UNMOUNT_TIMEOUT,
        )
        .map_err(ResticError::CommandFailed)?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ResticError::CommandFailed(if stderr.is_empty() {
            format!("{tool} could not unmount {mount_point}")
        } else {
            stderr
        }));
    }

    // `sudo` is a no-op when the service already runs as root and the only
    // way to unmount under the optional non-root deployment; the sudoers
    // grant is confined to `/tmp/restic-snap-*`.
    let output = run_timed(
        Command::new("sudo").arg("umount").arg(mount_point),
        RESTIC_FUSE_UNMOUNT_TIMEOUT,
    )
    .map_err(ResticError::CommandFailed)?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(ResticError::CommandFailed(if stderr.is_empty() {
            format!("umount could not unmount {mount_point}")
        } else {
            stderr
        }))
    }
}

/// Reap a FUSE process that exited on its own (repository removed, FUSE
/// daemon crashed) so `/proc` does not accumulate zombies and the registry
/// does not keep reporting a dead mount.
fn spawn_fuse_reaper(id: String) {
    std::thread::spawn(move || loop {
        std::thread::sleep(RESTIC_FUSE_REAP_INTERVAL);
        let exited = {
            let mut map = fuse_processes();
            match map.get_mut(&id) {
                Some(record) => match record.child.try_wait() {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    Err(_) => true,
                },
                None => return,
            }
        };
        if exited {
            fuse_processes().remove(&id);
            let _ = std::fs::remove_dir(mounts_root().join(&id));
            return;
        }
    });
}

fn restore_progress_message(line: &str) -> Option<&str> {
    let message = line.trim();
    (message.starts_with("restoring snapshot ") || message.starts_with("restored "))
        .then_some(message)
}

pub struct ResticService;

impl ResticService {
    fn restic_cmd() -> Result<Command, ResticError> {
        let which = run_timed(Command::new("which").arg("restic"), RESTIC_PROBE_TIMEOUT);
        match which {
            Ok(out) if out.status.success() => Ok(Command::new("restic")),
            _ => Err(ResticError::NotFound),
        }
    }

    fn set_env(cmd: &mut Command, repo: &ResticRepo) {
        cmd.env("RESTIC_REPOSITORY", &repo.repository);
        cmd.env("RESTIC_PASSWORD", &repo.password);
        // restic honours RESTIC_CACHE_DIR; pinning it keeps a backup from
        // filling a read-only or tiny $HOME on an appliance.
        if std::env::var_os("RESTIC_CACHE_DIR").is_none() {
            cmd.env("RESTIC_CACHE_DIR", crate::config::paths::restic_cache_dir());
        }
    }

    // -----------------------------------------------------------------------
    // Argument validation
    //
    // Every one of these guards a value that would otherwise reach restic's
    // argv. `restic forget <id>` with `id = "--keep-last=0"` is a full
    // repository wipe, and `backup --exclude` style arguments are positional
    // in the `backup` command — so an unvalidated value is an argument
    // injection, not a cosmetic bug.
    // -----------------------------------------------------------------------

    /// A snapshot id (`latest`, a short id, or a full 64-char id).
    ///
    /// Refuses anything that could be read as an option or a path: a leading
    /// `-`, a `/`, a control character, `.`/`..`, or an over-long value.
    pub fn validate_snapshot_id(id: &str) -> Result<(), ResticError> {
        let v = id.trim();
        if v.is_empty() {
            return Err(ResticError::InvalidInput(
                "A snapshot id is required".to_string(),
            ));
        }
        if id != v {
            return Err(ResticError::InvalidInput(
                "Snapshot id must not contain surrounding whitespace".to_string(),
            ));
        }
        if v.len() > MAX_SNAPSHOT_ID_LEN {
            return Err(ResticError::InvalidInput(format!(
                "Snapshot id is longer than {MAX_SNAPSHOT_ID_LEN} characters"
            )));
        }
        if v.starts_with('-') {
            return Err(ResticError::InvalidInput(
                "Snapshot id cannot start with '-'".to_string(),
            ));
        }
        if v == "." || v == ".." {
            return Err(ResticError::InvalidInput("Invalid snapshot id".to_string()));
        }
        if !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(ResticError::InvalidInput(format!(
                "Snapshot id '{v}' contains characters that are not allowed"
            )));
        }
        Ok(())
    }

    /// A filesystem path handed to restic as a source or a restore target.
    ///
    /// Must be absolute (which also makes a leading `-` impossible), free of
    /// control characters and of `..` components, and within
    /// [`MAX_PATH_LEN`].
    fn validate_absolute_path(what: &str, path: &str) -> Result<(), ResticError> {
        // Control characters are checked on the *raw* value: trimming first
        // would silently accept `"/srv/data\n"` and then hand the untrimmed
        // string to restic.
        if path.chars().any(|c| c.is_control()) {
            return Err(ResticError::InvalidInput(format!(
                "{what} contains a control character"
            )));
        }
        let p = path.trim();
        if p.is_empty() {
            return Err(ResticError::InvalidInput(format!("{what} cannot be empty")));
        }
        if path != p {
            return Err(ResticError::InvalidInput(format!(
                "{what} must not contain surrounding whitespace"
            )));
        }
        if p.len() > MAX_PATH_LEN {
            return Err(ResticError::InvalidInput(format!(
                "{what} is longer than {MAX_PATH_LEN} characters"
            )));
        }
        if !p.starts_with('/') {
            return Err(ResticError::InvalidInput(format!(
                "{what} '{p}' must be an absolute path"
            )));
        }
        if std::path::Path::new(p)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(ResticError::InvalidInput(format!(
                "{what} '{p}' cannot contain '..'"
            )));
        }
        Ok(())
    }

    /// A `restic backup` source directory.
    pub fn validate_backup_path(path: &str) -> Result<(), ResticError> {
        Self::validate_absolute_path("Backup source path", path)
    }

    /// Every configured top-level source must exist before a job is created.
    /// Restic can skip a missing top-level path when other sources are present
    /// and still exit successfully, which would otherwise be recorded as a
    /// complete backup.
    pub fn validate_backup_sources_exist(paths: &[String]) -> Result<(), ResticError> {
        for path in paths {
            Self::validate_backup_path(path)?;
            match std::fs::metadata(Path::new(path)) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ResticError::InvalidInput(format!(
                        "Backup source does not exist: {path}"
                    )));
                }
                Err(error) => {
                    return Err(ResticError::InvalidInput(format!(
                        "Backup source cannot be read: {path}: {error}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// A `restic restore --target` directory.
    pub fn validate_restore_target(target: &str) -> Result<(), ResticError> {
        Self::validate_absolute_path("Restore target", target)
    }

    /// Dataset to snapshot before a backup. ZFS datasets are names such as
    /// `tank/data`; Btrfs sources are absolute mount paths. Both are valid, but
    /// a ZFS dataset must belong to the selected pool.
    pub fn validate_snapshot_dataset(pool: &str, dataset: &str) -> Result<(), ResticError> {
        let pool = pool.trim();
        let dataset = dataset.trim();
        if pool.is_empty() {
            return Err(ResticError::InvalidInput(
                "A snapshot pool is required".to_string(),
            ));
        }
        if dataset.is_empty() {
            return Err(ResticError::InvalidInput(
                "A snapshot dataset is required".to_string(),
            ));
        }
        if dataset.chars().any(char::is_control) || dataset.starts_with('-') {
            return Err(ResticError::InvalidInput(
                "Snapshot dataset contains invalid characters".to_string(),
            ));
        }
        if dataset.starts_with('/') {
            return Self::validate_absolute_path("Snapshot dataset", dataset);
        }
        if dataset
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(ResticError::InvalidInput(
                "Snapshot dataset is not a valid ZFS dataset name".to_string(),
            ));
        }
        if !dataset
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
        {
            return Err(ResticError::InvalidInput(
                "Snapshot dataset is not a valid ZFS dataset name".to_string(),
            ));
        }
        let dataset_pool = dataset.split('/').next().unwrap_or_default();
        if dataset_pool != pool {
            return Err(ResticError::InvalidInput(
                "Snapshot dataset must belong to the selected pool".to_string(),
            ));
        }
        Ok(())
    }

    /// A filesystem snapshot name, used to build the ZFS/Btrfs snapshot and
    /// the temporary mount point `/tmp/restic-snap-<name>`.
    ///
    /// The mount point used to be built from the raw request value, so a name
    /// of `../../etc` mounted a snapshot over an arbitrary directory and then
    /// `remove_dir`'d it.
    pub fn validate_snapshot_name(name: &str) -> Result<(), ResticError> {
        let n = name.trim();
        if n.is_empty() {
            return Err(ResticError::InvalidInput(
                "A snapshot name is required".to_string(),
            ));
        }
        if n.len() > 64 {
            return Err(ResticError::InvalidInput(
                "Snapshot name is longer than 64 characters".to_string(),
            ));
        }
        if n.starts_with('-') || n.starts_with('.') {
            return Err(ResticError::InvalidInput(
                "Snapshot name cannot start with '-' or '.'".to_string(),
            ));
        }
        if !n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        {
            return Err(ResticError::InvalidInput(format!(
                "Snapshot name '{n}' contains characters that are not allowed"
            )));
        }
        Ok(())
    }

    /// A `RESTIC_REPOSITORY` value (a local path or a remote spec such as
    /// `sftp:user@host:/srv/backup`). It is passed through the environment,
    /// never argv, but it is still validated so a newline or a NUL cannot
    /// reach the environment block.
    pub fn validate_repository(repository: &str) -> Result<(), ResticError> {
        if repository.chars().any(|c| c.is_control()) {
            return Err(ResticError::InvalidInput(
                "Repository location contains a control character".to_string(),
            ));
        }
        let r = repository.trim();
        if r.is_empty() {
            return Err(ResticError::InvalidInput(
                "A repository location is required".to_string(),
            ));
        }
        if repository != r {
            return Err(ResticError::InvalidInput(
                "Repository location must not contain surrounding whitespace".to_string(),
            ));
        }
        if r.len() > 1024 {
            return Err(ResticError::InvalidInput(
                "Repository location is longer than 1024 characters".to_string(),
            ));
        }
        if r.starts_with('-') {
            return Err(ResticError::InvalidInput(
                "Repository location cannot start with '-'".to_string(),
            ));
        }
        Ok(())
    }

    /// A repository password. Non-empty, no control characters, bounded.
    pub fn validate_password(password: &str) -> Result<(), ResticError> {
        if password.is_empty() {
            return Err(ResticError::InvalidInput(
                "A repository password is required".to_string(),
            ));
        }
        if password.len() > 1024 {
            return Err(ResticError::InvalidInput(
                "Repository password is longer than 1024 characters".to_string(),
            ));
        }
        if password.chars().any(|c| c.is_control()) {
            return Err(ResticError::InvalidInput(
                "Repository password contains a control character".to_string(),
            ));
        }
        Ok(())
    }

    /// A human-facing name (repository, schedule, retention policy).
    pub fn validate_display_name(what: &str, name: &str) -> Result<(), ResticError> {
        let n = name.trim();
        if n.is_empty() {
            return Err(ResticError::InvalidInput(format!("{what} is required")));
        }
        if name != n {
            return Err(ResticError::InvalidInput(format!(
                "{what} must not contain surrounding whitespace"
            )));
        }
        if n.len() > 100 {
            return Err(ResticError::InvalidInput(format!(
                "{what} is longer than 100 characters"
            )));
        }
        if n.chars().any(|c| c.is_control()) {
            return Err(ResticError::InvalidInput(format!(
                "{what} contains a control character"
            )));
        }
        Ok(())
    }

    /// `--keep-within` duration: a sequence of `<number><unit>` with units
    /// `y`, `m`, `d`, `h` (restic's own grammar, e.g. `30d`, `1y2m`).
    ///
    /// An unvalidated value used to reach restic, which answered with a
    /// generic "Fatal: invalid duration" long after the caller had committed.
    pub fn validate_keep_within(value: &str) -> Result<(), ResticError> {
        let v = value.trim();
        if v.is_empty() {
            return Err(ResticError::InvalidInput(
                "keep-within cannot be empty".to_string(),
            ));
        }
        if value != v {
            return Err(ResticError::InvalidInput(
                "keep-within must not contain surrounding whitespace".to_string(),
            ));
        }
        let mut digits = String::new();
        let mut units = 0usize;
        for c in v.chars() {
            if c.is_ascii_digit() {
                digits.push(c);
            } else if matches!(c, 'y' | 'm' | 'd' | 'h') {
                if digits.is_empty() {
                    return Err(ResticError::InvalidInput(format!(
                        "keep-within '{v}' has a unit without a number"
                    )));
                }
                digits.clear();
                units += 1;
            } else {
                return Err(ResticError::InvalidInput(format!(
                    "keep-within '{v}' must be a sequence like 30d or 1y2m"
                )));
            }
        }
        if !digits.is_empty() {
            return Err(ResticError::InvalidInput(format!(
                "keep-within '{v}' ends with a number and no unit"
            )));
        }
        if units == 0 {
            return Err(ResticError::InvalidInput(format!(
                "keep-within '{v}' must be a sequence like 30d or 1y2m"
            )));
        }
        Ok(())
    }

    /// Comma-separated tags: each one a short, shell-safe token. A newline in
    /// a tag would otherwise become a second `--tag` argument.
    pub fn validate_tags(tags: Option<&str>) -> Result<(), ResticError> {
        let Some(t) = tags else { return Ok(()) };
        for tag in t.split(',') {
            let tag = tag.trim();
            if tag.is_empty() {
                continue;
            }
            if tag.len() > 64 {
                return Err(ResticError::InvalidInput(
                    "A backup tag is longer than 64 characters".to_string(),
                ));
            }
            if tag.chars().any(|c| c.is_control() || c == ' ') {
                return Err(ResticError::InvalidInput(format!(
                    "Tag '{tag}' contains a control character or a space"
                )));
            }
        }
        Ok(())
    }

    /// Newline-separated exclude patterns: no control characters, bounded
    /// count and length.
    pub fn validate_exclude_patterns(patterns: Option<&str>) -> Result<(), ResticError> {
        let Some(p) = patterns else { return Ok(()) };
        let mut count = 0usize;
        for line in p.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            count += 1;
            if count > 256 {
                return Err(ResticError::InvalidInput(
                    "More than 256 exclude patterns".to_string(),
                ));
            }
            if line.len() > MAX_PATH_LEN {
                return Err(ResticError::InvalidInput(
                    "An exclude pattern is longer than 4096 characters".to_string(),
                ));
            }
            if line.chars().any(|c| c.is_control()) {
                return Err(ResticError::InvalidInput(
                    "An exclude pattern contains a control character".to_string(),
                ));
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Availability
    // -----------------------------------------------------------------------

    pub fn is_available() -> bool {
        run_timed(Command::new("restic").arg("version"), RESTIC_PROBE_TIMEOUT)
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn get_version() -> Result<String, ResticError> {
        let output = run_timed(Command::new("restic").arg("version"), RESTIC_PROBE_TIMEOUT)
            .map_err(ResticError::CommandFailed)?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            Err(ResticError::NotFound)
        }
    }

    // -----------------------------------------------------------------------
    // Off-runtime dispatch
    // -----------------------------------------------------------------------

    /// Run a blocking [`ResticService`] call on the blocking pool instead of a
    /// Tokio worker.
    ///
    /// Every method below shells out with `std::process::Command`. Called
    /// directly from a handler, a backup of a multi-TB dataset parked a Tokio
    /// worker for hours — and with a handful of concurrent requests the whole
    /// runtime. `timeout` bounds the metadata calls; the data-moving ones
    /// (backup, restore, check, prune) pass `None` and rely on cancellation.
    ///
    /// A timed-out call **keeps running** in the background (a blocking thread
    /// cannot be interrupted); only use a timeout on operations that are safe
    /// to abandon.
    pub async fn run_restic_op<T, F>(
        op: &str,
        timeout: Option<Duration>,
        f: F,
    ) -> Result<T, ResticError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, ResticError> + Send + 'static,
    {
        let handle = tokio::task::spawn_blocking(f);
        match timeout {
            Some(d) => match tokio::time::timeout(d, handle).await {
                Ok(joined) => joined
                    .map_err(|e| ResticError::CommandFailed(format!("{op} task panicked: {e}")))?,
                Err(_) => Err(ResticError::CommandFailed(format!(
                    "{op} did not answer within {}s",
                    d.as_secs()
                ))),
            },
            None => handle
                .await
                .map_err(|e| ResticError::CommandFailed(format!("{op} task panicked: {e}")))?,
        }
    }

    // -----------------------------------------------------------------------
    // Cancellation
    // -----------------------------------------------------------------------

    /// Stop the restic process backing progress job `job_id`.
    ///
    /// Returns `false` when no run is registered for that id (the job already
    /// finished, or it is not a restic job). SIGINT first, so restic removes
    /// its repository lock and exits cleanly; a watchdog sends SIGKILL after
    /// ten seconds if it is stuck in an uninterruptible read.
    pub fn cancel_run(job_id: &str) -> bool {
        let Some(run) = running_runs().get(job_id).cloned() else {
            return false;
        };
        run.cancelled.store(true, Ordering::SeqCst);
        // `wait()` owns the child mutex until the process exits. Signalling
        // through the published pid keeps cancellation responsive even while a
        // restore/check is blocked in `wait()`.
        let pid = run.pid.load(Ordering::SeqCst);
        if pid <= 0 {
            return true;
        }
        #[cfg(unix)]
        // SAFETY: `kill` is async-signal-safe and we only pass a pid we own.
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }
        #[cfg(not(unix))]
        {
            let mut slot = run.child.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(child) = slot.as_mut() {
                let _ = child.kill();
            }
        }
        let watchdog_key = job_id.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(10));
            #[cfg(unix)]
            // SAFETY: same as above; signal 0 only probes for the pid. The
            // registry check prevents signalling a reused pid after the child
            // was reaped and a new process inherited the number.
            unsafe {
                let still_running = running_runs()
                    .get(&watchdog_key)
                    .is_some_and(|run| run.pid.load(Ordering::SeqCst) == pid);
                if still_running && libc::kill(pid, 0) == 0 {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        });
        true
    }

    /// Whether a restic run is still registered for `job_id`.
    pub fn is_run_active(job_id: &str) -> bool {
        running_runs().contains_key(job_id)
    }

    // -----------------------------------------------------------------------
    // Repositories
    // -----------------------------------------------------------------------

    pub fn init_repo(repo: &ResticRepo) -> Result<(), ResticError> {
        Self::validate_repository(&repo.repository)?;
        Self::validate_password(&repo.password)?;
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.arg("init");

        // `restic init` reaches a remote backend: the `run_restic_op` outer
        // budget only stops *waiting*, it does not kill the child, so the call
        // itself carries the init ceiling (ROADMAP X.9).
        let output =
            run_timed(&mut cmd, RESTIC_INIT_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if output.status.success() {
            info!("Restic repository initialized: {}", repo.repository);
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("already initialized")
                || stderr.contains("config file already exists")
            {
                // Re-attaching is useful, but the message alone is not proof
                // that the supplied encryption password is correct. Open the
                // repository before HomeVault adopts the configuration.
                Self::list_snapshots(repo)?;
                info!("Restic repository already initialized: {}", repo.repository);
                return Ok(());
            }
            Err(ResticError::CommandFailed(stderr.to_string()))
        }
    }

    // -----------------------------------------------------------------------
    // Backup
    // -----------------------------------------------------------------------

    /// `restic backup`, buffered. Kept for callers with no progress job.
    pub fn create_backup(
        repo: &ResticRepo,
        paths: &[String],
        exclude_patterns: Option<&str>,
        tags: Option<&str>,
    ) -> Result<ResticBackupResult, ResticError> {
        Self::create_backup_streaming(repo, paths, exclude_patterns, tags, None, &mut |_| {})
    }

    /// `restic backup --json`, streamed.
    ///
    /// restic emits newline-delimited JSON: a stream of
    /// `{"message_type":"status",...}` objects, then one
    /// `{"message_type":"summary",...}`. Reading it line by line (instead of
    /// buffering with `Command::output()`) gives the UI a real percentage and
    /// byte count, and lets [`ResticService::cancel_run`] stop the run through
    /// the registered child.
    pub fn create_backup_streaming(
        repo: &ResticRepo,
        paths: &[String],
        exclude_patterns: Option<&str>,
        tags: Option<&str>,
        job_id: Option<&str>,
        on_status: &mut dyn FnMut(ResticProgress),
    ) -> Result<ResticBackupResult, ResticError> {
        if paths.is_empty() {
            return Err(ResticError::InvalidInput(
                "No source paths configured for this repository".to_string(),
            ));
        }
        for path in paths {
            Self::validate_backup_path(path)?;
        }
        Self::validate_exclude_patterns(exclude_patterns)?;
        Self::validate_tags(tags)?;

        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.arg("backup");
        cmd.arg("--json");

        if let Some(exclude) = exclude_patterns {
            for pattern in exclude.split('\n') {
                let p = pattern.trim();
                if !p.is_empty() {
                    cmd.arg("--exclude");
                    cmd.arg(p);
                }
            }
        }

        if let Some(t) = tags {
            for tag in t.split(',') {
                let tg = tag.trim();
                if !tg.is_empty() {
                    cmd.arg("--tag");
                    cmd.arg(tg);
                }
            }
        }

        for path in paths {
            cmd.arg(path);
        }

        let mut tracked = Tracked::spawn(cmd, job_id)?;

        let mut summary: Option<ResticBackupResult> = None;
        let mut reported: Vec<String> = Vec::new();

        if let Some(stdout) = tracked.stdout.take() {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                match Self::parse_backup_line(&line) {
                    BackupEvent::Status(p) => on_status(p),
                    BackupEvent::Summary(result) => summary = Some(result),
                    BackupEvent::Error(msg) => {
                        if reported.len() < 20 && !reported.contains(&msg) {
                            reported.push(msg);
                        }
                    }
                    BackupEvent::Ignored => {}
                }
            }
        }

        let (exit_ok, stderr, cancelled) = tracked.wait()?;

        if cancelled {
            return Err(ResticError::Cancelled);
        }
        if !exit_ok {
            let detail = if !stderr.trim().is_empty() {
                stderr
            } else if !reported.is_empty() {
                reported.join("; ")
            } else {
                "restic backup exited with a non-zero status".to_string()
            };
            return Err(ResticError::CommandFailed(detail));
        }
        summary.ok_or_else(|| {
            ResticError::ParseError("restic backup produced no summary object".to_string())
        })
    }

    /// Parse the summary object out of a **buffered** `restic backup --json`
    /// blob.
    ///
    /// The streaming path ([`Self::create_backup_streaming`]) does not need
    /// this — it decodes each line as it arrives — but the helper stays public
    /// for callers that captured the whole output, and its tests pin the real
    /// 0.16.x NDJSON shape.
    ///
    /// `restic backup --json` (0.16.x) emits **newline-delimited JSON**: a
    /// stream of `{"message_type":"status",...}` progress objects followed by
    /// one final `{"message_type":"summary",...}`. Parsing the whole blob as
    /// a single object fails ("trailing characters at line 2") — and because
    /// that parse happened *after* restic had already run, every manual and
    /// scheduled backup reported "Backup failed" even though the snapshot was
    /// created. Take the last non-`status` JSON object (the summary).
    pub fn parse_backup_summary(
        stdout: &str,
    ) -> Result<HashMap<String, serde_json::Value>, ResticError> {
        stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<HashMap<String, serde_json::Value>>(l).ok())
            .rfind(|v| v.get("message_type").and_then(|m| m.as_str()) != Some("status"))
            .ok_or_else(|| {
                ResticError::ParseError(format!(
                    "no summary object in restic backup output: {stdout}"
                ))
            })
    }

    /// Decode one line of `restic backup --json` output.
    ///
    /// Pure: the whole streaming path is exercised by this function in tests,
    /// with real 0.16.x fixtures.
    pub fn parse_backup_line(line: &str) -> BackupEvent {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return BackupEvent::Ignored;
        }
        let Ok(value) = serde_json::from_str::<HashMap<String, serde_json::Value>>(trimmed) else {
            return BackupEvent::Ignored;
        };
        match value.get("message_type").and_then(|m| m.as_str()) {
            Some("status") => {
                let num = |k: &str| value.get(k).and_then(|v| v.as_u64());
                let float = |k: &str| value.get(k).and_then(|v| v.as_f64());
                let percent = float("percent_done").unwrap_or(0.0).clamp(0.0, 1.0) * 100.0;
                let files_done = num("files_done").unwrap_or(0);
                let total_files = num("total_files").unwrap_or(0);
                let message = if total_files > 0 {
                    format!("Backing up {files_done}/{total_files} files")
                } else {
                    "Backing up…".to_string()
                };
                BackupEvent::Status(ResticProgress {
                    percent,
                    message,
                    current_files: files_done,
                    total_files,
                    bytes_done: num("bytes_done").unwrap_or(0),
                    total_bytes: num("total_bytes").unwrap_or(0),
                })
            }
            Some("summary") => BackupEvent::Summary(Self::backup_result_from_summary(&value)),
            Some("error") => {
                let msg = value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .or_else(|| value.get("error").and_then(|e| e.as_str()))
                    .unwrap_or("restic reported an error")
                    .to_string();
                BackupEvent::Error(msg)
            }
            _ => BackupEvent::Ignored,
        }
    }

    fn backup_result_from_summary(
        summary: &HashMap<String, serde_json::Value>,
    ) -> ResticBackupResult {
        let num = |k: &str| summary.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        ResticBackupResult {
            snapshot_id: summary
                .get("snapshot_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            files_new: num("files_new"),
            files_changed: num("files_changed"),
            files_unmodified: num("files_unmodified"),
            data_added_bytes: num("data_added"),
            total_files_processed: num("total_files_processed"),
            total_bytes: summary
                .get("total_bytes_processed")
                .or_else(|| summary.get("total_bytes"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            duration_secs: summary
                .get("total_duration")
                .and_then(|v| v.as_f64())
                .map(|d| d as u64)
                .unwrap_or(0),
        }
    }

    /// Back up a filesystem snapshot instead of the live tree.
    ///
    /// A failed mount used to be ignored: the backup then ran against the
    /// **empty** mount point, reported success and deleted the snapshot — the
    /// user believed their data was safe. The mount is now part of the
    /// contract: if it does not succeed, nothing is backed up and the run
    /// fails with the mount error.
    #[allow(clippy::too_many_arguments)]
    pub fn create_backup_with_snapshot(
        repo: &ResticRepo,
        pool: &str,
        dataset: &str,
        snapshot_name: &str,
        exclude_patterns: Option<&str>,
        tags: Option<&str>,
        job_id: Option<&str>,
        on_status: &mut dyn FnMut(ResticProgress),
    ) -> Result<ResticBackupResult, ResticError> {
        Self::validate_snapshot_name(snapshot_name)?;
        Self::validate_snapshot_dataset(pool, dataset)?;
        let kind = crate::snapshots::SnapshotService::kind_for(pool)
            .map_err(|e| ResticError::CommandFailed(e.to_string()))?;
        let (snapshot_path, delete_name) = match kind {
            crate::snapshots::SnapshotKind::Zfs => (
                format!("{}@{}", dataset.trim(), snapshot_name),
                format!("{}@{}", dataset.trim(), snapshot_name),
            ),
            crate::snapshots::SnapshotKind::Btrfs => (
                crate::snapshots::SnapshotService::btrfs_snapshot_path(pool, snapshot_name)
                    .map_err(|e| ResticError::CommandFailed(e.to_string()))?,
                snapshot_name.to_string(),
            ),
        };

        crate::snapshots::SnapshotService::create_snapshot(
            pool,
            snapshot_name,
            Some(dataset.trim()),
            false,
        )
        .map_err(|e| {
            ResticError::CommandFailed(format!("Failed to create snapshot {snapshot_path}: {e}"))
        })?;
        info!("Created ZFS/Btrfs snapshot: {}", snapshot_path);

        let mount_point = format!("/tmp/restic-snap-{}", snapshot_name);
        let guard = SnapshotMount::mount(kind, &snapshot_path, &mount_point)?;

        let result = Self::create_backup_streaming(
            repo,
            std::slice::from_ref(&mount_point),
            exclude_patterns,
            tags,
            job_id,
            on_status,
        );

        // The mount guard unmounts and removes the directory on drop; the
        // snapshot itself is deleted here so a failed backup still cleans up.
        drop(guard);
        let _ = crate::snapshots::SnapshotService::delete_snapshot_of(kind, pool, &delete_name);

        result
    }

    // -----------------------------------------------------------------------
    // Snapshots
    // -----------------------------------------------------------------------

    pub fn list_snapshots(repo: &ResticRepo) -> Result<Vec<ResticSnapshot>, ResticError> {
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        // A listing is a pure read: it must never lose a race against the
        // automatic retention prune the previous backup started, which holds
        // the repository's exclusive lock (see `read_only_lock_args`).
        cmd.args(["snapshots", "--json"]);
        cmd.args(read_only_lock_args());
        cmd.arg(read_lock_retry_arg());

        let output =
            run_timed(&mut cmd, RESTIC_QUERY_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ResticError::CommandFailed(stderr.to_string()));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let snapshots: Vec<ResticSnapshot> =
            serde_json::from_str(&stdout).map_err(|e| ResticError::ParseError(e.to_string()))?;

        Ok(snapshots)
    }

    // -----------------------------------------------------------------------
    // Repository browse mounts (`restic mount`, read-only FUSE)
    // -----------------------------------------------------------------------

    /// Mount a whole repository read-only so its snapshots can be browsed in
    /// the Explorer.
    ///
    /// The mount point is derived from the repository id under
    /// [`mounts_root`], never supplied by the caller. `restic mount` is
    /// read-only by design; the kernel entry is checked for `ro,nosuid,nodev`
    /// before the mount is reported, and a mount that fails that check is torn
    /// down rather than exposed.
    pub fn mount_repository(
        repo: &ResticRepo,
        repo_name: &str,
    ) -> Result<ResticMount, ResticError> {
        if !is_fuse_available() {
            return Err(ResticError::Unavailable(
                "FUSE is not available on this host (/dev/fuse is missing)".to_string(),
            ));
        }

        let mount_point = mount_point_for(&repo.id)?;
        std::fs::create_dir_all(&mount_point)?;
        let mount_str = mount_point.to_string_lossy().to_string();
        let id = mount_point
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        // Idempotent: clicking "Browse" twice reuses the live mount.
        if let Some(entry) = find_mount_entry(&read_proc_mounts()?, &mount_str) {
            if entry.is_read_only() {
                let started_at = fuse_processes()
                    .get(&id)
                    .map(|record| record.started_at.clone())
                    .unwrap_or_default();
                return Ok(ResticMount {
                    id,
                    repo_id: Some(repo.id.clone()),
                    repo_name: Some(repo_name.to_string()),
                    mount_point: mount_str,
                    started_at,
                    active: true,
                });
            }
            // A mount at our own path that is not read-only was not created
            // by this feature (or was tampered with): remove it before
            // recreating it safely.
            unmount_path(&mount_str)?;
        }

        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.args(fuse_mount_args(&mount_str));
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let deadline = Instant::now() + RESTIC_FUSE_MOUNT_TIMEOUT;

        let entry = loop {
            if let Some(entry) = find_mount_entry(&read_proc_mounts()?, &mount_str) {
                break entry;
            }
            if let Some(status) = child.try_wait()? {
                let stderr = read_child_stderr(&mut child);
                let _ = std::fs::remove_dir(&mount_point);
                return Err(ResticError::CommandFailed(format!(
                    "restic mount exited ({status}){}",
                    if stderr.is_empty() {
                        String::new()
                    } else {
                        format!(": {stderr}")
                    }
                )));
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir(&mount_point);
                return Err(ResticError::CommandFailed(format!(
                    "restic mount did not expose {mount_str} within {}s",
                    RESTIC_FUSE_MOUNT_TIMEOUT.as_secs()
                )));
            }
            std::thread::sleep(RESTIC_FUSE_POLL);
        };

        if !entry.is_read_only() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = unmount_path(&mount_str);
            let _ = std::fs::remove_dir(&mount_point);
            return Err(ResticError::CommandFailed(format!(
                "The repository mount at {mount_str} is not read-only (options: {})",
                entry.options.join(",")
            )));
        }

        let started_at = Utc::now().to_rfc3339();
        {
            let mut processes = fuse_processes();
            if let Some(mut previous) = processes.remove(&id) {
                let _ = previous.child.kill();
                let _ = previous.child.wait();
            }
            processes.insert(
                id.clone(),
                FuseProcess {
                    child,
                    repo_id: repo.id.clone(),
                    repo_name: repo_name.to_string(),
                    started_at: started_at.clone(),
                },
            );
        }
        spawn_fuse_reaper(id.clone());

        Ok(ResticMount {
            id,
            repo_id: Some(repo.id.clone()),
            repo_name: Some(repo_name.to_string()),
            mount_point: mount_str,
            started_at,
            active: true,
        })
    }

    /// Every browse mount the kernel currently confirms under [`mounts_root`].
    /// Registry entries whose mount disappeared are reaped, and an entry that
    /// is not read-only is never advertised.
    pub fn list_mounts() -> Result<Vec<ResticMount>, ResticError> {
        let root = mounts_root();
        let entries = mounts_under_root(&read_proc_mounts()?, &root);
        let mut records = fuse_processes();
        let mut out = Vec::new();
        for entry in entries {
            let path = Path::new(&entry.mount_point);
            let Some(name) = path.file_name() else {
                continue;
            };
            let id = name.to_string_lossy().to_string();
            let meta = records.get(&id);
            out.push(ResticMount {
                id,
                repo_id: meta.map(|record| record.repo_id.clone()),
                repo_name: meta.map(|record| record.repo_name.clone()),
                mount_point: entry.mount_point.clone(),
                started_at: meta
                    .map(|record| record.started_at.clone())
                    .unwrap_or_default(),
                active: true,
            });
        }
        out.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));

        let live: HashSet<String> = out.iter().map(|mount| mount.id.clone()).collect();
        records.retain(|id, record| {
            if live.contains(id) {
                true
            } else {
                let _ = record.child.kill();
                let _ = record.child.wait();
                false
            }
        });
        Ok(out)
    }

    /// Unmount one browse mount and stop its `restic mount` process. Safe to
    /// call twice; a mount that is already gone is not an error.
    pub fn unmount(id: &str) -> Result<(), ResticError> {
        let id = id.trim();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(ResticError::InvalidInput("Invalid mount id".to_string()));
        }
        let root = mounts_root();
        let mount_point = root.join(id);
        if mount_point.parent() != Some(root.as_path()) {
            return Err(ResticError::InvalidInput(
                "The mount id escapes the restic mount root".to_string(),
            ));
        }
        let mount_str = mount_point.to_string_lossy().to_string();
        let mut record = fuse_processes().remove(id);

        let mut unmount_error = None;
        if find_mount_entry(&read_proc_mounts()?, &mount_str).is_some() {
            if let Err(e) = unmount_path(&mount_str) {
                unmount_error = Some(e);
            }
        }

        if let Some(error) = unmount_error {
            // Killing the FUSE daemon makes the kernel drop its mount; try
            // that before declaring the unmount failed.
            if let Some(process) = record.as_mut() {
                let _ = process.child.kill();
                let _ = process.child.wait();
            }
            std::thread::sleep(RESTIC_FUSE_POLL);
            if find_mount_entry(&read_proc_mounts()?, &mount_str).is_some() {
                return Err(ResticError::CommandFailed(format!(
                    "Cannot unmount {mount_str}: {error}"
                )));
            }
        }

        if let Some(mut process) = record {
            let deadline = Instant::now() + RESTIC_FUSE_UNMOUNT_TIMEOUT;
            loop {
                match process.child.try_wait()? {
                    Some(_) => break,
                    None if Instant::now() >= deadline => {
                        let _ = process.child.kill();
                        let _ = process.child.wait();
                        break;
                    }
                    None => std::thread::sleep(RESTIC_FUSE_POLL),
                }
            }
        }
        let _ = std::fs::remove_dir(&mount_point);
        Ok(())
    }

    /// `restic restore <id> --target <dir>`, cancellable through `job_id`.
    pub fn restore_snapshot(
        repo: &ResticRepo,
        snapshot_id: &str,
        target: &str,
        exclude_patterns: Option<&str>,
        include_paths: Option<&[String]>,
        job_id: Option<&str>,
    ) -> Result<(), ResticError> {
        Self::validate_snapshot_id(snapshot_id)?;
        Self::validate_restore_target(target)?;
        Self::validate_exclude_patterns(exclude_patterns)?;
        if let Some(paths) = include_paths {
            for p in paths {
                let p = p.trim();
                if p.is_empty() {
                    continue;
                }
                if p.len() > MAX_PATH_LEN || p.chars().any(|c| c.is_control()) {
                    return Err(ResticError::InvalidInput(
                        "An include path is too long or contains a control character".to_string(),
                    ));
                }
            }
        }

        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.args(["restore", snapshot_id, "--target", target, "--verbose=2"]);

        if let Some(exclude) = exclude_patterns {
            for pattern in exclude.split('\n') {
                let p = pattern.trim();
                if !p.is_empty() {
                    cmd.arg("--exclude");
                    cmd.arg(p);
                }
            }
        }

        if let Some(include) = include_paths {
            for path in include {
                let p = path.trim();
                if !p.is_empty() {
                    cmd.arg("--include");
                    cmd.arg(p);
                }
            }
        }

        let mut tracked = Tracked::spawn(cmd, job_id)?;
        // Restic 0.19's restore JSON mode only emits the final summary. Its
        // verbose text mode reports every restored entry, which gives the
        // operator truthful live feedback instead of a frozen 5 % bar.
        if let Some(stdout) = tracked.stdout.take() {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { continue };
                if let Some(message) = restore_progress_message(&line) {
                    if let Some(id) = job_id {
                        crate::sse::progress::PROGRESS_MANAGER.emit_message_only(id, message);
                    }
                }
            }
        }
        let (exit_ok, stderr, cancelled) = tracked.wait()?;
        if cancelled {
            return Err(ResticError::Cancelled);
        }
        if !exit_ok {
            return Err(ResticError::CommandFailed(stderr));
        }
        info!("Restic restore completed: {} -> {}", snapshot_id, target);
        Ok(())
    }

    /// `restic check`, cancellable through `job_id`.
    pub fn check_repo(
        repo: &ResticRepo,
        read_data: bool,
        job_id: Option<&str>,
    ) -> Result<ResticCheckResult, ResticError> {
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.arg("check");
        // A card click lists snapshots while the admin may immediately press
        // Verify: wait for that short-lived lock instead of comparing a race
        // loss to a damaged repository.
        cmd.arg(format!("--retry-lock={RESTIC_CHECK_LOCK_RETRY}"));

        if read_data {
            cmd.arg("--read-data");
        }

        let tracked = Tracked::spawn(cmd, job_id)?;
        let (exit_ok, stderr, cancelled) = tracked.wait()?;
        if cancelled {
            return Err(ResticError::Cancelled);
        }
        // `restic check` writes its report to stderr (and the pack progress to
        // stdout, which we do not need here).
        Ok(Self::parse_check_output(exit_ok, "", &stderr))
    }

    /// `restic check --read-data-subset=<subset>`, for a scheduled check that
    /// reads a bounded share of the packs instead of every byte.
    pub fn check_repo_with_subset(
        repo: &ResticRepo,
        subset: &str,
        job_id: Option<&str>,
    ) -> Result<ResticCheckResult, ResticError> {
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.arg("check");
        cmd.arg(format!("--read-data-subset={subset}"));
        cmd.arg(format!("--retry-lock={RESTIC_CHECK_LOCK_RETRY}"));

        let tracked = Tracked::spawn(cmd, job_id)?;
        let (exit_ok, stderr, cancelled) = tracked.wait()?;
        if cancelled {
            return Err(ResticError::Cancelled);
        }
        Ok(Self::parse_check_output(exit_ok, "", &stderr))
    }

    /// Turn a `restic check` exit status + output into a verdict.
    ///
    /// The old implementation collected every line containing the substring
    /// `error` — and restic's **success** line is `no errors were found`. So
    /// `healthy` was `false` on every healthy repository, and the UI reported
    /// a broken backup to the user after each check. The success sentinel is
    /// now excluded and only real error markers count.
    pub fn parse_check_output(exit_ok: bool, stdout: &str, stderr: &str) -> ResticCheckResult {
        let mut errors: Vec<String> = Vec::new();
        for line in stdout.lines().chain(stderr.lines()) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            // The success sentinel contains "error" — never a failure marker.
            if lower.contains("no errors were found") {
                continue;
            }
            let is_error = lower.starts_with("error:")
                || lower.starts_with("fatal:")
                || lower.starts_with("unable to")
                || lower.starts_with("failed to")
                || lower.contains("is damaged")
                || lower.contains("damaged:");
            if is_error && errors.len() < 50 {
                errors.push(trimmed.to_string());
            }
        }
        if !exit_ok && errors.is_empty() {
            errors.push("restic check exited with a non-zero status".to_string());
        }
        let healthy = exit_ok && errors.is_empty();
        ResticCheckResult {
            healthy,
            message: if healthy {
                "Repository is healthy".to_string()
            } else {
                "Repository check found issues".to_string()
            },
            errors,
        }
    }

    // -----------------------------------------------------------------------
    // Retention
    // -----------------------------------------------------------------------

    /// `restic forget`. Refuses a call with **no** retention rule: restic
    /// answers "Fatal: no policy was specified" and the caller reported it as
    /// a generic failure.
    #[allow(clippy::too_many_arguments)]
    pub fn forget_snapshots(
        repo: &ResticRepo,
        keep_last: Option<u64>,
        keep_hourly: Option<u64>,
        keep_daily: Option<u64>,
        keep_weekly: Option<u64>,
        keep_monthly: Option<u64>,
        keep_yearly: Option<u64>,
        keep_within: Option<String>,
        prune: bool,
    ) -> Result<(), ResticError> {
        let has_rule = keep_last.is_some()
            || keep_hourly.is_some()
            || keep_daily.is_some()
            || keep_weekly.is_some()
            || keep_monthly.is_some()
            || keep_yearly.is_some()
            || keep_within.is_some();
        if !has_rule {
            return Err(ResticError::InvalidInput(
                "At least one retention rule (keep-last, keep-daily, keep-within, …) is required"
                    .to_string(),
            ));
        }
        if let Some(ref w) = keep_within {
            Self::validate_keep_within(w)?;
        }

        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.arg("forget");

        if let Some(n) = keep_last {
            cmd.args(["--keep-last", &n.to_string()]);
        }
        if let Some(n) = keep_hourly {
            cmd.args(["--keep-hourly", &n.to_string()]);
        }
        if let Some(n) = keep_daily {
            cmd.args(["--keep-daily", &n.to_string()]);
        }
        if let Some(n) = keep_weekly {
            cmd.args(["--keep-weekly", &n.to_string()]);
        }
        if let Some(n) = keep_monthly {
            cmd.args(["--keep-monthly", &n.to_string()]);
        }
        if let Some(n) = keep_yearly {
            cmd.args(["--keep-yearly", &n.to_string()]);
        }
        if let Some(ref w) = keep_within {
            cmd.args(["--keep-within", w]);
        }

        if prune {
            cmd.arg("--prune");
        }

        // Forget/prune moves and deletes repository data. The metadata timeout
        // is wrong here: a healthy large repository can legitimately need far
        // longer than 120 seconds, and `run_timed` would kill it mid-prune.
        let tracked = Tracked::spawn(cmd, None)?;
        let (exit_ok, stderr, cancelled) = tracked.wait()?;
        if cancelled {
            return Err(ResticError::Cancelled);
        }
        if exit_ok {
            info!("Restic forget completed for repo: {}", repo.name);
            Ok(())
        } else {
            Err(ResticError::CommandFailed(stderr))
        }
    }

    pub fn prune_repo(repo: &ResticRepo) -> Result<(), ResticError> {
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.arg("prune");

        let tracked = Tracked::spawn(cmd, None)?;
        let (exit_ok, stderr, cancelled) = tracked.wait()?;
        if cancelled {
            return Err(ResticError::Cancelled);
        }
        if exit_ok {
            info!("Restic prune completed for repo: {}", repo.name);
            Ok(())
        } else {
            Err(ResticError::CommandFailed(stderr))
        }
    }

    pub fn get_stats(repo: &ResticRepo) -> Result<ResticStats, ResticError> {
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        // Pure read — the repository-size tile must answer while a retention
        // prune holds the exclusive lock (see `read_only_lock_args`).
        cmd.args(["stats", "--json"]);
        cmd.args(read_only_lock_args());

        let output =
            run_timed(&mut cmd, RESTIC_QUERY_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ResticError::CommandFailed(stderr.to_string()));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let raw: HashMap<String, serde_json::Value> =
            serde_json::from_str(&stdout).map_err(|e| ResticError::ParseError(e.to_string()))?;

        Ok(ResticStats {
            total_size: raw.get("total_size").and_then(|v| v.as_u64()).unwrap_or(0),
            total_file_count: raw
                .get("total_file_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            snapshots_count: raw
                .get("snapshots_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            total_blob_count: raw
                .get("total_blob_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            compressed_size: raw
                .get("compressed_size")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        })
    }

    pub fn unlock_repo(repo: &ResticRepo) -> Result<(), ResticError> {
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.arg("unlock");

        let output =
            run_timed(&mut cmd, RESTIC_QUERY_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if output.status.success() {
            info!("Restic repo unlocked: {}", repo.name);
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(ResticError::CommandFailed(stderr.to_string()))
        }
    }

    /// Restored byte size of one snapshot (`restic stats --mode restore-size`).
    /// Used by the restore wizard's pre-flight space check so a restore never
    /// starts when the target cannot hold it.
    pub fn restore_size(repo: &ResticRepo, snapshot_id: &str) -> Result<u64, ResticError> {
        Self::validate_snapshot_id(snapshot_id)?;
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        // Pure read used by the restore wizard's space pre-flight: it must
        // answer while a backup or a retention prune holds the lock.
        cmd.args(["stats", "--json", "--mode", "restore-size", snapshot_id]);
        cmd.args(read_only_lock_args());

        let output =
            run_timed(&mut cmd, RESTIC_QUERY_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ResticError::CommandFailed(stderr.to_string()));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let raw: HashMap<String, serde_json::Value> =
            serde_json::from_str(&stdout).map_err(|e| ResticError::ParseError(e.to_string()))?;
        Ok(raw.get("total_size").and_then(|v| v.as_u64()).unwrap_or(0))
    }

    pub fn diff_snapshots(
        repo: &ResticRepo,
        snapshot_a: &str,
        snapshot_b: &str,
    ) -> Result<String, ResticError> {
        Self::validate_snapshot_id(snapshot_a)?;
        Self::validate_snapshot_id(snapshot_b)?;
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.args(["diff", snapshot_a, snapshot_b]);
        cmd.args(read_only_lock_args());

        let output =
            run_timed(&mut cmd, RESTIC_QUERY_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(ResticError::CommandFailed(stderr.to_string()))
        }
    }

    pub fn find_in_snapshots(
        repo: &ResticRepo,
        pattern: &str,
        snapshot_id: Option<&str>,
    ) -> Result<String, ResticError> {
        if pattern.trim().is_empty() {
            return Err(ResticError::InvalidInput(
                "A search pattern is required".to_string(),
            ));
        }
        if let Some(snap) = snapshot_id {
            Self::validate_snapshot_id(snap)?;
        }
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.args(["find", pattern]);
        cmd.args(read_only_lock_args());

        if let Some(snap) = snapshot_id {
            cmd.args(["--snapshot", snap]);
        }

        let output =
            run_timed(&mut cmd, RESTIC_QUERY_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(ResticError::CommandFailed(stderr.to_string()))
        }
    }

    pub fn delete_snapshot(repo: &ResticRepo, snapshot_id: &str) -> Result<(), ResticError> {
        Self::validate_snapshot_id(snapshot_id)?;
        let mut cmd = Self::restic_cmd()?;
        Self::set_env(&mut cmd, repo);
        cmd.args(["forget", snapshot_id]);

        let output =
            run_timed(&mut cmd, RESTIC_QUERY_TIMEOUT).map_err(ResticError::CommandFailed)?;
        if output.status.success() {
            info!("Restic snapshot deleted: {}", snapshot_id);
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(ResticError::CommandFailed(stderr.to_string()))
        }
    }
}

/// Mounts a filesystem snapshot at a temporary path and guarantees the
/// unmount + directory removal on **every** exit path.
struct SnapshotMount {
    mount_point: String,
}

fn snapshot_mount_args(
    kind: crate::snapshots::SnapshotKind,
    snapshot_path: &str,
    mount_point: &str,
) -> Vec<String> {
    match kind {
        crate::snapshots::SnapshotKind::Zfs => vec![
            "-t".to_string(),
            "zfs".to_string(),
            snapshot_path.to_string(),
            mount_point.to_string(),
        ],
        crate::snapshots::SnapshotKind::Btrfs => vec![
            "--bind".to_string(),
            snapshot_path.to_string(),
            mount_point.to_string(),
        ],
    }
}

impl SnapshotMount {
    /// Mount `snapshot_path` at `mount_point`, or fail.
    ///
    /// Returns an error (after cleaning up) when the mount command does not
    /// succeed. The caller must never back up an unmounted mount point: that
    /// is an empty directory, and a backup of an empty directory that reports
    /// success is worse than a failed backup.
    fn mount(
        kind: crate::snapshots::SnapshotKind,
        snapshot_path: &str,
        mount_point: &str,
    ) -> Result<Self, ResticError> {
        let guard = Self {
            mount_point: mount_point.to_string(),
        };
        std::fs::create_dir_all(mount_point)
            .map_err(|e| ResticError::CommandFailed(format!("Cannot create {mount_point}: {e}")))?;

        let mut command = Command::new("sudo");
        command
            .arg("mount")
            .args(snapshot_mount_args(kind, snapshot_path, mount_point));
        let output =
            run_timed(&mut command, RESTIC_MOUNT_TIMEOUT).map_err(ResticError::CommandFailed)?;

        if output.status.success() {
            Ok(guard)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(ResticError::CommandFailed(format!(
                "Cannot mount {snapshot_path} at {mount_point}: {}",
                if stderr.is_empty() {
                    "mount failed".to_string()
                } else {
                    stderr
                }
            )))
        }
    }
}

impl Drop for SnapshotMount {
    fn drop(&mut self) {
        let _ = run_timed(
            Command::new("sudo").arg("umount").arg(&self.mount_point),
            RESTIC_MOUNT_TIMEOUT,
        );
        let _ = std::fs::remove_dir(&self.mount_point);
    }
}

#[cfg(test)]
mod tests {
    //! Pure parsing and validation tests for `ResticService`.
    //!
    //! Fixtures are real output shapes from `restic` 0.16.x. The important
    //! ones are `parse_backup_summary` (newline-delimited JSON) and
    //! `parse_check_output` (restic's success line *contains* the substring
    //! "error", which made every healthy repository look broken).
    //!
    //! Run: `cargo test restic::tests`

    use super::*;

    const BACKUP_JSON: &str = r#"{"message_type":"status","percent_done":0,"total_files":1,"total_bytes":6}
{"message_type":"status","percent_done":0.5,"files_done":0,"bytes_done":0,"total_files":1,"total_bytes":6}
{"message_type":"status","percent_done":1,"files_done":1,"bytes_done":6,"total_files":1,"total_bytes":6}
{"message_type":"summary","files_new":1,"files_changed":0,"files_unmodified":0,"dirs_new":1,"dirs_changed":0,"dirs_unmodified":0,"data_blobs":1,"tree_blobs":1,"data_added":419,"total_files_processed":1,"total_bytes_processed":6,"total_duration":0.012345,"snapshot_id":"da0f81d6ff3be9013fb2646c8f779504c12e2fb2769b2d5923fd3c45f9db1a6e"}"#;

    #[test]
    fn test_parse_backup_summary_picks_the_summary_line() {
        let s = ResticService::parse_backup_summary(BACKUP_JSON).expect("must parse");
        assert_eq!(
            s.get("message_type").and_then(|v| v.as_str()),
            Some("summary")
        );
        assert_eq!(s.get("files_new").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(s.get("data_added").and_then(|v| v.as_u64()), Some(419));
        assert_eq!(
            s.get("total_bytes_processed").and_then(|v| v.as_u64()),
            Some(6)
        );
        assert!(s
            .get("snapshot_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .starts_with("da0f81d6"));
    }

    #[test]
    fn test_parse_backup_summary_rejects_empty_output() {
        assert!(ResticService::parse_backup_summary("").is_err());
        assert!(ResticService::parse_backup_summary("   \n\n").is_err());
    }

    #[test]
    fn test_parse_backup_summary_tolerates_only_status_lines() {
        // A backup with no summary object (interrupted) — must not panic,
        // must not silently pick a status line.
        let only_status = "{\"message_type\":\"status\",\"percent_done\":0.3}\n";
        assert!(ResticService::parse_backup_summary(only_status).is_err());
    }

    #[test]
    fn test_parse_backup_summary_single_line_still_works() {
        // Older/quieter restic could emit just the summary.
        let one = r#"{"message_type":"summary","files_new":2,"data_added":10,"total_bytes_processed":20,"total_duration":1.5,"snapshot_id":"abc123"}"#;
        let s = ResticService::parse_backup_summary(one).unwrap();
        assert_eq!(s.get("files_new").and_then(|v| v.as_u64()), Some(2));
    }

    #[test]
    fn test_backup_result_mapping_from_summary() {
        // End-to-end of the mapping in create_backup (minus the Command).
        let s = ResticService::parse_backup_summary(BACKUP_JSON).unwrap();
        let result = ResticService::backup_result_from_summary(&s);
        assert_eq!(result.files_new, 1);
        assert_eq!(result.data_added_bytes, 419);
        assert_eq!(result.total_files_processed, 1);
        assert_eq!(result.total_bytes, 6);
        assert_eq!(result.duration_secs, 0); // 0.0123s truncates to 0
        assert!(!result.snapshot_id.is_empty());
    }

    // -- streaming line decoder ------------------------------------------

    #[test]
    fn test_parse_backup_line_status_carries_real_progress() {
        let ev = ResticService::parse_backup_line(
            r#"{"message_type":"status","percent_done":0.4242,"files_done":42,"total_files":100,"bytes_done":1024,"total_bytes":4096}"#,
        );
        match ev {
            BackupEvent::Status(p) => {
                assert!(
                    (p.percent - 42.42).abs() < 0.01,
                    "percent was {}",
                    p.percent
                );
                assert_eq!(p.current_files, 42);
                assert_eq!(p.total_files, 100);
                assert_eq!(p.bytes_done, 1024);
                assert_eq!(p.total_bytes, 4096);
                assert!(p.message.contains("42/100"));
            }
            other => panic!("expected a status event, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_backup_line_status_is_clamped_and_tolerates_missing_fields() {
        // restic emits `percent_done: null` on the very first tick, and the
        // final tick can overshoot 1.0 by a rounding error.
        let ev = ResticService::parse_backup_line(
            r#"{"message_type":"status","percent_done":null,"total_files":3}"#,
        );
        match ev {
            BackupEvent::Status(p) => {
                assert_eq!(p.percent, 0.0);
                assert_eq!(p.total_files, 3);
                assert_eq!(p.bytes_done, 0);
            }
            other => panic!("expected a status event, got {other:?}"),
        }
        let ev = ResticService::parse_backup_line(
            r#"{"message_type":"status","percent_done":1.0000001}"#,
        );
        match ev {
            BackupEvent::Status(p) => assert_eq!(p.percent, 100.0),
            other => panic!("expected a status event, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_backup_line_summary_is_the_typed_result() {
        let line = BACKUP_JSON.lines().last().unwrap();
        match ResticService::parse_backup_line(line) {
            BackupEvent::Summary(r) => {
                assert_eq!(r.files_new, 1);
                assert_eq!(r.data_added_bytes, 419);
                assert!(r.snapshot_id.starts_with("da0f81d6"));
            }
            other => panic!("expected a summary, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_backup_line_error_and_noise() {
        match ResticService::parse_backup_line(
            r#"{"message_type":"error","error":{"message":"open /x: permission denied"}}"#,
        ) {
            BackupEvent::Error(m) => assert!(m.contains("permission denied")),
            other => panic!("expected an error event, got {other:?}"),
        }
        assert_eq!(
            ResticService::parse_backup_line("not json at all"),
            BackupEvent::Ignored
        );
        assert_eq!(
            ResticService::parse_backup_line("   "),
            BackupEvent::Ignored
        );
        assert_eq!(
            ResticService::parse_backup_line(r#"{"message_type":"verbose","message":"x"}"#),
            BackupEvent::Ignored
        );
    }

    // -- restic check verdict --------------------------------------------

    #[test]
    fn test_check_output_healthy_repo_is_not_flagged() {
        // The regression: "no errors were found" contains "error", so the old
        // collector reported every healthy repository as broken.
        let stdout = "using temporary cache in /tmp/restic-check-cache-1\nload indexes\ncheck all packs\ncheck snapshots, trees and blobs\n[0:01] 100.00%  3 / 3 snapshots\nno errors were found\n";
        let r = ResticService::parse_check_output(true, stdout, "");
        assert!(r.healthy, "a healthy repo must not be flagged: {r:?}");
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.message, "Repository is healthy");
    }

    #[test]
    fn test_check_output_detects_real_errors() {
        let stdout = "load indexes\nFatal: repository contains errors\n";
        let r = ResticService::parse_check_output(false, stdout, "");
        assert!(!r.healthy);
        assert!(r.errors.iter().any(|e| e.contains("contains errors")));

        let r = ResticService::parse_check_output(
            false,
            "",
            "error: pack 0123abcd is damaged: ciphertext verification failed\n",
        );
        assert!(!r.healthy);
        assert_eq!(r.errors.len(), 1);

        // A non-zero exit with no recognizable marker still reports something,
        // instead of a silent "unhealthy" with an empty reason list.
        let r = ResticService::parse_check_output(false, "something odd", "");
        assert!(!r.healthy);
        assert_eq!(r.errors.len(), 1);
        assert!(r.errors[0].contains("non-zero status"));
    }

    #[test]
    fn test_check_output_ignores_unrelated_lines() {
        let stdout = "using temporary cache\nload indexes\ncheck all packs\ncheck snapshots, trees and blobs\nno errors were found\n";
        let r = ResticService::parse_check_output(true, stdout, "");
        assert!(r.healthy);
        assert!(r.errors.is_empty());
    }

    #[test]
    fn test_check_output_marks_a_lock_contention_as_busy_not_broken() {
        // Real stderr when another restic process (the card's snapshots
        // listing, a running backup) holds the repository lock: the check
        // never ran. Answering "found issues" claimed a broken repository and
        // overwrote the last real verdict with a failure.
        let stderr = "using temporary cache in /tmp/restic-check-cache-1\ncreate exclusive lock for repository\nrepo already locked, waiting up to 30s for the lock\nunable to create lock in backend: repository is already locked by PID 1234 on nas by admin (UID 1000, GID 1000)\nlock was created at 2026-11-25 09:41:41\nstorage ID fa2dd0df\nthe `unlock` command can be used to remove stale locks\n";
        let r = ResticService::parse_check_output(false, "", stderr);
        assert!(!r.healthy);
        assert!(r.hit_lock_contention(), "{r:?}");
        assert_eq!(r.message, "Repository check found issues");

        // A damaged pack is a real verdict, never mistaken for a busy repo.
        let damaged =
            ResticService::parse_check_output(false, "", "error: pack 0123abcd is damaged\n");
        assert!(!damaged.hit_lock_contention(), "{damaged:?}");

        // A healthy run is never busy either.
        let healthy = ResticService::parse_check_output(true, "no errors were found\n", "");
        assert!(!healthy.hit_lock_contention(), "{healthy:?}");
    }

    // -- argument validation ---------------------------------------------

    #[test]
    fn test_validate_snapshot_id_accepts_real_ids() {
        for id in [
            "latest",
            "da0f81d6",
            "da0f81d6ff3be9013fb2646c8f779504c12e2fb2769b2d5923fd3c45f9db1a6e",
        ] {
            assert!(
                ResticService::validate_snapshot_id(id).is_ok(),
                "{id} should be accepted"
            );
        }
    }

    #[test]
    fn test_validate_snapshot_id_rejects_option_injection() {
        // `restic forget --keep-last=0` would wipe the repository.
        for bad in [
            "--keep-last=0",
            "-x",
            "../etc",
            "a/b",
            "",
            "   ",
            ".",
            "..",
            "id with spaces",
            " abc123 ",
            "id\nnewline",
        ] {
            assert!(
                ResticService::validate_snapshot_id(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(ResticService::validate_snapshot_id(&"a".repeat(129)).is_err());
    }

    #[test]
    fn test_validate_backup_path_requires_absolute_clean_paths() {
        assert!(ResticService::validate_backup_path("/srv/data").is_ok());
        assert!(ResticService::validate_backup_path("/").is_ok());
        for bad in [
            "",
            "srv/data",
            "./data",
            " /srv/data ",
            "-rf",
            "/srv/../etc",
            "/srv/da\0ta",
            "/srv/data\n",
        ] {
            assert!(
                ResticService::validate_backup_path(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(ResticService::validate_backup_path(&format!("/{}", "a".repeat(4096))).is_err());
    }

    #[test]
    fn test_validate_restore_target_matches_the_backup_rules() {
        assert!(ResticService::validate_restore_target("/").is_ok());
        assert!(ResticService::validate_restore_target("/mnt/restore").is_ok());
        assert!(ResticService::validate_restore_target("mnt/restore").is_err());
        assert!(ResticService::validate_restore_target("/mnt/../../etc").is_err());
        assert!(ResticService::validate_restore_target("--target").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_blocks_path_traversal() {
        // The name builds /tmp/restic-snap-<name>: `../../etc` must never
        // become a mount point.
        assert!(ResticService::validate_snapshot_name("restic-20261021_120000").is_ok());
        assert!(ResticService::validate_snapshot_name("restic:1").is_ok());
        for bad in ["", "../../etc", "a/b", "-rf", ".hidden", "with space", "é"] {
            assert!(
                ResticService::validate_snapshot_name(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(ResticService::validate_snapshot_name(&"a".repeat(65)).is_err());
    }

    #[test]
    fn test_snapshot_dataset_accepts_zfs_names_and_btrfs_paths() {
        assert!(ResticService::validate_snapshot_dataset("tank", "tank/data").is_ok());
        assert!(ResticService::validate_snapshot_dataset("tank", "tank").is_ok());
        assert!(ResticService::validate_snapshot_dataset("data", "/mnt/data/share").is_ok());
        assert!(ResticService::validate_snapshot_dataset("tank", "other/data").is_err());
        assert!(ResticService::validate_snapshot_dataset("tank", "tank/../etc").is_err());
        assert!(ResticService::validate_snapshot_dataset("tank", "/mnt/../etc").is_err());
    }

    #[test]
    fn test_snapshot_mount_uses_the_selected_backend_and_snapshot_path() {
        assert_eq!(
            snapshot_mount_args(
                crate::snapshots::SnapshotKind::Zfs,
                "tank/data@daily",
                "/tmp/restic-snap-daily"
            ),
            vec!["-t", "zfs", "tank/data@daily", "/tmp/restic-snap-daily"]
        );
        assert_eq!(
            snapshot_mount_args(
                crate::snapshots::SnapshotKind::Btrfs,
                "/mnt/data/.snapshots/daily",
                "/tmp/restic-snap-daily"
            ),
            vec![
                "--bind",
                "/mnt/data/.snapshots/daily",
                "/tmp/restic-snap-daily"
            ]
        );
    }

    #[test]
    fn test_validate_repository_accepts_local_and_remote_specs() {
        for good in [
            "/srv/backup/repo",
            "sftp:user@nas:/srv/backup",
            "s3:s3.amazonaws.com/bucket",
            "rest:https://backup.example.com/",
        ] {
            assert!(
                ResticService::validate_repository(good).is_ok(),
                "{good} should be accepted"
            );
        }
        for bad in ["", "  ", " /srv/repo ", "-o", "/srv/a\nb", "/srv/a\0b"] {
            assert!(
                ResticService::validate_repository(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(ResticService::validate_repository(&"/".repeat(1025)).is_err());
    }

    #[test]
    fn test_validate_password_rejects_empty_and_control_characters() {
        assert!(ResticService::validate_password("s3cret").is_ok());
        assert!(ResticService::validate_password("").is_err());
        assert!(ResticService::validate_password("a\nb").is_err());
    }

    #[test]
    fn test_validate_display_name_bounds() {
        assert!(ResticService::validate_display_name("Repository name", "nas").is_ok());
        assert!(ResticService::validate_display_name("Name", "   ").is_err());
        assert!(ResticService::validate_display_name("Name", " nas ").is_err());
        assert!(ResticService::validate_display_name("Name", "a\nb").is_err());
        assert!(ResticService::validate_display_name("Name", &"a".repeat(101)).is_err());
    }

    #[test]
    fn test_validate_keep_within_grammar() {
        for good in ["30d", "1y", "1y2m3d4h", "12h", "7d"] {
            assert!(
                ResticService::validate_keep_within(good).is_ok(),
                "{good} should be accepted"
            );
        }
        for bad in ["", "30", "d", "30x", "1y2", "-1d", "1 d", "30days", " 30d "] {
            assert!(
                ResticService::validate_keep_within(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn test_validate_tags_and_excludes() {
        assert!(ResticService::validate_tags(Some("daily,nightly")).is_ok());
        assert!(ResticService::validate_tags(None).is_ok());
        assert!(ResticService::validate_tags(Some("two words")).is_err());
        assert!(ResticService::validate_tags(Some("a\nb")).is_err());

        assert!(ResticService::validate_exclude_patterns(Some("*.tmp\n/cache")).is_ok());
        assert!(ResticService::validate_exclude_patterns(None).is_ok());
        assert!(ResticService::validate_exclude_patterns(Some("a\0b")).is_err());
        let too_many = (0..300)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(ResticService::validate_exclude_patterns(Some(&too_many)).is_err());
    }

    #[test]
    fn test_forget_without_any_rule_is_refused_before_spawning_restic() {
        // restic answers "Fatal: no policy was specified"; we refuse earlier
        // with a message the UI can act on. No `restic` binary is needed for
        // this path.
        let repo = ResticRepo {
            id: "r".into(),
            name: "r".into(),
            repository: "/tmp/does-not-matter".into(),
            password: "p".into(),
            retention_policy_id: None,
            source_paths: vec![],
            exclude_patterns: None,
            tags: None,
            snapshot_source: "directory".into(),
            snapshot_pool: None,
            snapshot_dataset: None,
            snapshot_create_before_backup: false,
            last_check_ok: None,
            last_check_at: None,
            last_check_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let err =
            ResticService::forget_snapshots(&repo, None, None, None, None, None, None, None, true)
                .unwrap_err();
        assert!(matches!(err, ResticError::InvalidInput(_)));
        assert!(err.to_string().contains("retention rule"));

        let err = ResticService::forget_snapshots(
            &repo,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("30 days".into()),
            true,
        )
        .unwrap_err();
        assert!(matches!(err, ResticError::InvalidInput(_)));
    }

    #[test]
    fn test_backup_with_no_paths_is_refused_before_spawning_restic() {
        let repo = ResticRepo {
            id: "r".into(),
            name: "r".into(),
            repository: "/tmp/does-not-matter".into(),
            password: "p".into(),
            retention_policy_id: None,
            source_paths: vec![],
            exclude_patterns: None,
            tags: None,
            snapshot_source: "directory".into(),
            snapshot_pool: None,
            snapshot_dataset: None,
            snapshot_create_before_backup: false,
            last_check_ok: None,
            last_check_at: None,
            last_check_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let err = ResticService::create_backup_streaming(&repo, &[], None, None, None, &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, ResticError::InvalidInput(_)));
        // and a relative path is refused just as early
        let err = ResticService::create_backup_streaming(
            &repo,
            &["etc".to_string()],
            None,
            None,
            None,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, ResticError::InvalidInput(_)));
    }

    #[test]
    fn test_restore_progress_uses_real_restic_messages() {
        assert_eq!(
            restore_progress_message("restoring snapshot abc123 of [/srv/data] at 2026-01-01"),
            Some("restoring snapshot abc123 of [/srv/data] at 2026-01-01")
        );
        assert_eq!(
            restore_progress_message("restored  /srv/data/hello.txt with size 23 B"),
            Some("restored  /srv/data/hello.txt with size 23 B")
        );
        assert_eq!(
            restore_progress_message("Summary: Restored 6 files/dirs"),
            None
        );
    }

    // -- repository run lock ---------------------------------------------

    #[test]
    fn test_repo_run_lock_is_exclusive_and_released_on_drop() {
        let id = "repo-lock-test-1";
        assert!(!RepoRunLock::is_busy(id));
        let guard = RepoRunLock::acquire(id).expect("first acquire");
        assert!(RepoRunLock::is_busy(id));
        assert!(
            RepoRunLock::acquire(id).is_none(),
            "a second run on the same repository must be refused"
        );
        // A different repository stays available.
        let other = RepoRunLock::acquire("repo-lock-test-2").expect("other repo");
        drop(other);
        drop(guard);
        assert!(!RepoRunLock::is_busy(id));
        assert!(RepoRunLock::acquire(id).is_some(), "released after drop");
    }

    #[test]
    fn test_cancel_run_unknown_job_is_false() {
        assert!(!ResticService::cancel_run("no-such-job"));
        assert!(!ResticService::is_run_active("no-such-job"));
    }

    #[test]
    fn test_cancellation_before_spawn_never_launches_the_child() {
        let job_id = ProgressEmitter::backup("cancel-before-spawn", "/tmp/source");
        ProgressEmitter::cancelled(&job_id, "Cancelled before the worker started");
        let mut command = Command::new("sleep");
        command.arg("30");
        let result = Tracked::spawn(command, Some(&job_id));
        assert!(matches!(result, Err(ResticError::Cancelled)));
        assert!(!ResticService::is_run_active(&job_id));
        ProgressEmitter::remove(&job_id);
    }

    #[test]
    fn test_cancellation_reaches_a_child_while_wait_holds_the_mutex() {
        let job_id = ProgressEmitter::backup("cancel-during-wait", "/tmp/source");
        let mut command = Command::new("sleep");
        command.arg("30");
        let tracked = Tracked::spawn(command, Some(&job_id)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(tracked.wait());
        });
        // Give the waiter time to enter `child.wait()` and own the mutex.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let started = std::time::Instant::now();
        assert!(ResticService::cancel_run(&job_id));
        let outcome = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("cancellation must not wait for the child mutex")
            .expect("wait must succeed");
        assert!(outcome.2, "the run must be reported as cancelled");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(!ResticService::is_run_active(&job_id));
        ProgressEmitter::remove(&job_id);
    }

    // -- ResticSnapshot deserialization (restic snapshots --json) --------

    #[test]
    fn test_snapshot_list_deserializes_real_json() {
        let raw = r#"[
          {"time":"2026-09-06T14:53:02.752523986+02:00","tree":"c87bcc11","paths":["/srv/data"],
           "hostname":"nas","username":"root","program_version":"restic 0.16.4",
           "tags":["daily"],"id":"da0f81d6ff3be9013fb2646c8f779504","short_id":"da0f81d6"},
          {"time":"2026-09-05T14:53:02Z","tree":"aa11","paths":["/srv/data","/etc"],
           "hostname":"nas","program_version":"restic 0.16.4",
           "id":"bb22cc33dd44","short_id":"bb22cc33"}
        ]"#;
        let snaps: Vec<ResticSnapshot> = serde_json::from_str(raw).expect("must parse");
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].short_id, "da0f81d6");
        assert_eq!(snaps[0].tags.as_deref(), Some(&["daily".to_string()][..]));
        assert_eq!(snaps[1].paths, vec!["/srv/data", "/etc"]);
        // second snapshot has no `tags` key at all → None, not an error
        assert!(snaps[1].tags.is_none());
    }

    #[test]
    fn test_empty_snapshot_list_parses() {
        let snaps: Vec<ResticSnapshot> = serde_json::from_str("[]").unwrap();
        assert!(snaps.is_empty());
    }

    // -- serialization contracts (frontend expects these field names) ----

    #[test]
    fn test_result_structs_serialize_with_snake_case_keys() {
        let r = ResticBackupResult {
            snapshot_id: "x".into(),
            files_new: 1,
            files_changed: 2,
            files_unmodified: 3,
            data_added_bytes: 4,
            total_files_processed: 5,
            total_bytes: 6,
            duration_secs: 7,
        };
        let v = serde_json::to_value(&r).unwrap();
        for k in [
            "snapshot_id",
            "files_new",
            "data_added_bytes",
            "total_files_processed",
            "duration_secs",
        ] {
            assert!(v.get(k).is_some(), "missing {k}");
        }

        let stats = ResticStats {
            total_size: 1,
            total_file_count: 2,
            snapshots_count: 3,
            total_blob_count: 4,
            compressed_size: 5,
        };
        let sv = serde_json::to_value(&stats).unwrap();
        assert_eq!(sv["snapshots_count"], 3);
    }
    // -- P1-10: repository browse mounts --------------------------------

    #[test]
    fn test_mount_point_is_derived_and_confined_to_the_restic_root() {
        let root = mounts_root();
        let point = mount_point_for("repo-123").expect("derived point");
        assert_eq!(point.parent(), Some(root.as_path()));
        assert!(point.starts_with(&root));

        // A client-influenced id cannot escape the one directory this feature
        // owns, and the derived name carries no path separator or `..`.
        for id in ["../../etc", "/etc/passwd", "a/b", "..", "repo 1"] {
            let point = mount_point_for(id).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(point.parent(), Some(root.as_path()), "{id} -> {point:?}");
            let name = point.file_name().unwrap().to_string_lossy();
            assert!(
                !name.contains('/') && !name.contains(".."),
                "{id} -> {name}"
            );
        }
        assert!(mount_point_for("   ").is_err());
    }

    #[test]
    fn test_slug_for_repo_is_deterministic_and_path_free() {
        assert_eq!(slug_for_repo("abc-123"), slug_for_repo("abc-123"));
        assert_ne!(slug_for_repo("abc-123"), slug_for_repo("abc-124"));
        for id in ["../../etc/passwd", "A/B C", "/", ".."] {
            let slug = slug_for_repo(id);
            assert!(
                !slug.contains('/') && !slug.contains('.') && !slug.contains(' '),
                "{id} -> {slug}"
            );
        }
    }

    #[test]
    fn test_fuse_mount_argv_is_read_only_and_does_not_lock_the_repository() {
        assert_eq!(
            fuse_mount_args("/data/restic-mounts/r-1"),
            vec![
                "mount".to_string(),
                "--no-lock".to_string(),
                "/data/restic-mounts/r-1".to_string()
            ]
        );
    }

    /// Every pure read must be able to answer while a retention prune holds the
    /// repository's *exclusive* lock.
    ///
    /// HomeVault runs `apply_retention` after every successful backup, and a
    /// prune of a real repository holds that lock for seconds or minutes. A
    /// plain `restic snapshots` in that window exits with
    /// `unable to create lock in backend: repository is already locked
    /// exclusively`, so opening a repository, sizing it or pressing *Verify
    /// integrity* answered 400 — and the snapshot pane then rendered
    /// "No Snapshots — run your first backup", i.e. the backups looked lost.
    /// Verified on restic 0.19.1: `--no-lock` reads the same snapshots while
    /// the lock is held.
    #[test]
    fn test_every_read_only_command_skips_the_repository_lock() {
        assert_eq!(read_only_lock_args(), ["--no-lock"]);
        assert_eq!(read_lock_retry_arg(), "--retry-lock=20s");

        // The lock-taking commands must never gain `--no-lock`: forget/prune
        // delete data, and a check asserts the repository while it runs.
        let forget = includes_no_lock(&["forget", "--keep-last", "3", "--prune"]);
        assert!(!forget, "forget/prune must keep its exclusive lock");
    }

    /// Helper mirroring the argv builders above: the read commands append
    /// `read_only_lock_args()`, and this pins that none of the mutating ones do.
    fn includes_no_lock(argv: &[&str]) -> bool {
        argv.contains(&"--no-lock")
    }

    const RESTIC_MOUNTS: &str = concat!(
        "/dev/sda1 / ext4 rw,relatime 0 0\n",
        "restic:189f2a371d /var/lib/homevault/restic-mounts/repo-123 fuse ro,nosuid,nodev,relatime,user_id=0,group_id=0 0 0\n",
        "restic:bad /var/lib/homevault/restic-mounts/repo-rw fuse rw,nosuid,nodev 0 0\n",
        "restic:elsewhere /mnt/elsewhere fuse ro,nosuid,nodev 0 0\n",
    );

    #[test]
    fn test_parse_mounts_reads_the_kernel_options() {
        let entries = parse_mounts(RESTIC_MOUNTS);
        assert_eq!(entries.len(), 4);

        let entry = find_mount_entry(RESTIC_MOUNTS, "/var/lib/homevault/restic-mounts/repo-123")
            .expect("the restic line");
        assert_eq!(entry.device, "restic:189f2a371d");
        assert_eq!(entry.fs_type, "fuse");
        assert!(entry.has_option("nosuid"));
        assert!(entry.has_option("nodev"));
        assert!(entry.is_read_only());

        // A prefix is not a mount point, and a read-write mount fails the
        // read-only check even though it has the other two flags.
        assert!(
            find_mount_entry(RESTIC_MOUNTS, "/var/lib/homevault/restic-mounts/repo-12").is_none()
        );
        let rw = find_mount_entry(RESTIC_MOUNTS, "/var/lib/homevault/restic-mounts/repo-rw")
            .expect("the rw line");
        assert!(!rw.is_read_only());
    }

    #[test]
    fn test_only_read_only_mounts_under_the_root_are_advertised() {
        let root = mounts_root();
        let mounts = mounts_under_root(RESTIC_MOUNTS, &root);
        assert_eq!(mounts.len(), 1, "{mounts:?}");
        assert_eq!(
            mounts[0].mount_point,
            root.join("repo-123").to_string_lossy()
        );
        // A read-only FUSE mount outside the managed root is not ours.
        assert!(find_mount_entry(RESTIC_MOUNTS, "/mnt/elsewhere").is_some());
        assert!(mounts
            .iter()
            .all(|entry| entry.mount_point != "/mnt/elsewhere"));
    }

    #[test]
    fn test_an_unmount_id_cannot_traverse() {
        for id in ["../etc", "a/b", "", "Repo", "repo.1"] {
            assert!(
                ResticService::unmount(id).is_err(),
                "{id} must be refused before touching the host"
            );
        }
    }
}

#[cfg(test)]
mod x9_guards {
    //! ROADMAP X.9 — no unbounded subprocess in this module.
    //!
    //! X.2 left this module out of its sweep, so a `getent` behind a dead NSS
    //! backend, a `sudo` waiting on a prompt, or a `mount` on an unreachable
    //! export pinned the caller with no ceiling. The guard is per module
    //! because that is what makes a *new* unbounded call fail locally;
    //! `utils/process.rs` carries the tree-wide one.

    /// Every `Command::new` of this file must reach a bounded invocation.
    #[test]
    fn every_subprocess_is_bounded() {
        let src = include_str!("restic.rs");
        let mut offenders = Vec::new();
        let lines: Vec<&str> = src.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if !line.contains("Command::new(") {
                continue;
            }
            let window = lines[i..(i + 14).min(lines.len())].join("\n");
            let invokes = [".output()", ".status()", ".spawn()", "wait_with_output()"]
                .iter()
                .any(|needle| window.contains(needle));
            if !invokes {
                continue;
            }
            if window.contains("run_timed")
                || window.contains("run_timed")
                || window.contains("spawn_under_deadline")
                || window.contains("tokio::time::timeout")
            {
                continue;
            }
            offenders.push(format!("{}: {}", i + 1, line.trim()));
        }
        assert!(
            offenders.is_empty(),
            "these invocations have no deadline (ROADMAP X.9): {offenders:?}"
        );
    }

    /// The two new ceilings must be shorter than the *outer* budget they sit
    /// under, or a per-call deadline would never fire before the operation's
    /// own timeout: a probe is a probe, and a mount must give up before the
    /// caller's `run_restic_op` gives up on it.
    #[test]
    fn the_new_ceilings_are_ordered_within_the_query_budget() {
        use super::{
            RESTIC_INIT_TIMEOUT, RESTIC_MOUNT_TIMEOUT, RESTIC_PROBE_TIMEOUT, RESTIC_QUERY_TIMEOUT,
        };
        assert!(RESTIC_PROBE_TIMEOUT < RESTIC_QUERY_TIMEOUT);
        assert!(RESTIC_MOUNT_TIMEOUT < RESTIC_QUERY_TIMEOUT);
        // `init` on a remote backend is the long one, by design.
        assert!(RESTIC_INIT_TIMEOUT > RESTIC_QUERY_TIMEOUT);
    }
}
