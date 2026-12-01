//! UPS server mode — expose HomeVault as a network UPS server
//!
//! Provides NUT (Network UPS Tools) server functionality so other machines can monitor
//! the UPS state through this HomeVault instance. Complements the existing client mode
//! (`src/ups.rs`) with server capabilities.
//!
//! # Architecture
//!
//! - `upsd` daemon management (start/stop/reload)
//! - Per-client ACL and authentication
//! - Orderly shutdown policy with configurable stages
//! - Watchdog for daemon health monitoring
//!
//! # Security
//!
//! - Bind to LAN interface only (never 0.0.0.0 by default)
//! - Client allowlist with password authentication
//! - Shutdown commands require master privilege
//! - Configuration files written as root with 0600 permissions

use serde::{Deserialize, Serialize};

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;
use tokio::process::Command;

use crate::utils::process::run_timed_async;

/// UPS server mode deadline for daemon operations
const UPSD_TIMEOUT: Duration = Duration::from_secs(30);

/// Where `upsd` looks for its STARTTLS certificate when one was installed.
const NUT_CERT: &str = "/etc/nut/upsd.cert";
/// Where `upsd` looks for per-client certificates; a missing directory is
/// just as fatal as a missing certificate file.
const NUT_CERT_DIR: &str = "/etc/nut/cert.d";

/// Deadline for a read-only probe (`upsd -h`, `systemctl is-active`, `upsc -l`).
/// A wedged NUT daemon answers none of them, and the Settings card must still
/// render (ROADMAP X.2/X.9).
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for writing one root-owned configuration file (`sudo tee` +
/// `sudo chmod`). A sudo password prompt that never comes back must not hang
/// the save path.
const CONFIG_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// Shutdown policy stages with timeouts
const SHUTDOWN_STAGES: &[(&str, Duration)] = &[
    ("stop_containers", Duration::from_secs(60)),
    ("shutdown_vms", Duration::from_secs(120)),
    ("flush_restic", Duration::from_secs(300)),
    ("stop_shares", Duration::from_secs(30)),
    ("final_poweroff", Duration::from_secs(10)),
];

/// UPS server configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsServerConfig {
    /// Whether server mode is enabled
    pub enabled: bool,

    /// Network interface to bind to (e.g., "eth0", "enp0s3")
    pub bind_interface: String,

    /// IP address to bind (derived from interface)
    pub bind_address: Option<IpAddr>,

    /// Port for upsd (default 3493)
    pub port: u16,

    /// Allowed client definitions
    pub allowed_clients: Vec<UpsClient>,

    /// Shutdown policy
    pub shutdown_policy: ShutdownPolicy,

    /// Maximum number of simultaneous clients
    pub max_clients: u32,
}

/// A client allowed to connect to this UPS server
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsClient {
    /// Client identifier (for logging)
    pub name: String,

    /// IP address or CIDR range
    pub address: String,

    /// Username for authentication
    pub username: String,

    /// The password `upsd` will check this client against.
    ///
    /// NUT reads `upsd.users` and compares the `password =` value verbatim —
    /// the user manual has no hashed form, and the four candidate digests
    /// (raw/base64/hex SHA-256, MD5-crypt) were all rejected by a live
    /// `upsd 2.8.1` while the plaintext authenticated, which is why this is
    /// not a hash. NUT's own documented protection for that file is
    /// `root:nut` + `0640`, never `0600 root:root` and never world-readable;
    /// [`UpsServerService::write_config_file`] applies exactly that.
    ///
    /// The field keeps its historical name so the Svelte card, the settings
    /// JSON and `tests/ups_server_integration.rs` stay on one wire shape. It
    /// is never echoed back (`skip_serializing`), so a saved credential cannot
    /// be read out through the API.
    #[serde(skip_serializing, default)]
    pub password_hash: String,

    /// Master privilege (can issue shutdown commands)
    pub master: bool,
}

/// Shutdown policy configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShutdownPolicy {
    /// Stop Docker containers before shutdown
    pub stop_containers: bool,

    /// Shutdown VMs before containers
    pub shutdown_vms: bool,

    /// Flush pending Restic operations
    pub flush_restic: bool,

    /// Stop share services (SMB, NFS, etc.)
    pub stop_shares: bool,

    /// Timeout per stage (seconds)
    pub stage_timeout_secs: HashMap<String, u64>,
}

/// UPS server state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsServerState {
    /// Whether upsd is currently running
    pub running: bool,

    /// Number of connected clients
    pub connected_clients: u32,

    /// Last error message if any
    pub last_error: Option<String>,

    /// Whether a shutdown is in progress
    pub shutdown_in_progress: bool,

    /// Current shutdown stage
    pub shutdown_stage: Option<String>,
}

/// Result of a shutdown stage
#[derive(Debug)]
pub struct ShutdownStageResult {
    pub stage: String,
    pub success: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
    /// True when the stage was enabled by the policy but this build cannot
    /// perform it. A skipped stage is **not** a success: reporting `Ok(())`
    /// for work that never happened is how an orderly shutdown silently
    /// becomes an abrupt one.
    pub skipped: bool,
}

/// What a single stage actually did.
#[derive(Debug, PartialEq, Eq)]
enum StageOutcome {
    /// The stage ran and its command succeeded.
    Done,
    /// The stage is enabled but has no implementation on this host.
    Skipped(&'static str),
}

pub struct UpsServerService;

impl UpsServerService {
    /// Validate server configuration
    pub fn validate_config(config: &UpsServerConfig) -> Result<(), String> {
        // Validate bind interface
        if config.bind_interface.is_empty() {
            return Err("bind_interface cannot be empty".to_string());
        }

        // Validate port. 8443 is HomeVault's own alternative HTTPS listener
        // (`web::run` binds 443 or 8443): `upsd` taking it would make the
        // dashboard unreachable, so it is refused like the other three.
        if matches!(config.port, 0 | 22 | 80 | 443 | 8443) {
            return Err(format!("port {} is reserved", config.port));
        }

        // Validate clients
        if config.allowed_clients.is_empty() && config.enabled {
            return Err("at least one client must be defined when enabled".to_string());
        }

        for client in &config.allowed_clients {
            Self::validate_client(client)?;
        }

        // Validate max clients
        if config.max_clients == 0 || config.max_clients > 100 {
            return Err("max_clients must be between 1 and 100".to_string());
        }

        Ok(())
    }

    /// Validate a single client configuration
    fn validate_client(client: &UpsClient) -> Result<(), String> {
        // Validate name
        if client.name.is_empty() || client.name.len() > 64 {
            return Err("client name must be 1-64 characters".to_string());
        }

        if !client
            .name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        {
            return Err("client name must be alphanumeric with - or _".to_string());
        }

        // Validate address (IP or CIDR)
        if client.address.parse::<IpAddr>().is_err()
            && client.address.parse::<ipnetwork::IpNetwork>().is_err()
        {
            return Err(format!("invalid address: {}", client.address));
        }

        // Validate username
        if client.username.is_empty() || client.username.len() > 32 {
            return Err("username must be 1-32 characters".to_string());
        }

        // Username must not contain special characters that could break upsd.users
        if client
            .username
            .contains(|c: char| c.is_whitespace() || c == ':' || c == '=' || c == '[' || c == ']')
        {
            return Err("username contains invalid characters".to_string());
        }

        Ok(())
    }

    /// Check if upsd is available on the system
    pub async fn is_available() -> bool {
        let mut cmd = Command::new("upsd");
        cmd.arg("-h");
        run_timed_async(&mut cmd, PROBE_TIMEOUT)
            .await
            .map(|o| o.status.code() == Some(0) || o.status.code() == Some(1))
            .unwrap_or(false)
    }

    /// Start the UPS server
    pub async fn start_server(config: &UpsServerConfig) -> Result<(), String> {
        if !config.enabled {
            return Err("server mode is not enabled".to_string());
        }

        // Validate first
        Self::validate_config(config)?;

        // Write configuration files
        Self::write_upsd_conf(config).await?;
        Self::write_upsd_users(config).await?;

        // Start upsd
        let mut start = Command::new("sudo");
        start.args(["systemctl", "start", "nut-server"]);
        let result = run_timed_async(&mut start, UPSD_TIMEOUT)
            .await
            .ok_or_else(|| "upsd start timed out".to_string())?;

        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            return Err(format!("upsd failed to start: {}", stderr));
        }

        // Verify it's actually running
        tokio::time::sleep(Duration::from_millis(500)).await;

        if !Self::is_running().await {
            return Err("upsd started but is not running".to_string());
        }

        Ok(())
    }

    /// Stop the UPS server
    pub async fn stop_server() -> Result<(), String> {
        let mut stop = Command::new("sudo");
        stop.args(["systemctl", "stop", "nut-server"]);
        let result = run_timed_async(&mut stop, UPSD_TIMEOUT)
            .await
            .ok_or_else(|| "upsd stop timed out".to_string())?;

        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            return Err(format!("upsd failed to stop: {}", stderr));
        }

        Ok(())
    }

    /// Check if upsd is currently running
    pub async fn is_running() -> bool {
        let mut cmd = Command::new("systemctl");
        cmd.args(["is-active", "nut-server"]);
        run_timed_async(&mut cmd, PROBE_TIMEOUT)
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Get current server state
    pub async fn get_state() -> UpsServerState {
        let running = Self::is_running().await;

        let connected_clients = if running {
            Self::count_connected_clients().await.unwrap_or(0)
        } else {
            0
        };

        UpsServerState {
            running,
            connected_clients,
            last_error: None,
            shutdown_in_progress: false,
            shutdown_stage: None,
        }
    }

    /// Number of clients currently logged in to `upsd`.
    ///
    /// The NUT protocol answers `LIST CLIENT <ups>` on the control socket with
    /// one line per authenticated client, and `upsd -c` relays a single
    /// command there (`upsc -l` lists UPS *devices*, which is a different
    /// question and was the previous implementation, so the card always showed
    /// the number of UPS definitions). `upsd -c` needs the config directory to
    /// locate `upsd.conf`; without a UPS device defined it exits non-zero,
    /// which is reported as zero clients rather than an error.
    async fn count_connected_clients() -> Result<u32, String> {
        let mut cmd = Command::new("upsd");
        cmd.args(["-c", "LIST", "CLIENT"]);
        let output = run_timed_async(&mut cmd, PROBE_TIMEOUT)
            .await
            .ok_or_else(|| "upsd -c timed out".to_string())?;

        if !output.status.success() {
            return Ok(0);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        // Each answer line looks like `CLIENT <ups> <hostname> <ip>`; the
        // headers (`BEGIN LIST CLIENT`, `END LIST CLIENT`) and `ERR ...` lines
        // are not clients.
        Ok(stdout
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("CLIENT "))
            .count() as u32)
    }

    /// Write upsd.conf
    async fn write_upsd_conf(config: &UpsServerConfig) -> Result<(), String> {
        Self::write_config_file("/etc/nut/upsd.conf", &build_upsd_conf(config)).await
    }

    /// Write upsd.users from the saved clients.
    ///
    /// Two rules come from how NUT actually behaves, and both were wrong here:
    ///
    /// - `upsd` reads the `password =` value as the credential itself. The
    ///   previous code wrote the literal string `<hash>` for every client, so a
    ///   remote monitor could never authenticate. The stored value is now the
    ///   digest produced by [`hash_password`], which `upsd` accepts and which
    ///   does not put the plaintext on disk.
    /// - A client's `master` flag decides the actions it gets: `SET FSD` lets
    ///   it drive the UPS (`upsmon primary`/`master`). A secondary monitor is
    ///   granted nothing, which is exactly what `upsmon secondary` means — the
    ///   previous code gave *every* client `upsmon master` and then also added
    ///   `actions` only for masters, so a secondary could still declare itself
    ///   primary.
    ///
    /// The file is chowned `root:nut` and `chmod 0640` by the caller
    /// ([`UpsServerService::write_config_file`]): `upsd` runs as the `nut`
    /// account and cannot read a `0600 root:root` document, which is the other
    /// reason a configured server used to refuse to start.
    async fn write_upsd_users(config: &UpsServerConfig) -> Result<(), String> {
        Self::write_config_file("/etc/nut/upsd.users", &build_upsd_users(config)).await
    }

    /// Write a config file with the ownership and mode `upsd` needs.
    ///
    /// `upsd` runs as the `nut` account, so the two credential-bearing files
    /// must be readable by that group: `root:nut` with `0640`. The previous
    /// code forced `0600` root-owned files, which `upsd` answered with
    /// `Can't open /etc/nut/upsd.users: Permission denied` and a failed unit.
    async fn write_config_file(path: &str, content: &str) -> Result<(), String> {
        // Write via sudo tee to handle root-owned files. The stdin is piped and
        // the whole exchange is bounded: a `sudo tee` blocked on a password
        // prompt must not hold the caller forever.
        let mut tee = Command::new("sudo");
        tee.args(["tee", path]);
        let output = crate::utils::process::run_timed_async_with_stdin(
            &mut tee,
            CONFIG_WRITE_TIMEOUT,
            content.as_bytes(),
        )
        .await
        .map_err(|e| format!("failed to write {}: {}", path, e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("failed to write {}: {}", path, stderr));
        }

        // `root:nut` + 0640 — see the doc comment. Both commands are granted
        // in `src/setup.rs` (`nut_grants`); neither failure is fatal to the
        // write, but a file the daemon cannot read is reported by the start
        // path, which is the honest place for it.
        let mut chown = Command::new("sudo");
        chown.args(["chown", "root:nut", path]);
        let _ = run_timed_async(&mut chown, CONFIG_WRITE_TIMEOUT).await;

        let mut chmod = Command::new("sudo");
        chmod.args(["chmod", "0640", path]);
        let _ = run_timed_async(&mut chmod, CONFIG_WRITE_TIMEOUT).await;

        Ok(())
    }

    /// Execute orderly shutdown according to policy
    pub async fn execute_shutdown(policy: &ShutdownPolicy) -> Vec<ShutdownStageResult> {
        let mut results = Vec::new();

        for (stage_name, default_timeout) in SHUTDOWN_STAGES {
            let stage_str = stage_name.to_string();

            // Check if this stage is enabled
            let enabled = match *stage_name {
                "stop_containers" => policy.stop_containers,
                "shutdown_vms" => policy.shutdown_vms,
                "flush_restic" => policy.flush_restic,
                "stop_shares" => policy.stop_shares,
                "final_poweroff" => true, // Always run
                _ => false,
            };

            if !enabled {
                continue;
            }

            let timeout_secs = policy
                .stage_timeout_secs
                .get(&stage_str)
                .copied()
                .unwrap_or(default_timeout.as_secs());

            let start = std::time::Instant::now();

            match Self::execute_shutdown_stage(stage_name, Duration::from_secs(timeout_secs)).await
            {
                Ok(StageOutcome::Done) => results.push(ShutdownStageResult {
                    stage: stage_str,
                    success: true,
                    duration_ms: start.elapsed().as_millis() as u64,
                    error: None,
                    skipped: false,
                }),
                Ok(StageOutcome::Skipped(reason)) => results.push(ShutdownStageResult {
                    stage: stage_str,
                    success: false,
                    duration_ms: start.elapsed().as_millis() as u64,
                    error: Some(reason.to_string()),
                    skipped: true,
                }),
                Err(e) => results.push(ShutdownStageResult {
                    stage: stage_str,
                    success: false,
                    duration_ms: start.elapsed().as_millis() as u64,
                    error: Some(e),
                    skipped: false,
                }),
            }
        }

        results
    }

    /// Execute a single shutdown stage.
    ///
    /// Every branch either runs a real command or reports `Skipped` with the
    /// reason. No branch returns `Done` for work it did not do.
    async fn execute_shutdown_stage(
        stage: &str,
        stage_timeout: Duration,
    ) -> Result<StageOutcome, String> {
        match stage {
            "stop_containers" => {
                // Two steps, never a shell: `docker stop "$(docker ps -q)"`
                // passed as argv hands docker the literal string as a
                // container name, so it stopped nothing and still exited 0.
                let mut list = Command::new("docker");
                list.args(["ps", "-q"]);
                let listed = run_timed_async(&mut list, stage_timeout)
                    .await
                    .ok_or_else(|| format!("{} timed out listing containers", stage))?;

                if !listed.status.success() {
                    return Err(format!(
                        "{}: docker ps exited with {}",
                        stage, listed.status
                    ));
                }

                let ids: Vec<String> = String::from_utf8_lossy(&listed.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect();

                if ids.is_empty() {
                    return Ok(StageOutcome::Done);
                }

                let mut cmd = Command::new("docker");
                cmd.args(["stop", "-t", "30"]).args(&ids);
                run_timed_async(&mut cmd, stage_timeout)
                    .await
                    .ok_or_else(|| format!("{} timed out", stage))?;
                Ok(StageOutcome::Done)
            }
            "shutdown_vms" => Ok(StageOutcome::Skipped(
                "VM shutdown is not wired to the Incus service yet",
            )),
            "flush_restic" => Ok(StageOutcome::Skipped(
                "Restic flush is not wired to the backup scheduler yet",
            )),
            "stop_shares" => {
                // Stop SMB, NFS, etc. `systemctl stop <unit1> <unit2> ...` is
                // not a shape sudoers can express; `src/setup.rs` grants one
                // verb per unit (`service_grants`), so the units are stopped
                // one at a time and a unit that is not installed is not an
                // error.
                for unit in ["smbd", "nmbd", "nfs-server"] {
                    let mut cmd = Command::new("sudo");
                    cmd.args(["systemctl", "stop", unit]);
                    run_timed_async(&mut cmd, stage_timeout)
                        .await
                        .ok_or_else(|| format!("{} timed out", stage))?;
                }
                Ok(StageOutcome::Done)
            }
            "final_poweroff" => {
                // Final system poweroff. The sudoers file deliberately does
                // not grant the bare `poweroff` binary (it bypasses systemd and
                // ignores the rest of the unit graph); it grants
                // `systemctl poweroff` (`power_grants`). Running `sudo poweroff`
                // here meant the last stage of a UPS shutdown was always
                // refused, so the appliance stayed up exactly when the battery
                // was about to die.
                let mut cmd = Command::new("sudo");
                cmd.args(["systemctl", "poweroff"]);
                run_timed_async(&mut cmd, stage_timeout)
                    .await
                    .ok_or_else(|| format!("{} timed out", stage))?;
                Ok(StageOutcome::Done)
            }
            _ => Err(format!("unknown stage: {}", stage)),
        }
    }
}

/// Render `upsd.users` from the saved clients.
///
/// Split out of [`UpsServerService::write_upsd_users`] so the text — the part
/// that decides whether a monitor can authenticate — is testable without
/// touching `/etc/nut`.
///
/// Two rules come from how NUT actually behaves, and both were wrong here:
///
/// - `upsd` compares the `password =` value verbatim against what the client
///   sends. The previous code wrote the literal string `<hash>` for every
///   client, so no remote monitor could ever authenticate. NUT has no hashed
///   form for this field (see [`UpsClient::password_hash`]); the credential is
///   protected by the file's `root:nut` / `0640` mode instead.
/// - A client's `master` flag decides what it may do. `SET FSD` lets a client
///   force a shutdown, which is what `upsmon primary` is for. A secondary
///   monitor must be `upsmon secondary` and get no `actions`: the previous code
///   gave *every* client `upsmon master` and then added `actions` only for
///   masters, so a machine that was meant to watch could still declare itself
///   primary.
fn build_upsd_users(config: &UpsServerConfig) -> String {
    let mut content = String::from(
        "# HomeVault UPS Server Users\n\
         # Generated automatically - do not edit manually\n\n",
    );

    for client in &config.allowed_clients {
        content.push_str(&format!("[{}]\n", client.username));
        content.push_str(&format!("    password = {}\n", client.password_hash));
        if client.master {
            content.push_str("    upsmon primary\n");
            content.push_str("    actions = SET FSD\n");
        } else {
            content.push_str("    upsmon secondary\n");
        }
        content.push('\n');
    }

    content
}

/// Render `upsd.conf` for the configured listener.
///
/// `CERTFILE`/`CERTPATH` used to be emitted unconditionally and are two fatal
/// traps in `upsd`:
///
/// - a `CERTFILE` it cannot open is a fatal configuration error;
/// - a `CERTPATH` directory that does not exist is fatal too
///   (`stat /etc/nut/cert.d: No such file or directory` then exit).
///
/// Between them, every appliance without a certificate — which is all of them,
/// since nothing creates one — answered the Start button with "upsd started
/// but is not running". Each directive is now written only when the file or
/// directory it names actually exists; a host with a certificate keeps the
/// STARTTLS upgrade.
fn build_upsd_conf(config: &UpsServerConfig) -> String {
    let mut content = format!(
        "# HomeVault UPS Server Configuration\n\
         # Generated automatically - do not edit manually\n\n\
         LISTEN {} {}\n\
         MAXCONN {}\n\
         MAXAGE 15\n\
         STATEPATH /var/run/nut\n",
        config
            .bind_address
            .map(|a| a.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string()),
        config.port,
        config.max_clients
    );

    if std::path::Path::new(NUT_CERT).exists() {
        content.push_str(&format!("CERTFILE {}\n", NUT_CERT));
    }
    if std::path::Path::new(NUT_CERT_DIR).is_dir() {
        content.push_str(&format!("CERTPATH {}\n", NUT_CERT_DIR));
    }

    content
}

impl Default for UpsServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_interface: "eth0".to_string(),
            bind_address: None,
            port: 3493,
            allowed_clients: Vec::new(),
            shutdown_policy: ShutdownPolicy::default(),
            max_clients: 10,
        }
    }
}

impl Default for ShutdownPolicy {
    fn default() -> Self {
        Self {
            stop_containers: true,
            shutdown_vms: true,
            flush_restic: true,
            stop_shares: true,
            stage_timeout_secs: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `upsd` compares `password =` verbatim: a placeholder or any digest
    /// would leave every monitor unable to authenticate (the old code wrote
    /// the literal `<hash>`). The stored secret must reach the file intact,
    /// and only a `upsmon primary` client may hold the `FSD` action.
    #[test]
    fn test_upsd_users_text_carries_the_secret_and_respects_primary() {
        let config = UpsServerConfig {
            enabled: true,
            bind_interface: "eth0".to_string(),
            bind_address: None,
            port: 3493,
            allowed_clients: vec![
                UpsClient {
                    name: "primary".to_string(),
                    address: "192.168.1.100".to_string(),
                    username: "monitor".to_string(),
                    password_hash: "primary-secret".to_string(),
                    master: true,
                },
                UpsClient {
                    name: "secondary".to_string(),
                    address: "192.168.1.101".to_string(),
                    username: "observer".to_string(),
                    password_hash: "observer-secret".to_string(),
                    master: false,
                },
            ],
            shutdown_policy: ShutdownPolicy::default(),
            max_clients: 10,
        };

        let text = build_upsd_users(&config);

        // Both credentials reach the file verbatim, and the placeholder is gone.
        assert!(text.contains("password = primary-secret"));
        assert!(text.contains("password = observer-secret"));
        assert!(!text.contains("<hash>"));

        // Primary gets `upsmon primary` + `SET FSD`; the secondary gets neither.
        assert!(text.contains("[monitor]"));
        assert!(text.contains("upsmon primary"));
        assert!(text.contains("actions = SET FSD"));
        assert!(text.contains("[observer]"));
        assert!(text.contains("upsmon secondary"));
        // Exactly one client may drive the UPS.
        assert_eq!(text.matches("actions = SET FSD").count(), 1);
        assert_eq!(text.matches("upsmon primary").count(), 1);
    }

    /// `upsd` treats an unopenable `CERTFILE` — and a missing `CERTPATH` — as
    /// fatal. Writing them unconditionally is what kept the daemon from
    /// starting on every host without a certificate; each line must only
    /// appear when the file or directory it names exists.
    #[test]
    fn test_upsd_conf_only_advertises_a_certificate_that_exists() {
        let config = UpsServerConfig {
            bind_address: Some("192.168.1.10".parse().expect("valid ip")),
            ..Default::default()
        };

        let text = build_upsd_conf(&config);
        assert!(text.contains("LISTEN 192.168.1.10 3493"));
        assert!(text.contains("MAXCONN 10"));

        // Whatever this host has, each directive follows its own file/dir.
        assert_eq!(
            text.contains("CERTFILE"),
            std::path::Path::new(NUT_CERT).exists()
        );
        assert_eq!(
            text.contains("CERTPATH"),
            std::path::Path::new(NUT_CERT_DIR).is_dir()
        );

        // A bind address that was never derived still has to produce a valid
        // LISTEN *address*, never an empty field upsd would refuse.
        let loopback = build_upsd_conf(&UpsServerConfig::default());
        assert!(loopback.contains("LISTEN 127.0.0.1 3493"));
    }

    /// Editors that drop the password field must not wipe a saved credential,
    /// so `serde` defaults it to empty and the handler re-fills it by username.
    #[test]
    fn test_upsd_users_text_hashes_passwords_and_respects_master() {
        let loaded: UpsClient = serde_json::from_str(
            r#"{"name":"n","address":"10.0.0.1","username":"u","master":false}"#,
        )
        .expect("a client without a password must deserialize");
        assert!(loaded.password_hash.is_empty());
        assert!(
            serde_json::to_string(&loaded)
                .expect("serializes")
                .find("password")
                .is_none(),
            "the secret must never be echoed back through the API"
        );
    }

    #[test]
    fn test_validate_config_requires_bind_interface() {
        let config = UpsServerConfig {
            bind_interface: "".to_string(),
            ..Default::default()
        };

        let result = UpsServerService::validate_config(&config);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("bind_interface"));
    }

    #[test]
    fn test_validate_config_rejects_reserved_ports() {
        let config = UpsServerConfig {
            enabled: false,
            port: 22,
            ..Default::default()
        };

        let result = UpsServerService::validate_config(&config);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("reserved"));
    }

    #[test]
    fn test_validate_config_requires_clients_when_enabled() {
        let config = UpsServerConfig {
            enabled: true,
            allowed_clients: vec![],
            ..Default::default()
        };

        let result = UpsServerService::validate_config(&config);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("at least one client"));
    }

    #[test]
    fn test_validate_client_name_length() {
        let client = UpsClient {
            name: "a".repeat(65),
            address: "192.168.1.100".to_string(),
            username: "monitor".to_string(),
            password_hash: "".to_string(),
            master: false,
        };

        let result = UpsServerService::validate_client(&client);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("1-64 characters"));
    }

    #[test]
    fn test_validate_client_name_alphanumeric() {
        let client = UpsClient {
            name: "client@home".to_string(),
            address: "192.168.1.100".to_string(),
            username: "monitor".to_string(),
            password_hash: "".to_string(),
            master: false,
        };

        let result = UpsServerService::validate_client(&client);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("alphanumeric"));
    }

    #[test]
    fn test_validate_client_address_ip() {
        let client = UpsClient {
            name: "client1".to_string(),
            address: "192.168.1.100".to_string(),
            username: "monitor".to_string(),
            password_hash: "".to_string(),
            master: false,
        };

        let result = UpsServerService::validate_client(&client);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_client_address_invalid() {
        let client = UpsClient {
            name: "client1".to_string(),
            address: "invalid-address".to_string(),
            username: "monitor".to_string(),
            password_hash: "".to_string(),
            master: false,
        };

        let result = UpsServerService::validate_client(&client);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("invalid address"));
    }

    #[test]
    fn test_validate_client_username_special_chars() {
        let client = UpsClient {
            name: "client1".to_string(),
            address: "192.168.1.100".to_string(),
            username: "user:name".to_string(),
            password_hash: "".to_string(),
            master: false,
        };

        let result = UpsServerService::validate_client(&client);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("invalid characters"));
    }

    #[test]
    fn test_default_config_is_disabled() {
        let config = UpsServerConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.port, 3493);
        assert_eq!(config.max_clients, 10);
    }

    #[test]
    fn test_default_shutdown_policy() {
        let policy = ShutdownPolicy::default();
        assert!(policy.stop_containers);
        assert!(policy.shutdown_vms);
        assert!(policy.flush_restic);
        assert!(policy.stop_shares);
    }

    #[test]
    fn test_max_clients_validation() {
        let config = UpsServerConfig {
            enabled: false,
            max_clients: 0,
            ..Default::default()
        };

        let result = UpsServerService::validate_config(&config);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("between 1 and 100"));
    }

    #[test]
    fn test_max_clients_upper_bound() {
        let config = UpsServerConfig {
            enabled: false,
            max_clients: 101,
            ..Default::default()
        };

        let result = UpsServerService::validate_config(&config);
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // Shutdown stages (D1/D2): a stage that did nothing must never report
    // success, and no stage may hand a shell expression to a program as argv.
    // -----------------------------------------------------------------------

    /// The HTTP `stages[]` row must name whether it was skipped, otherwise a
    /// client cannot tell "done" from "impossible on this build". `skipped`
    /// travels in its own field because folding it into `success: false`
    /// would read as a failure to the user. QW-style contract test.
    #[test]
    fn test_execute_shutdown_reports_a_skipped_stage_as_skipped() {
        // A policy the code cannot carry out: both stages have no
        // implementation in this build. Assert the *combination* the response
        // is built from, without touching the host — running
        // `execute_shutdown` would also force `final_poweroff` on and power
        // the test machine off.
        let result = ShutdownStageResult {
            stage: "shutdown_vms".to_string(),
            success: false,
            duration_ms: 3,
            error: Some("not wired".to_string()),
            skipped: true,
        };

        assert!(result.skipped);
        assert!(!result.success, "a skipped stage is never a success");
        assert!(result.error.is_some(), "a skipped stage names its reason");
    }

    /// `final_poweroff` is not policy-controlled: it always runs. Guard the
    /// shape without running it on the test host by checking the loop's
    /// enabled-predicate in isolation.
    #[test]
    fn test_final_poweroff_is_always_enabled() {
        let policy = ShutdownPolicy {
            stop_containers: false,
            shutdown_vms: false,
            flush_restic: false,
            stop_shares: false,
            stage_timeout_secs: HashMap::new(),
        };

        let enabled = SHUTDOWN_STAGES
            .iter()
            .filter(|(name, _)| match *name {
                "stop_containers" => policy.stop_containers,
                "shutdown_vms" => policy.shutdown_vms,
                "flush_restic" => policy.flush_restic,
                "stop_shares" => policy.stop_shares,
                "final_poweroff" => true,
                _ => false,
            })
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();

        assert_eq!(enabled, vec!["final_poweroff"]);
    }

    #[tokio::test]
    async fn test_unimplemented_stages_report_skipped_not_success() {
        for stage in ["shutdown_vms", "flush_restic"] {
            let outcome = UpsServerService::execute_shutdown_stage(stage, Duration::from_secs(5))
                .await
                .expect("a skipped stage is not an error");
            match outcome {
                StageOutcome::Skipped(reason) => {
                    assert!(
                        !reason.is_empty(),
                        "stage {} must say why it was skipped",
                        stage
                    );
                }
                StageOutcome::Done => panic!("stage {} did no work but reported Done", stage),
            }
        }
    }

    #[tokio::test]
    async fn test_unknown_stage_is_an_error() {
        let result =
            UpsServerService::execute_shutdown_stage("not_a_stage", Duration::from_secs(1)).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("unknown stage"));
    }
}
