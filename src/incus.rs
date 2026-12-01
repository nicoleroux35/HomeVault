/* =============================================================================
 * File          : incus.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 13/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Incus REST API client over its Unix socket — the single gateway for VM
 *   and container management: instances, lifecycle, config, snapshots,
 *   exec console and VNC relay wiring. Plain HTTP/1 over a Unix stream via
 *   hyper, typed request/response structs.
 *
 * Dependencies:
 *   - hyper (>= 1), tokio (>= 1.52), serde (>= 1.0)
 *
 * Usage:
 *   handlers/vm.rs (Virtual Machines app); see docs/guides/vm.md.
 * =============================================================================
 */

//! Incus REST API client over its Unix socket (`/var/lib/incus/unix.socket`).
//!
//! All VM / system-container management goes through this module — no `virsh`,
//! no libvirt, no XML. Plain HTTP/1 over `tokio::net::UnixStream` via `hyper`,
//! plus one raw WebSocket path (`open_operation_ws`) for the interactive
//! console relay.
//!
//! The public surface is deliberately small and shaped for the "a normal
//! person runs one or two VMs at home" use case: a curated OS catalogue, sane
//! size presets, a seeded login account, and a shell console — see
//! `docs/guides/vm.md`.

use http_body_util::BodyExt;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use thiserror::Error;
use tokio::net::UnixStream;

const SOCKET_PATH: &str = "/var/lib/incus/unix.socket";

/// Ceiling for one Incus round-trip (a read or a one-shot write). On a healthy
/// daemon these answer in milliseconds, so this only ever fires when the
/// daemon is wedged — a stuck Incus must never hang a handler (the machine
/// list used to freeze forever).
///
/// It is deliberately **not** the ceiling for `/wait`: an operation can
/// legitimately take minutes, and it has its own budget — see
/// [`wait_budget`]. Wrapping a `/wait` in this value is what made every VM
/// create report a false failure at 45 s while Incus kept building the
/// instance (ROADMAP 19.1).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(45);

/// Slack added on top of an operation's own `?timeout=` before our transport
/// gives up. Our deadline must sit *above* Incus', so Incus' answer (success or
/// its own timeout reason) arrives first and we report what it says instead of
/// guessing.
const WAIT_GRACE_SECS: u64 = 10;

/// How long the transport may wait for `GET <op>/wait?timeout=<timeout_secs>`.
/// Pure so the "the create wait outlives the default timeout" invariant is
/// unit-tested without a daemon.
fn wait_budget(timeout_secs: u64) -> Duration {
    Duration::from_secs(timeout_secs.saturating_add(WAIT_GRACE_SECS))
}

/// Incus happily sends `"field": null` where a map/array is expected (e.g.
/// `state.disk` on a VM with no disk stats yet). Plain `#[serde(default)]` only
/// covers an *absent* field, not a present-but-null one — this covers both.
fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Incus instance status codes we care about (from the REST API).
pub const STATUS_RUNNING: u16 = 103;
pub const STATUS_STOPPED: u16 = 102;

// ── Errors ──────────────────────────────────────────────────────────────────

#[derive(Error, Debug)]
pub enum IncusError {
    #[error("Incus is not installed or its service is not running")]
    NotAvailable,
    #[error("Machine '{0}' was not found")]
    InstanceNotFound(String),
    /// A background Incus operation finished with an error (image download
    /// failed, not enough disk, name already taken, …). The string is the
    /// human-readable reason straight from Incus.
    #[error("{0}")]
    Operation(String),
    #[error("I/O error talking to Incus: {0}")]
    Io(#[from] std::io::Error),
    // The HTTP code stays available to callers through `status_code()`; the
    // person only needs Incus' reason. The old text ("Incus returned HTTP 500:
    // …") reached a French drawer verbatim on 2026-11-21.
    #[error("{1}")]
    Http(u16, String),
    #[error("could not parse the Incus response: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("connection to Incus failed: {0}")]
    Transport(String),
    /// Our own deadline expired before Incus answered. Kept distinct from
    /// [`IncusError::Operation`] because a timed-out `/wait` means "still
    /// running", not "the operation failed".
    #[error("Incus did not respond within {0} seconds")]
    Timeout(u64),
}

impl IncusError {
    /// Maps to an HTTP status for callers that want one. Kept for completeness;
    /// the VM handlers currently answer 200/`{success:false}` like Docker.
    pub fn status_code(&self) -> u16 {
        match self {
            IncusError::NotAvailable
            | IncusError::Io(_)
            | IncusError::Transport(_)
            | IncusError::Timeout(_) => 503,
            IncusError::InstanceNotFound(_) => 404,
            IncusError::Http(code, _) => *code,
            IncusError::Operation(_) | IncusError::Serde(_) => 500,
        }
    }
}

// ── Operations ──────────────────────────────────────────────────────────────

/// The result of following an Incus operation to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    /// Incus reports the operation finished successfully.
    Completed,
    /// Our deadline expired while the operation was still running. **Not a
    /// failure**: the instance keeps being built, so the caller must not
    /// report an error, retry, or clean up the half-built machine.
    StillRunning { operation_id: String },
}

/// Where an operation reply says the operation is. Pure classification of the
/// wire shape, so every branch is unit-tested without a daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationState {
    Succeeded,
    StillRunning,
    Failed(String),
}

/// Classify a full Incus reply (`{"type":…,"metadata":{…}}`).
///
/// Two shapes must both work:
///
/// * **async** — `metadata.status_code` is the *operation's* code: `200` for
///   success, `100/101/103/104` while it runs, `107` on failure. Incus also
///   puts the human reason in `metadata.err`.
/// * **sync** — a reply with no `operation` field, where `metadata` is the
///   resource and carries no operation status at all. The request itself
///   already succeeded (a failure is turned into `IncusError::Http` by
///   [`IncusService::request_json`]), so this must classify as `Succeeded` —
///   the old code read the missing code as `0`, i.e. "the operation did not
///   complete", and reported a successful synchronous call as failed.
pub fn classify_operation(reply: &serde_json::Value) -> OperationState {
    let meta = reply.get("metadata").unwrap_or(&serde_json::Value::Null);
    let reason = meta
        .get("err")
        .and_then(|e| e.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !reason.is_empty() {
        return OperationState::Failed(reason);
    }
    let status = meta.get("status").and_then(|s| s.as_str()).unwrap_or("");
    match meta.get("status_code").and_then(|c| c.as_u64()) {
        Some(200) | Some(106) => OperationState::Succeeded,
        // OperationCreated / Started / Running / Cancelling
        Some(100) | Some(101) | Some(103) | Some(104) => OperationState::StillRunning,
        Some(105) => OperationState::Failed("the operation was cancelled".to_string()),
        Some(102) => OperationState::Failed("the operation was stopped".to_string()),
        Some(107) => OperationState::Failed("the operation failed".to_string()),
        Some(code) => OperationState::Failed(if status.is_empty() {
            format!("the operation ended with status {code}")
        } else {
            status.to_string()
        }),
        // No `status_code`: a synchronous reply (nothing to wait for), or an
        // older Incus that omits it on `/wait`. Never invent a failure here —
        // only a status that explicitly says so counts.
        None => match status {
            "Failure" | "Failed" => OperationState::Failed("the operation failed".to_string()),
            "Running" | "Pending" | "Started" | "Cancelling" => OperationState::StillRunning,
            _ => OperationState::Succeeded,
        },
    }
}

// ── Wire types ──────────────────────────────────────────────────────────────

/// One instance from `GET /1.0/instances?recursion=2` — the recursion pulls in
/// `state` and `snapshots` in the same round-trip, so the list view needs no
/// follow-up calls.
#[derive(Debug, Clone, Deserialize)]
pub struct IncusInstance {
    pub name: String,
    #[serde(rename = "type")]
    pub instance_type: String,
    pub status: String,
    pub status_code: u16,
    #[serde(default)]
    pub architecture: String,
    #[serde(default, deserialize_with = "null_default")]
    pub config: HashMap<String, serde_json::Value>,
    #[serde(default, deserialize_with = "null_default")]
    pub devices: HashMap<String, serde_json::Value>,
    #[serde(default, deserialize_with = "null_default")]
    pub expanded_devices: HashMap<String, serde_json::Value>,
    #[serde(default, deserialize_with = "null_default")]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub created_at: String,
    /// Present only with `recursion=2`.
    #[serde(default)]
    pub state: Option<IncusInstanceState>,
    /// Present only with `recursion=2`.
    #[serde(default)]
    pub snapshots: Option<Vec<IncusSnapshot>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncusInstanceState {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub status_code: u16,
    #[serde(default)]
    pub pid: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    pub disk: HashMap<String, IncusDiskState>,
    #[serde(default)]
    pub memory: Option<IncusMemoryState>,
    #[serde(default)]
    pub network: Option<HashMap<String, IncusNetworkState>>,
    #[serde(default)]
    pub cpu: Option<IncusCpuState>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncusDiskState {
    #[serde(default)]
    pub usage: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncusMemoryState {
    #[serde(default)]
    pub usage: i64,
    #[serde(default)]
    pub usage_peak: i64,
    #[serde(default)]
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncusCpuState {
    #[serde(default)]
    pub usage: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncusNetworkState {
    #[serde(default)]
    pub addresses: Vec<IncusNetworkAddress>,
    #[serde(default)]
    pub hwaddr: String,
    #[serde(default)]
    pub state: String,
    #[serde(rename = "type", default)]
    pub net_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncusNetworkAddress {
    pub address: String,
    pub family: String,
    #[serde(default)]
    pub scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncusSnapshot {
    pub name: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub stateful: bool,
}

// ── Create request ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct CreateInstanceBody {
    pub name: String,
    #[serde(rename = "type")]
    pub instance_type: String,
    pub source: InstanceSource,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub config: HashMap<String, String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub devices: HashMap<String, serde_json::Value>,
    pub profiles: Vec<String>,
    pub start: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct InstanceSource {
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// `copy` only: `/1.0/instances/<source>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `copy` only: the snapshot of the source to copy from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_snapshot: Option<String>,
}

impl InstanceSource {
    /// Copy an existing instance (optionally from one of its snapshots).
    ///
    /// Incus copies the source's config and devices; the caller only supplies
    /// the new name and, optionally, a profile override.
    pub fn copy(source: &str, snapshot: Option<&str>) -> Self {
        Self {
            source_type: "copy".to_string(),
            source: Some(format!("/1.0/instances/{}", enc(source))),
            source_snapshot: snapshot.map(str::to_string),
            ..Default::default()
        }
    }
}

#[derive(Serialize)]
struct StateActionBody {
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    force: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<i64>,
}

#[derive(Serialize)]
struct SnapshotBody {
    name: String,
    stateful: bool,
}

#[derive(Serialize)]
struct RestoreBody {
    restore: String,
}

#[derive(Serialize)]
struct ConfigPatchBody {
    config: HashMap<String, String>,
}

#[derive(Serialize)]
struct ExecBody {
    command: Vec<String>,
    #[serde(rename = "wait-for-websocket")]
    wait_for_websocket: bool,
    interactive: bool,
    environment: HashMap<String, String>,
    width: u32,
    height: u32,
}

/// The secrets Incus hands back for an interactive `exec` — one bidirectional
/// data channel (`fd_0`) and one control channel (resize / signals).
#[derive(Debug, Clone)]
pub struct ExecSession {
    pub operation_id: String,
    pub fd_0_secret: String,
    pub control_secret: String,
}

// ── OS catalogue ────────────────────────────────────────────────────────────

/// One entry a normal person can pick from when creating a machine. `alias` is
/// resolved against the public LXC image server (`images:` remote).
#[derive(Debug, Clone, Serialize)]
pub struct OsOption {
    pub id: &'static str,
    pub label: &'static str,
    /// `"vm"` = KVM guest, `"container"` = system container. Some entries only
    /// make sense one way (a desktop image wants a VM); most support both and
    /// the UI lets the person choose.
    pub kinds: &'static [&'static str],
    pub alias: &'static str,
    /// Short "what is this / who is it for" line, already in plain language.
    pub blurb: &'static str,
    pub recommended: bool,
    /// No ready-made image exists (Windows): the wizard must send the person
    /// to the ISO install instead of offering a one-click create.
    pub iso_only: bool,
}

/// The curated list. All of these ship cloud-init, so the seeded login account
/// works on first boot.
pub fn os_catalogue() -> &'static [OsOption] {
    &[
        OsOption {
            id: "ubuntu-24.04",
            label: "Ubuntu 24.04 LTS",
            kinds: &["vm", "container"],
            alias: "ubuntu/24.04/cloud",
            blurb: "The most common choice. Great for web apps, tools and learning Linux.",
            recommended: true,
            iso_only: false,
        },
        OsOption {
            id: "ubuntu-22.04",
            label: "Ubuntu 22.04 LTS",
            kinds: &["vm", "container"],
            alias: "ubuntu/22.04/cloud",
            blurb: "Older long-term-support Ubuntu, for software that needs it.",
            recommended: false,
            iso_only: false,
        },
        OsOption {
            id: "debian-12",
            label: "Debian 12",
            kinds: &["vm", "container"],
            alias: "debian/12/cloud",
            blurb: "Rock-solid and lightweight. A good default for servers.",
            recommended: false,
            iso_only: false,
        },
        OsOption {
            id: "fedora-43",
            label: "Fedora 43",
            kinds: &["vm", "container"],
            alias: "fedora/43/cloud",
            blurb: "Cutting-edge packages, backed by Red Hat.",
            recommended: false,
            iso_only: false,
        },
        OsOption {
            id: "rocky-9",
            label: "Rocky Linux 9",
            kinds: &["vm", "container"],
            alias: "rockylinux/9/cloud",
            blurb: "A free stand-in for Red Hat Enterprise Linux.",
            recommended: false,
            iso_only: false,
        },
        OsOption {
            id: "alpine-3.21",
            label: "Alpine 3.21",
            kinds: &["container"],
            alias: "alpine/3.21/cloud",
            blurb: "Tiny. Boots in a blink — handy for a single small service.",
            recommended: false,
            iso_only: false,
        },
        OsOption {
            id: "ubuntu-24.04-minimal",
            label: "Ubuntu 24.04 Minimal",
            kinds: &["vm", "container"],
            alias: "ubuntu/24.04/cloud",
            blurb: "Same Ubuntu base with a small disk and 1 GB of RAM — for one lightweight service.",
            recommended: false,
            iso_only: false,
        },
        OsOption {
            id: "debian-12-minimal",
            label: "Debian 12 Minimal",
            kinds: &["vm", "container"],
            alias: "debian/12/cloud",
            blurb: "The smallest usual Debian footprint, for DNS, VPN or file helpers.",
            recommended: false,
            iso_only: false,
        },
        OsOption {
            id: "windows-11",
            label: "Windows 11",
            kinds: &["vm"],
            alias: "windows/11",
            blurb: "For Windows-only software. Install from your own ISO — a TPM and Secure Boot are wired up automatically.",
            recommended: false,
            iso_only: true,
        },
        OsOption {
            id: "windows-10",
            label: "Windows 10",
            kinds: &["vm"],
            alias: "windows/10",
            blurb: "For older Windows-only software. Install from your own ISO.",
            recommended: false,
            iso_only: true,
        },
    ]
}

/// Resolve a catalogue id to its image alias. Unknown ids fall back to the
/// recommended entry so the create call can still succeed with a sane default.
pub fn resolve_os_alias(id: &str) -> &'static str {
    os_catalogue()
        .iter()
        .find(|o| o.id == id)
        .or_else(|| os_catalogue().iter().find(|o| o.recommended))
        .map(|o| o.alias)
        .unwrap_or("ubuntu/24.04/cloud")
}

/// QEMU audio device attached when the person ticks "sound" in the wizard
/// (VMs only — containers share the host audio stack differently). `intel-hda`
/// with an `hda-micro` codec is the combination guest drivers expect without
/// extra setup.
pub fn audio_device() -> serde_json::Value {
    serde_json::json!({
        "type": "qemu",
        "driver": "intel-hda",
        "codec": "hda-micro",
    })
}

// ── Service ─────────────────────────────────────────────────────────────────

pub struct IncusService;

impl IncusService {
    /// Is the Incus daemon reachable?
    pub async fn is_available() -> bool {
        Self::request_json("GET", "/1.0", None).await.is_ok()
    }

    // ---- instances ----

    pub async fn list_instances() -> Result<Vec<IncusInstance>, IncusError> {
        let v = Self::request_json("GET", "/1.0/instances?recursion=2", None).await?;
        Self::metadata(v)
    }

    pub async fn get_instance(name: &str) -> Result<IncusInstance, IncusError> {
        let path = format!("/1.0/instances/{}?recursion=1", enc(name));
        match Self::request_json("GET", &path, None).await {
            Ok(v) => Self::metadata(v),
            Err(IncusError::Http(404, _)) => Err(IncusError::InstanceNotFound(name.to_string())),
            Err(e) => Err(e),
        }
    }

    pub async fn get_instance_state(name: &str) -> Result<IncusInstanceState, IncusError> {
        let path = format!("/1.0/instances/{}/state", enc(name));
        let v = Self::request_json("GET", &path, None).await?;
        Self::metadata(v)
    }

    /// POST a new instance. Returns the operation id (`/1.0/operations/<uuid>`)
    /// — the caller decides whether to wait.
    pub async fn create_instance(body: &CreateInstanceBody) -> Result<String, IncusError> {
        let payload = serde_json::to_vec(body)?;
        let v = Self::request_json("POST", "/1.0/instances", Some(&payload)).await?;
        Self::operation_id(&v)
    }

    pub async fn set_state(
        name: &str,
        action: &str,
        force: bool,
        timeout: Option<i64>,
    ) -> Result<String, IncusError> {
        let body = StateActionBody {
            action: action.to_string(),
            force: if force { Some(true) } else { None },
            timeout,
        };
        let payload = serde_json::to_vec(&body)?;
        let path = format!("/1.0/instances/{}/state", enc(name));
        let v = Self::request_json("PUT", &path, Some(&payload)).await?;
        Self::operation_id(&v)
    }

    pub async fn delete_instance(name: &str) -> Result<String, IncusError> {
        let path = format!("/1.0/instances/{}", enc(name));
        let v = Self::request_json("DELETE", &path, None).await?;
        Self::operation_id(&v)
    }

    pub async fn update_config(
        name: &str,
        config: HashMap<String, String>,
    ) -> Result<(), IncusError> {
        let payload = serde_json::to_vec(&ConfigPatchBody { config })?;
        let path = format!("/1.0/instances/{}", enc(name));
        Self::request_json("PATCH", &path, Some(&payload)).await?;
        Ok(())
    }

    /// Remove one device from an instance. Incus `PATCH` does **not** drop a
    /// device given `null`, so this is a read-modify-`PUT` of the whole config.
    pub async fn remove_device(name: &str, device: &str) -> Result<(), IncusError> {
        let inst = Self::get_instance(name).await?;
        if !inst.devices.contains_key(device) {
            return Ok(());
        }
        let mut devices = inst.devices.clone();
        devices.remove(device);
        let body = serde_json::json!({
            "architecture": inst.architecture,
            "config": inst.config,
            "devices": devices,
            "profiles": if inst.profiles.is_empty() { vec!["default".to_string()] } else { inst.profiles.clone() },
        });
        let payload = serde_json::to_vec(&body)?;
        let path = format!("/1.0/instances/{}", enc(name));
        Self::request_json("PUT", &path, Some(&payload)).await?;
        Ok(())
    }

    // ---- snapshots ----

    pub async fn list_snapshots(name: &str) -> Result<Vec<IncusSnapshot>, IncusError> {
        let path = format!("/1.0/instances/{}/snapshots?recursion=1", enc(name));
        let v = Self::request_json("GET", &path, None).await?;
        Self::metadata(v)
    }

    pub async fn create_snapshot(
        name: &str,
        snap: &str,
        stateful: bool,
    ) -> Result<String, IncusError> {
        let payload = serde_json::to_vec(&SnapshotBody {
            name: snap.to_string(),
            stateful,
        })?;
        let path = format!("/1.0/instances/{}/snapshots", enc(name));
        let v = Self::request_json("POST", &path, Some(&payload)).await?;
        Self::operation_id(&v)
    }

    pub async fn delete_snapshot(name: &str, snap: &str) -> Result<String, IncusError> {
        let path = format!("/1.0/instances/{}/snapshots/{}", enc(name), enc(snap));
        let v = Self::request_json("DELETE", &path, None).await?;
        Self::operation_id(&v)
    }

    /// Roll the instance back to a snapshot (`PUT` with `{"restore": ...}`).
    pub async fn restore_snapshot(name: &str, snap: &str) -> Result<String, IncusError> {
        let payload = serde_json::to_vec(&RestoreBody {
            restore: snap.to_string(),
        })?;
        let path = format!("/1.0/instances/{}", enc(name));
        let v = Self::request_json("PUT", &path, Some(&payload)).await?;
        Self::operation_id(&v)
    }

    // ---- operations ----

    /// Block until `op_id` finishes, up to `timeout_secs`. `op_id` is what
    /// `create_instance` etc. return (`/1.0/operations/<uuid>`).
    ///
    /// Two things this deliberately does **not** do:
    ///
    /// * it does not use [`DEFAULT_TIMEOUT`] — the transport ceiling is the
    ///   operation's own budget plus [`WAIT_GRACE_SECS`] ([`wait_budget`]),
    ///   so a 900 s image pull is not cut off at 45 s;
    /// * it does not turn our own deadline into an error. Expiring means
    ///   "still running", which the caller reports as such with the operation
    ///   id — the instance is fine, it is just slow (ROADMAP 19.1).
    ///
    /// A real failure (an `err`, a `107`, a cancelled operation) is still an
    /// [`IncusError::Operation`] carrying Incus' own reason.
    pub async fn wait_for_operation(
        op_id: &str,
        timeout_secs: u64,
    ) -> Result<WaitOutcome, IncusError> {
        Self::wait_for_operation_at(SOCKET_PATH, op_id, timeout_secs).await
    }

    /// [`wait_for_operation`] against an explicit socket, so the contract is
    /// unit-tested over a throwaway Unix socket instead of a real daemon.
    async fn wait_for_operation_at(
        socket: &str,
        op_id: &str,
        timeout_secs: u64,
    ) -> Result<WaitOutcome, IncusError> {
        let path = format!(
            "{}/wait?timeout={}",
            op_id.trim_end_matches('/'),
            timeout_secs
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(WaitOutcome::StillRunning {
                    operation_id: op_id.to_string(),
                });
            }
            let budget = wait_budget(remaining.as_secs());
            let v = match Self::request_json_at(socket, "GET", &path, None, budget).await {
                Ok(v) => v,
                // Our ceiling fired: the daemon is slow, not broken.
                Err(IncusError::Timeout(_)) => {
                    return Ok(WaitOutcome::StillRunning {
                        operation_id: op_id.to_string(),
                    })
                }
                Err(e) => return Err(e),
            };
            match classify_operation(&v) {
                OperationState::Succeeded => return Ok(WaitOutcome::Completed),
                OperationState::StillRunning => {
                    // Incus answered "still running" instead of holding the
                    // request open (an older daemon, or `?timeout=` ignored):
                    // ask again, but never in a hot loop.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                OperationState::Failed(reason) => return Err(IncusError::Operation(reason)),
            }
        }
    }

    // ---- interactive console ----

    /// Start an interactive `exec` (a login shell). Works for containers
    /// immediately; for VMs it needs the Incus guest agent to be up (it is, a
    /// short while after boot, on every image in our catalogue).
    pub async fn exec_shell(name: &str, cols: u32, rows: u32) -> Result<ExecSession, IncusError> {
        let mut environment = HashMap::new();
        environment.insert("TERM".to_string(), "xterm-256color".to_string());
        environment.insert("HOME".to_string(), "/root".to_string());
        let body = ExecBody {
            // `su -l root` gives a proper login shell with a fresh environment;
            // falls back through the shells most images actually ship.
            command: vec![
                "sh".to_string(),
                "-c".to_string(),
                "exec $(command -v bash || command -v ash || command -v sh) -l".to_string(),
            ],
            wait_for_websocket: true,
            interactive: true,
            environment,
            width: cols.clamp(20, 500),
            height: rows.clamp(5, 300),
        };
        let payload = serde_json::to_vec(&body)?;
        let path = format!("/1.0/instances/{}/exec", enc(name));
        let v = Self::request_json("POST", &path, Some(&payload)).await?;

        let op_id = Self::operation_id(&v)?;
        let fds = v
            .get("metadata")
            .and_then(|m| m.get("metadata"))
            .and_then(|m| m.get("fds"))
            .ok_or_else(|| {
                IncusError::Operation("Incus did not return console channels".to_string())
            })?;
        let fd_0 = fds
            .get("0")
            .and_then(|s| s.as_str())
            .ok_or_else(|| IncusError::Operation("missing console data channel".to_string()))?
            .to_string();
        let control = fds
            .get("control")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string();
        Ok(ExecSession {
            operation_id: op_id,
            fd_0_secret: fd_0,
            control_secret: control,
        })
    }

    /// Open a raw WebSocket to an operation channel over the Incus Unix socket.
    /// Used by the console relay for both the data and the control channel.
    pub async fn open_operation_ws(
        op_id: &str,
        secret: &str,
    ) -> Result<tokio_tungstenite::WebSocketStream<UnixStream>, IncusError> {
        let uuid = op_id.rsplit('/').next().unwrap_or(op_id);
        let uri = format!(
            "ws://localhost/1.0/operations/{}/websocket?secret={}",
            uuid, secret
        );
        let stream = UnixStream::connect(SOCKET_PATH)
            .await
            .map_err(IncusError::Io)?;
        let (ws, _resp) = tokio_tungstenite::client_async(uri, stream)
            .await
            .map_err(|e| IncusError::Transport(e.to_string()))?;
        Ok(ws)
    }

    // ── HTTP transport over the Unix socket ─────────────────────────────────

    async fn request_json(
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<serde_json::Value, IncusError> {
        Self::request_json_with_timeout(method, path, body, DEFAULT_TIMEOUT).await
    }

    /// Same call with an explicit transport ceiling. Every caller is bounded:
    /// [`DEFAULT_TIMEOUT`] for ordinary reads/writes, [`wait_budget`] for a
    /// `/wait` (which is allowed to take as long as the operation does).
    async fn request_json_with_timeout(
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<serde_json::Value, IncusError> {
        Self::request_json_at(SOCKET_PATH, method, path, body, timeout).await
    }

    /// The transport with an explicit socket path, so the `/wait` contract can
    /// be exercised against a throwaway socket in the unit tests.
    async fn request_json_at(
        socket: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<serde_json::Value, IncusError> {
        match tokio::time::timeout(
            timeout,
            Self::request_json_inner(socket, method, path, body),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(IncusError::Timeout(timeout.as_secs())),
        }
    }

    async fn request_json_inner(
        socket: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<serde_json::Value, IncusError> {
        let stream = match UnixStream::connect(socket).await {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(IncusError::NotAvailable)
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return Err(IncusError::NotAvailable)
            }
            // A non-root process that cannot open the socket — treat it as
            // "Incus not usable here" rather than a scary I/O error. HomeVault
            // runs as root in production, so this is really a dev-box case.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(IncusError::NotAvailable)
            }
            Err(e) => return Err(IncusError::Io(e)),
        };
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| IncusError::Transport(e.to_string()))?;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                log::debug!("Incus HTTP connection closed: {}", e);
            }
        });

        let mut builder = hyper::Request::builder()
            .method(method)
            .uri(format!("http://localhost{}", path))
            .header("Host", "localhost")
            .header("Accept", "application/json");
        let request = match body {
            Some(b) => {
                builder = builder.header("Content-Type", "application/json");
                builder
                    .body(http_body_util::Full::new(Bytes::from(b.to_vec())))
                    .map_err(|e| IncusError::Transport(e.to_string()))?
            }
            None => builder
                .body(http_body_util::Full::new(Bytes::new()))
                .map_err(|e| IncusError::Transport(e.to_string()))?,
        };

        let resp = sender
            .send_request(request)
            .await
            .map_err(|e| IncusError::Transport(e.to_string()))?;
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| IncusError::Transport(e.to_string()))?
            .to_bytes();

        let value: serde_json::Value = serde_json::from_slice(&bytes)?;

        // Incus signals errors both by HTTP status and by an `{"type":"error"}`
        // envelope — treat either as an error.
        if value.get("type").and_then(|t| t.as_str()) == Some("error") {
            let code = value
                .get("error_code")
                .and_then(|c| c.as_u64())
                .unwrap_or(status.as_u16() as u64) as u16;
            let msg = value
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown Incus error")
                .to_string();
            return Err(IncusError::Http(code, msg));
        }
        if !status.is_success() {
            let msg = value
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("request failed")
                .to_string();
            return Err(IncusError::Http(status.as_u16(), msg));
        }
        Ok(value)
    }

    fn metadata<T: for<'de> Deserialize<'de>>(v: serde_json::Value) -> Result<T, IncusError> {
        let meta = v
            .get("metadata")
            .cloned()
            .ok_or_else(|| IncusError::Operation("Incus response had no data".to_string()))?;
        serde_json::from_value(meta).map_err(IncusError::Serde)
    }

    /// The operation URL to follow, or `""` when Incus already finished the
    /// work synchronously (nothing to wait for).
    ///
    /// An **async** reply with no `operation` field is an error: returning
    /// `""` there would tell every caller "already done" about a request whose
    /// outcome nobody knows — that is how a successful create used to be
    /// reported as failed, and a failed one as complete.
    fn operation_id(v: &serde_json::Value) -> Result<String, IncusError> {
        if let Some(op) = v
            .get("operation")
            .and_then(|o| o.as_str())
            .filter(|s| !s.is_empty())
        {
            return Ok(op.to_string());
        }
        match v.get("type").and_then(|t| t.as_str()) {
            Some("sync") => Ok(String::new()),
            _ => Err(IncusError::Operation(
                "Incus accepted the request but did not return an operation to follow".to_string(),
            )),
        }
    }
}

/// URL-encode a single path segment (instance / snapshot name).
fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

// ── cloud-init ──────────────────────────────────────────────────────────────

/// Build the `#cloud-config` user-data that seeds the login account on a fresh
/// machine. The password is stored **only** as a SHA-512 crypt hash — the
/// plaintext never lands in the instance config or any log.
pub fn build_cloud_init(username: &str, password_plain: &str) -> String {
    use sha_crypt::{PasswordHasher, ShaCrypt};

    let hash = ShaCrypt::SHA512
        .hash_password(password_plain.as_bytes())
        .map(|h| h.as_str().to_string())
        .unwrap_or_default();
    // YAML-safe: the username is already validated to [a-z0-9_-], the hash is
    // base64-ish crypt output with no special YAML characters.
    format!(
        "#cloud-config\n\
         users:\n\
         \x20\x20- name: {user}\n\
         \x20\x20\x20\x20groups: [sudo, wheel, adm]\n\
         \x20\x20\x20\x20sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n\
         \x20\x20\x20\x20shell: /bin/bash\n\
         \x20\x20\x20\x20lock_passwd: false\n\
         \x20\x20\x20\x20passwd: \"{hash}\"\n\
         ssh_pwauth: true\n\
         disable_root: false\n\
         chpasswd:\n\
         \x20\x20expire: false\n",
        user = username,
        hash = hash,
    )
}

// ── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha_crypt::PasswordVerifier;

    #[test]
    fn enc_escapes_path_segments() {
        assert_eq!(enc("my-vm"), "my-vm");
        assert_eq!(enc("my vm"), "my%20vm");
        assert_eq!(enc("a/b"), "a%2Fb");
        assert_eq!(enc("a..b"), "a..b");
    }

    #[test]
    fn metadata_extracts_list() {
        let v = json!({
            "type": "sync",
            "metadata": [
                {"name": "web", "type": "virtual-machine", "status": "Running", "status_code": 103},
                {"name": "db", "type": "container", "status": "Stopped", "status_code": 102}
            ]
        });
        let list: Vec<IncusInstance> = IncusService::metadata(v).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "web");
        assert_eq!(list[0].instance_type, "virtual-machine");
        assert_eq!(list[1].status_code, 102);
    }

    #[test]
    fn metadata_parses_recursion2_state_and_snapshots() {
        let v = json!({
            "type": "sync",
            "metadata": [{
                "name": "web",
                "type": "virtual-machine",
                "status": "Running",
                "status_code": 103,
                "config": {"limits.cpu": "2", "limits.memory": "2048MiB", "image.description": "Ubuntu 24.04"},
                "devices": {"root": {"type": "disk", "path": "/", "size": "20GiB"}},
                "state": {
                    "status": "Running", "status_code": 103, "pid": 4242,
                    "memory": {"usage": 1073741824_i64, "total": 2147483648_i64},
                    "cpu": {"usage": 500000000_i64},
                    "network": {"eth0": {"addresses": [
                        {"address": "10.1.2.3", "family": "inet", "scope": "global"},
                        {"address": "fe80::1", "family": "inet6", "scope": "link"}
                    ], "hwaddr": "00:11:22:33:44:55", "state": "up", "type": "broadcast"}}
                },
                "snapshots": [{"name": "before-upgrade", "created_at": "2026-01-01T00:00:00Z", "stateful": false}]
            }]
        });
        let list: Vec<IncusInstance> = IncusService::metadata(v).unwrap();
        let inst = &list[0];
        let st = inst.state.as_ref().unwrap();
        assert_eq!(st.pid, Some(4242));
        assert_eq!(st.memory.as_ref().unwrap().total, 2_147_483_648_i64);
        let net = st.network.as_ref().unwrap().get("eth0").unwrap();
        assert_eq!(net.addresses[0].address, "10.1.2.3");
        assert_eq!(inst.snapshots.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn operation_id_reads_async_field() {
        let v = json!({"type": "async", "operation": "/1.0/operations/abc-123"});
        assert_eq!(
            IncusService::operation_id(&v).unwrap(),
            "/1.0/operations/abc-123"
        );
        // A synchronous reply has nothing to follow — `""` is honest here.
        let v = json!({"type": "sync"});
        assert_eq!(IncusService::operation_id(&v).unwrap(), "");
    }

    #[test]
    fn operation_id_refuses_an_async_reply_without_an_operation() {
        // ROADMAP 19.1: this used to return `""`, which every caller reads as
        // "already finished" — a request whose outcome is unknown was reported
        // as done.
        for v in [
            json!({"type": "async"}),
            json!({"type": "async", "operation": ""}),
            json!({"metadata": {}}),
        ] {
            let e = IncusService::operation_id(&v).unwrap_err();
            assert!(
                matches!(e, IncusError::Operation(_)),
                "expected a named error, got {e:?}"
            );
            assert!(e.to_string().contains("did not return an operation"));
        }
    }

    #[test]
    fn classify_operation_reads_the_async_status_codes() {
        // success
        assert_eq!(
            classify_operation(
                &json!({"type": "async", "metadata": {"status": "Success", "status_code": 200}})
            ),
            OperationState::Succeeded
        );
        // an operation that is still working (100/101/103/104)
        for code in [100, 101, 103, 104] {
            assert_eq!(
                classify_operation(
                    &json!({"metadata": {"status": "Running", "status_code": code}})
                ),
                OperationState::StillRunning,
                "status_code {code} must read as still running"
            );
        }
        // terminal failures, each with Incus' own wording when it gives one
        assert_eq!(
            classify_operation(
                &json!({"metadata": {"status": "Failure", "status_code": 107, "err": "not enough disk"}})
            ),
            OperationState::Failed("not enough disk".to_string())
        );
        assert_eq!(
            classify_operation(&json!({"metadata": {"status_code": 105}})),
            OperationState::Failed("the operation was cancelled".to_string())
        );
        assert_eq!(
            classify_operation(&json!({"metadata": {"status_code": 107}})),
            OperationState::Failed("the operation failed".to_string())
        );
        assert_eq!(
            classify_operation(&json!({"metadata": {"status_code": 999, "status": "Weird"}})),
            OperationState::Failed("Weird".to_string())
        );
    }

    #[test]
    fn classify_operation_never_invents_a_failure() {
        // ROADMAP 19.1: a *synchronous* reply carries no operation status at
        // all. The old code read the missing code as 0 and answered "the
        // operation did not complete" — a successful create reported as failed.
        assert_eq!(
            classify_operation(
                &json!({"type": "sync", "status_code": 200, "metadata": {"name": "web"}})
            ),
            OperationState::Succeeded
        );
        assert_eq!(
            classify_operation(&json!({"type": "sync", "metadata": {"name": "web"}})),
            OperationState::Succeeded
        );
        assert_eq!(
            classify_operation(&json!({"metadata": null})),
            OperationState::Succeeded
        );
        // ...but an explicit failure is still a failure.
        assert_eq!(
            classify_operation(&json!({"metadata": {"status": "Failure"}})),
            OperationState::Failed("the operation failed".to_string())
        );
        // An `err` wins over any status code.
        assert_eq!(
            classify_operation(&json!({"metadata": {"status_code": 200, "err": "boom"}})),
            OperationState::Failed("boom".to_string())
        );
    }

    #[test]
    fn wait_budget_outlives_the_operation_timeout() {
        // The 19.1 regression: a 900 s create wait was wrapped in the 45 s
        // default transport timeout, so every create "failed" at 45 s while
        // Incus kept building. Our ceiling must always sit above Incus' own.
        assert!(wait_budget(900) > Duration::from_secs(900));
        assert!(wait_budget(900) > DEFAULT_TIMEOUT);
        assert_eq!(wait_budget(45), Duration::from_secs(45 + WAIT_GRACE_SECS));
        assert_eq!(wait_budget(0), Duration::from_secs(WAIT_GRACE_SECS));
        // No overflow on a silly value.
        assert!(wait_budget(u64::MAX) >= Duration::from_secs(u64::MAX / 2));
    }

    // ── /wait against a throwaway Unix socket ───────────────────────────────
    //
    // The point of these is that the *contract*, not just the pure classifier,
    // holds: a slow or still-running operation is never reported as a failure,
    // and a synchronous reply is never reported as a failure either.

    /// Serve `body` (HTTP 200, one reply per connection) on a fresh temp socket.
    /// Returns the socket path and the directory to clean up.
    async fn fake_incus(body: serde_json::Value) -> (std::path::PathBuf, String) {
        use hyper::service::service_fn;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let dir = std::env::temp_dir().join(format!(
            "hv-incus-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("unix.socket");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let payload = body.to_string();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let payload = payload.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |_req: hyper::Request<hyper::body::Incoming>| {
                        let payload = payload.clone();
                        async move {
                            Ok::<_, std::convert::Infallible>(
                                hyper::Response::builder()
                                    .status(200)
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from(payload)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });
        let socket = path.to_string_lossy().to_string();
        (dir, socket)
    }

    #[tokio::test]
    async fn wait_reports_completed_on_an_async_success() {
        let (dir, socket) = fake_incus(json!({
            "type": "async",
            "metadata": {"status": "Success", "status_code": 200, "err": ""}
        }))
        .await;
        assert_eq!(
            IncusService::wait_for_operation_at(&socket, "/1.0/operations/abc", 5)
                .await
                .unwrap(),
            WaitOutcome::Completed
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The exact 19.1 regression, end to end: a *synchronous* reply has no
    /// operation status, and it used to be read as "the operation did not
    /// complete" — a successful create reported as failed.
    #[tokio::test]
    async fn wait_reads_a_synchronous_reply_as_completed() {
        let (dir, socket) = fake_incus(json!({
            "type": "sync", "status_code": 200, "metadata": {"name": "web"}
        }))
        .await;
        assert_eq!(
            IncusService::wait_for_operation_at(&socket, "/1.0/operations/abc", 5)
                .await
                .unwrap(),
            WaitOutcome::Completed
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An operation that never finishes must come back as `StillRunning` with
    /// the id — after its own deadline, not as an error, and not hanging.
    #[tokio::test]
    async fn wait_reports_still_running_when_the_deadline_expires() {
        let (dir, socket) = fake_incus(json!({
            "type": "async",
            "metadata": {"status": "Running", "status_code": 103}
        }))
        .await;
        let started = std::time::Instant::now();
        let out = IncusService::wait_for_operation_at(&socket, "/1.0/operations/slow-1", 1)
            .await
            .unwrap();
        assert_eq!(
            out,
            WaitOutcome::StillRunning {
                operation_id: "/1.0/operations/slow-1".to_string()
            }
        );
        // Bounded by the deadline (1 s) plus the in-flight 500 ms poll gap.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait must give up at its deadline"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A real Incus failure still fails, carrying Incus' own reason.
    #[tokio::test]
    async fn wait_keeps_a_real_failure_a_failure() {
        let (dir, socket) = fake_incus(json!({
            "type": "async",
            "metadata": {"status": "Failure", "status_code": 107, "err": "not enough disk"}
        }))
        .await;
        let e = IncusService::wait_for_operation_at(&socket, "/1.0/operations/abc", 5)
            .await
            .unwrap_err();
        assert!(matches!(e, IncusError::Operation(_)));
        assert_eq!(e.to_string(), "not enough disk");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A socket nobody listens on is `NotAvailable` (the "Incus is not
    /// installed" path), never a panic or a hang.
    #[tokio::test]
    async fn wait_on_a_missing_socket_is_not_available() {
        let missing = format!("/tmp/hv-no-such-incus-{}.socket", std::process::id());
        let e = IncusService::wait_for_operation_at(&missing, "/1.0/operations/x", 2)
            .await
            .unwrap_err();
        assert!(matches!(e, IncusError::NotAvailable), "got {e:?}");
    }

    #[test]
    fn copy_source_points_at_the_source_instance_and_snapshot() {
        let source = InstanceSource::copy("source-vm", Some("before-upgrade"));
        let j = serde_json::to_value(&source).unwrap();
        assert_eq!(j["type"], "copy");
        assert_eq!(j["source"], "/1.0/instances/source-vm");
        assert_eq!(j["source_snapshot"], "before-upgrade");
        assert!(j.get("server").is_none());
        assert!(j.get("protocol").is_none());
        assert!(j.get("alias").is_none());

        let current = InstanceSource::copy("source-vm", None);
        let j = serde_json::to_value(&current).unwrap();
        assert_eq!(j["source"], "/1.0/instances/source-vm");
        assert!(j.get("source_snapshot").is_none());
    }

    #[test]
    fn create_body_serializes_to_incus_shape() {
        let body = CreateInstanceBody {
            name: "test".to_string(),
            instance_type: "virtual-machine".to_string(),
            source: InstanceSource {
                source_type: "image".to_string(),
                server: Some("https://images.linuxcontainers.org".to_string()),
                protocol: Some("simplestreams".to_string()),
                alias: Some("ubuntu/24.04/cloud".to_string()),
                ..Default::default()
            },
            config: HashMap::from([("limits.cpu".to_string(), "2".to_string())]),
            devices: HashMap::new(),
            profiles: vec!["default".to_string()],
            start: true,
        };
        let j = serde_json::to_value(&body).unwrap();
        assert_eq!(j["type"], "virtual-machine");
        assert_eq!(j["source"]["type"], "image");
        assert_eq!(j["source"]["alias"], "ubuntu/24.04/cloud");
        assert_eq!(j["start"], true);
        assert_eq!(j["config"]["limits.cpu"], "2");
        // empty devices map must be omitted, not sent as {}
        assert!(j.get("devices").is_none());
    }

    #[test]
    fn os_catalogue_ids_are_unique_and_kinds_valid() {
        let cat = os_catalogue();
        assert!(cat.len() >= 4);
        let mut ids: Vec<&str> = cat.iter().map(|o| o.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), cat.len(), "duplicate OS id");
        assert_eq!(cat.iter().filter(|o| o.recommended).count(), 1);
        for o in cat {
            assert!(!o.kinds.is_empty());
            for k in o.kinds {
                assert!(*k == "vm" || *k == "container");
            }
            assert!(o.alias.contains('/'));
        }
    }

    #[test]
    fn os_catalogue_windows_entries_are_iso_only_vms() {
        for o in os_catalogue().iter().filter(|o| o.iso_only) {
            assert_eq!(o.kinds, &["vm"]);
        }
        let win11 = os_catalogue()
            .iter()
            .find(|o| o.id == "windows-11")
            .unwrap();
        assert!(win11.iso_only);
        let win10 = os_catalogue()
            .iter()
            .find(|o| o.id == "windows-10")
            .unwrap();
        assert!(win10.iso_only);
        assert!(os_catalogue().iter().filter(|o| o.iso_only).count() >= 2);
    }

    #[test]
    fn audio_device_is_a_qemu_hda() {
        let d = audio_device();
        assert_eq!(d["type"], "qemu");
        assert_eq!(d["driver"], "intel-hda");
    }

    #[test]
    fn resolve_os_alias_falls_back_to_recommended() {
        assert_eq!(resolve_os_alias("ubuntu-24.04"), "ubuntu/24.04/cloud");
        assert_eq!(resolve_os_alias("debian-12"), "debian/12/cloud");
        // unknown -> the single recommended entry
        assert_eq!(resolve_os_alias("nonsense"), "ubuntu/24.04/cloud");
    }

    #[test]
    fn cloud_init_hashes_password_and_never_stores_plaintext() {
        let ud = build_cloud_init("alice", "s3cr3t-p@ss");
        assert!(ud.starts_with("#cloud-config\n"));
        assert!(ud.contains("name: alice"));
        assert!(ud.contains("ssh_pwauth: true"));
        assert!(
            ud.contains("passwd: \"$6$"),
            "expected a SHA-512 crypt hash"
        );
        assert!(
            !ud.contains("s3cr3t-p@ss"),
            "plaintext password leaked into cloud-init"
        );
        // the hash must actually verify
        let hash = ud
            .lines()
            .find_map(|l| l.trim().strip_prefix("passwd: \""))
            .map(|s| s.trim_end_matches('"'))
            .unwrap();
        assert!(sha_crypt::ShaCrypt::SHA512
            .verify_password(
                b"s3cr3t-p@ss",
                sha_crypt::PasswordHashRef::new(hash).expect("valid MCF hash")
            )
            .is_ok());
    }

    #[test]
    fn incus_error_status_codes() {
        assert_eq!(IncusError::NotAvailable.status_code(), 503);
        assert_eq!(IncusError::InstanceNotFound("x".into()).status_code(), 404);
        assert_eq!(IncusError::Http(409, "taken".into()).status_code(), 409);
        assert_eq!(IncusError::Operation("boom".into()).status_code(), 500);
    }

    #[test]
    fn instance_state_tolerates_missing_optional_fields() {
        let st: IncusInstanceState = serde_json::from_value(json!({
            "status": "Stopped", "status_code": 102
        }))
        .unwrap();
        assert_eq!(st.status_code, 102);
        assert!(st.memory.is_none());
        assert!(st.network.is_none());
    }

    #[test]
    fn instance_state_tolerates_explicit_nulls() {
        // A freshly-booted VM: Incus sends `"disk": null` (not absent). Plain
        // `#[serde(default)]` would fail here — `null_default` must save it.
        let st: IncusInstanceState = serde_json::from_value(json!({
            "status": "Running", "status_code": 103, "pid": 123,
            "disk": null, "memory": null, "network": null, "cpu": null
        }))
        .unwrap();
        assert_eq!(st.status_code, 103);
        assert!(st.disk.is_empty());
        assert!(st.memory.is_none());

        let inst: IncusInstance = serde_json::from_value(json!({
            "name": "iso-vm", "type": "virtual-machine", "status": "Running", "status_code": 103,
            "config": null, "devices": null, "expanded_devices": null, "profiles": null,
            "state": { "status": "Running", "status_code": 103, "disk": null }
        }))
        .unwrap();
        assert!(inst.config.is_empty());
        assert!(inst.state.unwrap().disk.is_empty());
    }
}
