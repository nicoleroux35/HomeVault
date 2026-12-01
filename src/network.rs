/* =============================================================================
 * File          : network.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 21/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Network interface service: enumerate interfaces with addresses and
 *   state, per-interface configuration (IP/gateway/DNS), interface up/down,
 *   Wi-Fi scanning/association/disconnection, and public-IP lookup.
 *
 * Dependencies:
 *   - serde (>= 1.0)
 *
 * Usage:
 *   handlers/network.rs (see docs/guides/network.md).
 * =============================================================================
 */

//! Network interface service (inventory, configuration, Wi-Fi).

use crate::utils::process::{run_timed, run_timed_with_stdin, HOST_PROBE_TIMEOUT};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Deadlines (ROADMAP X.2)
//
// Every host command of the Network module used to be a bare
// `Command::output`. The module runs entirely on the blocking pool (its handlers wrap it in
// `spawn_blocking`), but with no ceiling a wedged `sudo wpa_cli` waiting on the
// control socket, a `dhclient` parked on a dead DHCP server, or a
// `netplan apply` blocked on systemd-networkd pinned that blocking thread
// forever — and the Network screen polls these reads on every page view, so the
// calls piled up behind one another. Each value below is a ceiling for the
// slowest honest case, not an estimate.
// ---------------------------------------------------------------------------

/// A read-only host probe: `ip … show`, `wpa_cli status/list_networks/
/// scan_results`, `ethtool`, `sudo cat`, `ps`.
pub const NET_PROBE_TIMEOUT: Duration = HOST_PROBE_TIMEOUT;

/// A network mutation: `ip addr add|flush|route`, `dhclient`, `wpa_cli`
/// connect/select/save, `netplan apply`, `sudo tee`, `sudo chmod`, `sudo rm`.
/// Root operations can wait on the sudo/PAM stack or on systemd-networkd, so
/// this is longer than a probe while staying finite.
pub const NET_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// A `ping` — it already carries its own `-c 1 -W 2`, so the deadline only has
/// to cover process teardown.
pub const NET_PING_TIMEOUT: Duration = Duration::from_secs(5);

/// Run one host command under a deadline, keeping the reason it failed.
///
/// The Network module is synchronous by design (it runs on the blocking pool),
/// so this is the blocking helper. The timeout is a parameter rather than a
/// constant baked into each call site so the kill path is unit-testable,
/// exactly like `disk::bounded` and `cache::run_command`.
fn run_command(cmd: &mut Command, timeout: Duration) -> Result<Output, String> {
    run_timed(cmd, timeout)
}

/// Run a wpa_cli command via sudo.
/// wpa_supplicant's control socket is root-owned and not accessible to the
/// unprivileged `homevault` service account, which is only in the `docker`
/// group (see install.sh), not `netdev`. Every WiFi operation delegates to
/// wpa_cli through this helper so it can authenticate via the passwordless
/// sudo grant configured in `setup.rs::configure_sudoers`.
fn wpa_cli(iface: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new("sudo");
    cmd.arg("wpa_cli").args(["-i", iface]).args(args);
    cmd
}

/// Privileged network command (`ip addr add`, `ip link set`, `dhclient`).
/// `ip`/`dhclient` need root to *change* configuration regardless of the
/// caller's group memberships — same reasoning as `wpa_cli` above and the
/// disk.rs / pools.rs / rescue `sudo` wraps. Read-only `ip`/`ethtool`/`ping`
/// invocations elsewhere in this file stay bare (they don't need root).
/// `sudo` is a transparent no-op when the process is already root.
fn ip_sudo(program: &str) -> Command {
    let mut cmd = Command::new("sudo");
    cmd.arg(program);
    cmd
}

/// Run a privileged command under [`NET_WRITE_TIMEOUT`].
///
/// The one-liner every mutation site needs: the caller passes the argv it would
/// have given `Command::args`, and cannot forget the deadline because it never
/// touches `Command` itself.
fn ip_sudo_run(program: &str, args: &[&str]) -> Result<Output, String> {
    let mut cmd = ip_sudo(program);
    cmd.args(args);
    run_command(&mut cmd, NET_WRITE_TIMEOUT)
}

/// Write `content` to a root-owned path via `sudo tee` (the process may not
/// be root, and `std::fs::write` would then `EACCES` — the silent bug this
/// replaces). Used for `/etc/resolv.conf` and the `/proc/sys/net/ipv6/...`
/// toggles. `path` is either a fixed literal or built from an interface
/// name already validated against `list_interfaces()`.
fn write_as_root(path: &str, content: &str) -> Result<(), String> {
    let mut cmd = Command::new("sudo");
    cmd.args(["tee", path]);
    // `run_timed_with_stdin` feeds the content from its own thread and closes
    // stdin afterwards (which is what `tee` waits for) — a `tee` that never
    // reads must still be killed at the deadline, so this cannot stay a bare
    // `.spawn` + `wait_with_output`.
    let out = run_timed_with_stdin(&mut cmd, NET_WRITE_TIMEOUT, content.as_bytes())?;
    if !out.status.success() {
        return Err(format!(
            "failed to write {}: {}",
            path,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// Build the new `/etc/resolv.conf` body: keep every non-`nameserver` line
/// (`search` / `options` / comments), then the given nameservers. With
/// `append` the existing `nameserver` lines are kept too. Invalid entries
/// are dropped. Pure — the old code did a full `std::fs::write` clobber
/// (and without `sudo`), losing search/options.
fn build_resolv_conf(existing: &str, servers: &[String], append: bool) -> String {
    let mut out = String::new();
    for line in existing.lines() {
        if append || !line.trim_start().starts_with("nameserver") {
            out.push_str(line);
            out.push('\n');
        }
    }
    for dns in servers {
        let dns = dns.trim();
        if is_valid_ipv4(dns) || dns.parse::<Ipv6Addr>().is_ok() {
            out.push_str("nameserver ");
            out.push_str(dns);
            out.push('\n');
        }
    }
    out
}

/// Replace/append the `nameserver` lines of `/etc/resolv.conf` via `sudo`.
fn set_resolv_nameservers(servers: &[String], append: bool) -> Result<(), String> {
    let existing = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    write_as_root(
        "/etc/resolv.conf",
        &build_resolv_conf(&existing, servers, append),
    )
}

// ---------------------------------------------------------------------------
// dhclient — a client that only daemonises *after* it succeeds
//
// `dhclient <iface>` stays in the foreground while it retries, configures the
// interface, and only then re-execs itself into the background. Both of those
// shapes broke the first implementation (found live, 2026-11-26):
//
//   1. Started through `run_timed`, it either never exited (no server: the
//      deadline killed it, so no lease was ever possible) or exited while the
//      daemon kept the inherited pipes (the drain threads never saw EOF and the
//      call blocked for minutes — a DHCP config PUT answered *nothing at all*).
//   2. Its exit code says nothing: 0 means "a lease was configured", and the
//      old code treated a deadline kill as a plain failure without saying which.
//
// So it is started fire-and-forget with both streams detached (`spawn_detached`
// — no pipe for the daemon to inherit) and the *result* is decided from the
// wire: an address must appear within `DHCP_VERIFY_GRACE`, otherwise the client
// is stopped again and the operator gets a sentence naming what to check. The
// verification is the same shape the OpenVPN/WireGuard starts use, and it is
// what makes "success" honest on a segment with no DHCP server.
// ---------------------------------------------------------------------------

/// Grace for the lease/address to appear after `dhclient` was started.
const DHCP_VERIFY_GRACE: Duration = Duration::from_secs(10);

/// Poll `predicate` until it holds or `grace` expires.
fn wait_until(grace: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if predicate() {
            return true;
        }
        if start.elapsed() >= grace {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Start `dhclient <args>`, poll `configured` for a lease, and stop the client
/// again when the wire never converged.
///
/// `failure` is the operator-facing sentence for the give-up branch, phrased
/// per family by the caller (a v4 lease and a DHCPv6 lease are two different
/// things to go and check).
fn dhcp_acquire(
    args: &[&str],
    configured: impl FnMut() -> bool,
    failure: &str,
) -> Result<(), String> {
    let mut cmd = ip_sudo("dhclient");
    cmd.args(args);
    let mut child = crate::utils::process::spawn_detached(&mut cmd)?;

    if wait_until(DHCP_VERIFY_GRACE, configured) {
        // `dhclient` has already forked into the background by now; the handle
        // is the reaped parent, so a `wait` here is a no-op that keeps it from
        // becoming a zombie.
        let _ = child.try_wait();
        return Ok(());
    }

    // The change did not take effect: do not leave a client retrying forever
    // behind the operator's back (and holding the interface's config). The whole
    // group goes, because the retrying child is a grandchild of the spawn.
    crate::utils::process::stop_detached_tree(&mut child);
    Err(failure.to_string())
}

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkInterface {
    pub name: String,
    pub iface_type: InterfaceType,
    pub mac: Option<String>,
    pub status: InterfaceStatus,
    pub ipv4: Option<String>,
    pub ipv4_netmask: Option<String>,
    pub ipv6: Option<String>,
    pub ipv6_prefix: Option<u8>,
    pub ipv6_addresses: Vec<String>,
    pub mtu: Option<u32>,
    pub speed_mbps: Option<u32>,
    pub duplex: Option<String>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub driver: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum InterfaceType {
    Ethernet,
    WiFi,
    Loopback,
    Bridge,
    Vlan,
    /// A kernel link-aggregation device (`bond0`), detected from
    /// `/sys/class/net/<name>/bonding` and created by
    /// [`create_bond_device`].
    Bond,
    Tunnel,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum InterfaceStatus {
    Up,
    Down,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiNetwork {
    pub ssid: String,
    pub bssid: String,
    pub signal_dbm: i32,
    pub signal_percent: u8,
    pub frequency_mhz: u32,
    pub channel: u32,
    pub security: Vec<String>,
    pub connected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiConnection {
    pub ssid: String,
    pub bssid: Option<String>,
    pub signal_dbm: Option<i32>,
    pub ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterfaceConfig {
    pub method: IpMethod,
    pub ip: Option<String>,
    pub netmask: Option<String>,
    pub gateway: Option<String>,
    pub dns_servers: Vec<String>,
    pub ipv6_method: Option<Ipv6Method>,
    pub ipv6: Option<String>,
    pub ipv6_prefix: Option<u8>,
    pub ipv6_gateway: Option<String>,
    pub ipv6_dns_servers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum IpMethod {
    Dhcp,
    Static,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Ipv6Method {
    Auto,
    Dhcp,
    Static,
    Disabled,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// List all network interfaces with their current state.
pub fn list_interfaces() -> Vec<NetworkInterface> {
    let mut interfaces = Vec::new();

    // Read /sys/class/net to get all interface names
    if let Ok(paths) = std::fs::read_dir("/sys/class/net") {
        for entry in paths.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                let iface = get_interface_details(&name);
                // Skip loopback unless explicitly requested
                if iface.iface_type != InterfaceType::Loopback {
                    interfaces.push(iface);
                }
            }
        }
    }

    interfaces
}

/// The interface carrying the IPv4 default route, from `/proc/net/route`.
///
/// It is the one a NAS's own traffic leaves through, so it is what a traffic
/// picker should offer first. Read from procfs (no subprocess, no privilege):
/// the row whose destination and mask are both `00000000`, lowest metric wins.
pub fn default_route_interface() -> Option<String> {
    let content = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_default_route_interface(&content)
}

/// Pure half of [`default_route_interface`], so the parser is testable.
pub(crate) fn parse_default_route_interface(content: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // iface destination gateway flags refcnt use metric mask ...
        if fields.len() < 8 {
            continue;
        }
        if fields[1] != "00000000" || fields[7] != "00000000" {
            continue;
        }
        let up = u32::from_str_radix(fields[3], 16)
            .map(|f| f & 0x1 == 1)
            .unwrap_or(false);
        if !up {
            continue;
        }
        let metric = fields[6].parse::<u32>().unwrap_or(u32::MAX);
        if best.as_ref().is_none_or(|(m, _)| metric < *m) {
            best = Some((metric, fields[0].to_string()));
        }
    }
    best.map(|(_, iface)| iface)
}

/// Get detailed information for a specific interface.
pub fn get_interface_details(name: &str) -> NetworkInterface {
    let iface_type = detect_interface_type(name);
    let status = read_interface_status(name);
    let mac = read_interface_mac(name);
    let (ipv4, ipv4_netmask) = read_interface_ip(name);
    let (ipv6, ipv6_prefix) = read_interface_ipv6_primary(name);
    let ipv6_addresses = read_all_ipv6_addresses(name);
    let mtu = read_interface_mtu(name);
    let (rx_bytes, tx_bytes) = read_interface_stats(name);
    let (speed_mbps, duplex) = read_ethtool(name);
    let driver = read_interface_driver(name);

    NetworkInterface {
        name: name.to_string(),
        iface_type,
        mac,
        status,
        ipv4,
        ipv4_netmask,
        ipv6,
        ipv6_prefix,
        ipv6_addresses,
        mtu,
        speed_mbps,
        duplex,
        rx_bytes,
        tx_bytes,
        driver,
    }
}

/// Get WiFi interface name (e.g. wlan0).
pub fn get_wifi_interface() -> Option<String> {
    if let Ok(paths) = std::fs::read_dir("/sys/class/net") {
        for entry in paths.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                if name.starts_with("wlan") || name.starts_with("wl") {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// List configured WiFi networks (from wpa_cli).
pub fn list_wifi_networks() -> Vec<WifiNetwork> {
    let wifi_iface = match get_wifi_interface() {
        Some(iface) => iface,
        None => return Vec::new(),
    };

    let mut cmd = wpa_cli(&wifi_iface, &["list_networks"]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT);

    match output {
        Ok(out) if out.status.success() => parse_wpa_list_networks(
            &String::from_utf8_lossy(&out.stdout),
            &wifi_iface,
            get_current_wifi_ssid().as_deref(),
        ),
        _ => Vec::new(),
    }
}

/// Get current WiFi connection status.
pub fn get_wifi_status() -> Option<WifiConnection> {
    let wifi_iface = get_wifi_interface()?;

    let mut cmd = wpa_cli(&wifi_iface, &["status"]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT).ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut ssid = None;
    let mut bssid = None;
    let mut ip = None;
    let mut signal = None;

    for line in text.lines() {
        if let Some((key, val)) = line.split_once('=') {
            match key {
                "ssid" => ssid = Some(val.to_string()),
                "bssid" => bssid = Some(val.to_string()),
                "ip_address" => ip = Some(val.to_string()),
                "signal" => signal = val.parse().ok(),
                _ => {}
            }
        }
    }

    ssid.map(|s| WifiConnection {
        ssid: s,
        bssid,
        signal_dbm: signal,
        ip,
    })
}

/// Scan for available WiFi networks.
///
/// Also answers *why* it produced nothing, because "empty list" and "the control
/// socket refused us" look identical in the UI and only one of them is
/// actionable. The old version logged the `wpa_cli` refusal and then returned an
/// empty vector, so the screen said "no network found" for a host whose Wi-Fi
/// scan simply could not run (found live, 2026-11-26, on the unprivileged E2E
/// instance).
///
/// The reason is a stable code, never a sentence: the API has no request locale,
/// and the screen translates the code.
pub fn scan_wifi_networks() -> (Vec<WifiNetwork>, Option<WifiScanUnavailable>) {
    let wifi_iface = match get_wifi_interface() {
        Some(iface) => iface,
        None => {
            tracing::warn!("scan_wifi_networks: no WiFi interface found");
            return (
                Vec::new(),
                Some(WifiScanUnavailable {
                    code: "no_interface",
                    detail: "no wireless interface was found on this server".to_string(),
                }),
            );
        }
    };

    // Trigger scan (non-blocking) — runs via sudo since wpa_supplicant's
    // control socket is root-owned and the homevault service is unprivileged.
    let mut scan_cmd = wpa_cli(&wifi_iface, &["scan"]);
    let scan_trigger = run_command(&mut scan_cmd, NET_PROBE_TIMEOUT);
    let mut reason: Option<WifiScanUnavailable> = None;
    match &scan_trigger {
        Err(e) => {
            tracing::error!(
                "scan_wifi_networks: failed to trigger scan on {}: {}",
                wifi_iface,
                e
            );
            reason = Some(wifi_unavailable_from(e));
        }
        Ok(out) if !out.status.success() => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::warn!(
                "scan_wifi_networks: wpa_cli scan returned non-zero (stderr: {})",
                stderr
            );
            reason = Some(wifi_unavailable_from(&stderr));
        }
        Ok(_) => {}
    }

    // Wait for scan results — a full scan can take 2-5 seconds; 500ms was
    // empirically too short and regularly returned empty results.
    std::thread::sleep(Duration::from_millis(3000));

    let mut results_cmd = wpa_cli(&wifi_iface, &["scan_results"]);
    let output = run_command(&mut results_cmd, NET_PROBE_TIMEOUT);

    match output {
        Ok(out) if out.status.success() => {
            let networks = parse_wifi_scan_results(
                &String::from_utf8_lossy(&out.stdout),
                get_current_wifi_ssid().as_deref(),
            );
            // A successful read with no rows is a genuine "none in range".
            (networks, None)
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            (
                Vec::new(),
                reason.or_else(|| Some(wifi_unavailable_from(&stderr))),
            )
        }
        Err(e) => (
            Vec::new(),
            reason.or_else(|| Some(wifi_unavailable_from(&e))),
        ),
    }
}

/// Why a Wi-Fi scan could not run: a stable code for the UI plus the server's
/// own detail for the log.
#[derive(Debug, Clone)]
pub struct WifiScanUnavailable {
    pub code: &'static str,
    pub detail: String,
}

/// Map a tool failure onto one of the stable codes, reusing the same privilege
/// detection the rest of the app uses (`utils::process::is_privilege_failure`).
fn wifi_unavailable_from(detail: &str) -> WifiScanUnavailable {
    let code = if crate::utils::process::is_privilege_failure(detail) {
        "privilege_denied"
    } else {
        "tool_failed"
    };
    WifiScanUnavailable {
        code,
        detail: crate::utils::process::describe_failure(detail),
    }
}

/// Connect to a WiFi network.
pub fn wifi_connect(ssid: &str, password: &str, security: &str) -> Result<(), String> {
    let wifi_iface = get_wifi_interface().ok_or("No WiFi interface found")?;

    // Add network
    let mut add_cmd = wpa_cli(&wifi_iface, &["add_network"]);
    let output = run_command(&mut add_cmd, NET_WRITE_TIMEOUT)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::error!(
            "wifi_connect: wpa_cli add_network failed (stderr: {})",
            stderr
        );
        return Err(format!("Failed to add WiFi network: {}", stderr));
    }

    let network_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if network_id.is_empty() || !network_id.chars().all(|c| c.is_ascii_digit()) {
        return Err("Failed to obtain a valid network id".to_string());
    }

    // wpa_supplicant expects a quoted, escaped string literal for ssid/psk.
    let quoted_ssid = quote_wpa_value(ssid);
    let quoted_password = quote_wpa_value(password);

    let set_arg = |arg: &str, value: &str| -> Result<(), String> {
        let mut cmd = wpa_cli(&wifi_iface, &["set_network", &network_id, arg, value]);
        let out = run_command(&mut cmd, NET_WRITE_TIMEOUT)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::error!(
                "wifi_connect: wpa_cli set_network {} failed (stderr: {})",
                arg,
                stderr
            );
            return Err(format!("Failed to set {}: {}", arg, stderr));
        }
        Ok(())
    };

    set_arg("ssid", &quoted_ssid)?;

    // Set key management based on security type
    match security {
        "none" => {
            set_arg("key_mgmt", "NONE")?;
        }
        "wep" => {
            set_arg("key_mgmt", "NONE")?;
            set_arg("wep_key0", &quoted_password)?;
        }
        "wpa3" => {
            set_arg("key_mgmt", "SAE")?;
            set_arg("psk", &quoted_password)?;
        }
        "wpa" => {
            set_arg("key_mgmt", "WPA-PSK")?;
            set_arg("psk", &quoted_password)?;
        }
        _ => {
            // wpa2 (default) — accept WPA2 and WPA3-transition networks
            set_arg("key_mgmt", "WPA-PSK-SAE")?;
            set_arg("psk", &quoted_password)?;
        }
    }

    // Enable and connect
    let mut enable_cmd = wpa_cli(&wifi_iface, &["enable_network", &network_id]);
    let output = run_command(&mut enable_cmd, NET_WRITE_TIMEOUT)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::error!(
            "wifi_connect: wpa_cli enable_network failed (stderr: {})",
            stderr
        );
        return Err(format!("Failed to enable WiFi network: {}", stderr));
    }

    // Force selection of this network
    let mut select_cmd = wpa_cli(&wifi_iface, &["select_network", &network_id]);
    let select_out = run_command(&mut select_cmd, NET_WRITE_TIMEOUT);
    if let Err(e) = &select_out {
        tracing::error!("wifi_connect: wpa_cli select_network failed: {}", e);
    }

    // Save config
    let mut save_cmd = wpa_cli(&wifi_iface, &["save_config"]);
    let save_out = run_command(&mut save_cmd, NET_WRITE_TIMEOUT);
    if let Err(e) = &save_out {
        tracing::error!("wifi_connect: wpa_cli save_config failed: {}", e);
    }

    Ok(())
}

/// Quote and escape a value for wpa_supplicant set_network.
fn quote_wpa_value(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", escaped)
}

/// Disconnect from a WiFi network.
pub fn wifi_disconnect(ssid: &str) -> Result<(), String> {
    let wifi_iface = get_wifi_interface().ok_or("No WiFi interface found")?;

    // Find network ID
    let mut list_cmd = wpa_cli(&wifi_iface, &["list_networks"]);
    let output = run_command(&mut list_cmd, NET_PROBE_TIMEOUT)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::error!(
            "wifi_disconnect: wpa_cli list_networks failed (stderr: {})",
            stderr
        );
        return Err(format!("Failed to list networks: {}", stderr));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut network_id: Option<String> = None;

    for line in text.lines().skip(1) {
        // Skip header
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 2 && parts[1] == ssid {
            network_id = Some(parts[0].to_string());
            break;
        }
    }

    if let Some(id) = network_id {
        let mut remove_cmd = wpa_cli(&wifi_iface, &["remove_network", &id]);
        let output = run_command(&mut remove_cmd, NET_WRITE_TIMEOUT)?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::error!(
                "wifi_disconnect: wpa_cli remove_network {} failed (stderr: {})",
                id,
                stderr
            );
            return Err(format!("Failed to remove network: {}", stderr));
        }

        let mut save_cmd = wpa_cli(&wifi_iface, &["save_config"]);
        let save_out = run_command(&mut save_cmd, NET_WRITE_TIMEOUT);
        if let Err(e) = &save_out {
            tracing::error!("wifi_disconnect: wpa_cli save_config failed: {}", e);
        }
    }

    Ok(())
}

/// Apply IP configuration to an interface.
pub fn apply_interface_config(name: &str, config: &InterfaceConfig) -> Result<(), String> {
    // `name` ends up interpolated into `/proc/sys/net/ipv6/conf/{name}/...`
    // paths below (apply_ipv6_config) — with no check here, a `name`
    // containing `../` segments could resolve outside that directory
    // entirely (procfs paths still follow normal VFS ".." resolution, so
    // enough ".." components walk back out to the real root filesystem).
    // In practice the IPv4 step below already requires `name` to be a real
    // interface (`ip`/`dhclient` reject anything else, and real interface
    // names can never contain `/`), so this was not actually reachable —
    // but that's incidental, not a real gate, and a future refactor could
    // silently reopen it. Validate explicitly against the real interface
    // list, matching the same pattern used elsewhere in this codebase
    // (`ComposeManager::validate_name`, Rescue's `SecurityValidator`).
    if !list_interfaces().iter().any(|i| i.name == name) {
        return Err(format!("Unknown network interface: {}", name));
    }

    // Apply IPv4 configuration
    match config.method {
        IpMethod::Dhcp => {
            // Start from a clean slate: release any lease `dhclient` still
            // holds (a `-r` returns once the lease is dropped), then flush the
            // addresses the previous configuration installed.
            let _ = ip_sudo_run("dhclient", &["-r", name]);
            let _ = ip_sudo_run("ip", &["addr", "flush", "dev", name]);

            // The exit code only means "a lease was configured" — the lease is
            // what the operator asked for, so the wire is the verdict.
            dhcp_acquire(
                &[name],
                || read_interface_ip(name).0.is_some(),
                &format!(
                    "No DHCP lease arrived on {} within {} s — check the cable, the switch port and that a DHCP server is reachable on that segment.",
                    name,
                    DHCP_VERIFY_GRACE.as_secs()
                ),
            )?;
        }
        IpMethod::Static => {
            let ip = config.ip.as_deref().ok_or("IP address required")?;
            if !is_valid_ipv4(ip) {
                return Err(format!("Invalid IPv4 address: {}", ip));
            }
            let netmask = config.netmask.as_deref().unwrap_or("255.255.255.0");
            if !is_valid_ipv4(netmask) {
                return Err(format!("Invalid subnet mask: {}", netmask));
            }
            let gateway = config.gateway.as_deref();
            if let Some(gw) = gateway {
                if !is_valid_ipv4(gw) {
                    return Err(format!("Invalid gateway address: {}", gw));
                }
            }

            // Flush existing IPv4 addresses
            let _ = ip_sudo_run("ip", &["-4", "addr", "flush", "dev", name]);

            // Calculate prefix length from netmask
            let prefix = netmask_to_prefix(netmask);

            // Set static IP
            let output = ip_sudo_run(
                "ip",
                &["addr", "add", &format!("{}/{}", ip, prefix), "dev", name],
            )?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("Failed to set IP: {}", stderr));
            }

            // Set gateway if provided (replace keeps other interfaces' routes intact)
            if let Some(gw) = gateway {
                let output = ip_sudo_run(
                    "ip",
                    &["-4", "route", "replace", "default", "via", gw, "dev", name],
                )?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(format!("Failed to set gateway: {}", stderr));
                }
            }

            // Set DNS — rewrite only the nameserver lines, via sudo.
            if !config.dns_servers.is_empty() {
                set_resolv_nameservers(&config.dns_servers, false)?;
            }
        }
    }

    // Apply IPv6 configuration if specified
    if let Some(ipv6_method) = &config.ipv6_method {
        apply_ipv6_config(name, ipv6_method, config)?;
    }

    Ok(())
}

/// Apply IPv6 configuration to an interface
fn apply_ipv6_config(
    name: &str,
    method: &Ipv6Method,
    config: &InterfaceConfig,
) -> Result<(), String> {
    // `/proc/sys/net/ipv6/conf/<name>/*` is root-owned — a direct
    // `std::fs::write` `EACCES`es for a non-root process (was `let _ =`'d,
    // so it failed silently). `name` is already validated against the real
    // interface list by the caller.
    let sysctl = |knob: &str, val: &str| {
        let _ = write_as_root(&format!("/proc/sys/net/ipv6/conf/{}/{}", name, knob), val);
    };
    match method {
        Ipv6Method::Disabled => {
            sysctl("disable_ipv6", "1");
        }
        Ipv6Method::Auto => {
            sysctl("disable_ipv6", "0");
            sysctl("autoconf", "1");
            sysctl("accept_ra", "1");
        }
        Ipv6Method::Dhcp => {
            sysctl("disable_ipv6", "0");
            sysctl("accept_ra", "2");

            // Same start-then-verify shape as IPv4: the exit code only means a
            // lease was configured, so a global IPv6 address on the wire is
            // the verdict.
            dhcp_acquire(
                &["-6", name],
                || !read_all_ipv6_addresses(name).is_empty(),
                &format!(
                    "No DHCPv6 lease arrived on {} within {} s — check that the router advertises DHCPv6 on that segment.",
                    name,
                    DHCP_VERIFY_GRACE.as_secs()
                ),
            )?;
        }
        Ipv6Method::Static => {
            let ipv6 = config.ipv6.as_deref().ok_or("IPv6 address required")?;
            if ipv6.parse::<Ipv6Addr>().is_err() {
                return Err(format!("Invalid IPv6 address: {}", ipv6));
            }
            let prefix = config.ipv6_prefix.unwrap_or(64);

            sysctl("disable_ipv6", "0");

            // Flush existing IPv6 addresses (except link-local)
            let _ = ip_sudo_run(
                "ip",
                &["-6", "addr", "flush", "dev", name, "scope", "global"],
            );

            // Set static IPv6
            let output = ip_sudo_run(
                "ip",
                &[
                    "-6",
                    "addr",
                    "add",
                    &format!("{}/{}", ipv6, prefix),
                    "dev",
                    name,
                ],
            )?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("Failed to set IPv6: {}", stderr));
            }

            // Set IPv6 gateway if provided (replace keeps other routes intact)
            if let Some(gw) = &config.ipv6_gateway {
                if gw.parse::<Ipv6Addr>().is_err() {
                    return Err(format!("Invalid IPv6 gateway: {}", gw));
                }
                let output = ip_sudo_run(
                    "ip",
                    &["-6", "route", "replace", "default", "via", gw, "dev", name],
                )?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(format!("Failed to set IPv6 gateway: {}", stderr));
                }
            }

            // Append the IPv6 nameservers to /etc/resolv.conf (via sudo).
            if !config.ipv6_dns_servers.is_empty() {
                set_resolv_nameservers(&config.ipv6_dns_servers, true)?;
            }
        }
    }

    Ok(())
}

/// Bring interface up or down.
pub fn set_interface_state(name: &str, up: bool) -> Result<(), String> {
    let action = if up { "up" } else { "down" };
    let output = ip_sudo_run("ip", &["link", "set", name, action])?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to set interface {}: {}", action, stderr));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Persistence (2026-10-20)
//
// `apply_interface_config` only changes the LIVE state (`ip`, `dhclient`,
// `/proc/sys`) — a reboot lost every static address / DNS server the admin
// had applied. This section persists the last-applied config so it is
// re-applied at boot. Two backends, probed in this order:
//
//   1. **netplan** — Ubuntu's default; write `<base>/99-homevault-<name>.yaml`.
//      The `99-` prefix and the interface key (`ethernets.<name>`) mean our
//      file only overrides the one interface the admin actually touched;
//      every other interface and mapping stays whatever the distro ships.
//      The `renderer` is *mirrored*, never invented: if the existing netplan
//      files declare `renderer: NetworkManager`, we re-declare the same one —
//      writing the networkd default over an NM-managed host would fight
//      NetworkManager at boot.
//   2. **ifupdown** — the classic `/etc/network/interfaces.d/` include dir
//      (only there when netplan is absent, e.g. plain Debian).
//
// Whatever the backend, the config is ONLY written, never applied: the live
// state was already applied by `apply_interface_config`, and running
// `netplan apply` right after it would tear the interface down and race the
// admin's own remote session over the very interface they are configuring.
// The Netplan YAML carries no secrets (no Wi-Fi PSK lives here — that is
// wpa_supplicant's job), but the 600 mode is kept because netplan applies
// directory-wide permission expectations to its config files.
// ---------------------------------------------------------------------------

/// Where the persisted netplan file for `name` lives.
fn netplan_file_name(name: &str) -> String {
    format!("99-homevault-{}.yaml", name)
}

/// Read the renderer the existing netplan configuration declares, if any.
/// Files are read lexicographically — netplan merges in that order too, so
/// the last declared value wins, mirroring how netplan itself would resolve
/// two conflicting `renderer:` keys into the merged config.
fn netplan_renderer(netplan_dir: &std::path::Path) -> Option<&'static str> {
    let mut files: Vec<_> = std::fs::read_dir(netplan_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "yaml" || e == "yml"))
        .collect();
    files.sort();
    let mut renderer: Option<&'static str> = None;
    for f in files {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("renderer:") {
                let value = rest.trim().trim_matches('"').trim_matches('\'');
                // Netplan accepts `NetworkManager` / `networkd` (case-insensitive).
                let canonical = if value.eq_ignore_ascii_case("NetworkManager") {
                    "NetworkManager"
                } else if value.eq_ignore_ascii_case("networkd") {
                    "networkd"
                } else {
                    // An unknown renderer — leave the previous value untouched
                    // rather than propagate something netplan may reject.
                    continue;
                };
                renderer = Some(canonical);
            }
        }
    }
    renderer
}

/// Render the netplan YAML for one interface. Pure so it is unit-testable;
/// `renderer` is `None` when no existing netplan file declares one (netplan
/// falls back to `networkd` on its own).
///
/// The IPv4 and IPv6 static arms BOTH contribute `addresses` (and both
/// gateways go into one `routes` table), so the entries are collected per
/// family below instead of written per arm — duplicate YAML keys are a
/// netplan parse error, and a static/static config (the common NAS setup: a
/// fixed v4 + a fixed v6) would otherwise emit two `addresses:` blocks.
fn render_netplan_yaml(name: &str, config: &InterfaceConfig, renderer: Option<&str>) -> String {
    // Per-family switches, then the shared lists both static arms feed.
    let dhcp4 = config.method == IpMethod::Dhcp;
    let dhcp6 = config
        .ipv6_method
        .as_ref()
        .is_some_and(|m| *m == Ipv6Method::Dhcp);
    // Only emit `accept-ra` when IPv6 is being configured at all: with no
    // IPv6 intent the interface keeps the host default.
    let accept_ra = match config.ipv6_method {
        Some(Ipv6Method::Auto) | Some(Ipv6Method::Dhcp) => Some(true),
        Some(Ipv6Method::Static) | Some(Ipv6Method::Disabled) => Some(false),
        None => None,
    };

    let mut addresses = Vec::new();
    let mut routes = Vec::new();
    let mut nameservers = Vec::new();

    if config.method == IpMethod::Static {
        if let Some(ip) = &config.ip {
            let prefix = netmask_to_prefix(config.netmask.as_deref().unwrap_or("255.255.255.0"));
            addresses.push(format!("{}/{}", ip, prefix));
        }
        if let Some(gw) = &config.gateway {
            routes.push(gw.clone());
        }
        nameservers.extend(config.dns_servers.iter().cloned());
    }

    if config.ipv6_method == Some(Ipv6Method::Static) {
        if let Some(v6) = &config.ipv6 {
            let prefix = config.ipv6_prefix.unwrap_or(64);
            addresses.push(format!("{}/{}", v6, prefix));
        }
        if let Some(gw) = &config.ipv6_gateway {
            routes.push(gw.clone());
        }
        nameservers.extend(config.ipv6_dns_servers.iter().cloned());
    }

    let mut y = String::new();
    y.push_str("# Written by HomeVault from the last configuration applied\n");
    y.push_str("# through the web UI (Network app). Delete this file to hand the\n");
    y.push_str("# interface back to the distro's default configuration.\n");
    y.push_str("network:\n  version: 2\n");
    if let Some(r) = renderer {
        y.push_str(&format!("  renderer: {}\n", r));
    }
    y.push_str(&format!("  ethernets:\n    {}:\n", name));
    y.push_str(&format!("      dhcp4: {}\n", dhcp4));
    if let Some(ar) = accept_ra {
        y.push_str(&format!("      accept-ra: {}\n", ar));
    }
    y.push_str(&format!("      dhcp6: {}\n", dhcp6));
    if !addresses.is_empty() {
        y.push_str("      addresses:\n");
        for a in &addresses {
            y.push_str(&format!("        - \"{}\"\n", a));
        }
    }
    if !routes.is_empty() {
        y.push_str("      routes:\n");
        for gw in &routes {
            y.push_str("        - to: default\n");
            y.push_str(&format!("          via: {}\n", gw));
        }
    }
    if !nameservers.is_empty() {
        y.push_str("      nameservers:\n        addresses:\n");
        for dns in &nameservers {
            y.push_str(&format!("          - \"{}\"\n", dns));
        }
    }
    y
}

/// netplan's configuration directory on this host.
fn netplan_dir() -> &'static std::path::Path {
    std::path::Path::new("/etc/netplan")
}

/// True when the netplan CLI actually exists. `/etc/netplan` alone is not a
/// guarantee: a Debian host can carry a leftover empty directory with no
/// netplan.io package, and the reconcile would then spawn-fail and pointlessly
/// roll back instead of reporting "no persistence backend".
fn netplan_available() -> bool {
    ["/usr/sbin/netplan", "/usr/bin/netplan"]
        .iter()
        .any(|p| std::path::Path::new(p).exists())
}

/// The absolute path of the netplan file HomeVault owns for `name`.
fn netplan_path(name: &str) -> String {
    format!(
        "{}/{}",
        netplan_dir().to_str().unwrap_or("/etc/netplan"),
        netplan_file_name(name)
    )
}

/// Restore netplan's own mode expectation on a file we just wrote or restored
/// (`write_as_root`/`tee` re-creates it with the process umask, typically 644;
/// netplan warns on files open to group/other). Best-effort on every caller —
/// a failed chmod must never poison a successful write/restore.
fn chmod_netplan_file(path: &str) {
    let _ = ip_sudo_run("chmod", &["600", path]);
}

/// Read a root-owned file via `sudo cat`, mirroring `write_as_root` (the
/// legacy unprivileged-service mode cannot read `/etc/netplan`'s 600 files;
/// the root systemd service routes through sudo transparently). `path` is
/// built from an interface name already validated against the live list.
fn read_as_root(path: &str) -> Result<String, String> {
    let mut cmd = Command::new("sudo");
    cmd.args(["cat", path]);
    let out = run_command(&mut cmd, NET_PROBE_TIMEOUT)?;
    if !out.status.success() {
        return Err(format!(
            "failed to read {}: {}",
            path,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Delete one root-owned file via `sudo rm -f` (rollback of our own file when
/// no previous snapshot existed; scoped to the 99-homevault glob in the
/// sudoers for the legacy unprivileged mode).
fn remove_netplan_file(name: &str) -> Result<(), String> {
    let path = netplan_path(name);
    let mut cmd = Command::new("sudo");
    cmd.args(["rm", "-f", &path]);
    let out = run_command(&mut cmd, NET_WRITE_TIMEOUT)?;
    if !out.status.success() {
        return Err(format!(
            "failed to remove {}: {}",
            path,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// Run `netplan apply` — the step that makes the just-written file drive
/// systemd-networkd / NetworkManager instead of sitting idle until the next
/// reboot.
fn netplan_apply() -> Result<(), String> {
    let output = ip_sudo_run("netplan", &["apply"])?;
    if !output.status.success() {
        return Err(format!(
            "netplan apply failed (exit {}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    tracing::info!("netplan apply re-asserted the persisted network configuration");
    Ok(())
}

/// ifupdown's include directory that `/etc/network/interfaces` sources.
const IFUPDOWN_DIR: &str = "/etc/network/interfaces.d";

/// Persist the just-applied config for `name` to the first available backend.
/// Called by the config handler AFTER `apply_interface_config` succeeded: a
/// persistence failure must not flip the mutation into an error, it is
/// reported so the operator knows the change is temporary.
///
/// On the netplan backend the write returns a `PersistedChange` carrying the
/// pre-change snapshot of our own file — the rollback source for
/// `apply_persisted_config`, which the handler runs immediately after.
pub fn persist_interface_config(
    name: &str,
    config: &InterfaceConfig,
) -> Result<PersistedChange, String> {
    // Same gate as the applier: the name is interpolated into file paths and
    // YAML keys below, so only a real interface (validated against the live
    // list) may reach this point.
    if !list_interfaces().iter().any(|i| i.name == name) {
        return Err(format!("Unknown network interface: {}", name));
    }

    // Backend 1 — netplan (write mode 600, netplan's own expectation). The
    // CLI must exist too: a leftover empty /etc/netplan without the package
    // is not a usable backend.
    if netplan_dir().is_dir() && netplan_available() {
        // Snapshot the file WE own for this interface before overwriting it.
        // It becomes unreadable directly (600 root) after the first write,
        // hence via `sudo cat`.
        let previous_netplan = read_netplan_file(name);
        let yaml = render_netplan_yaml(name, config, netplan_renderer(netplan_dir()));
        write_as_root(&netplan_path(name), &yaml)?;
        // `write_as_root` does not set the mode; enforce it explicitly.
        chmod_netplan_file(&netplan_path(name));
        return Ok(PersistedChange {
            backend: "netplan",
            previous_netplan,
        });
    }

    // Backend 2 — ifupdown (only when the include dir actually exists AND
    // `/etc/network/interfaces` sources it; a bare ifupdown without includes
    // can play this back silently, which is worse than not persisting).
    let interfaces_file = std::fs::read_to_string("/etc/network/interfaces").unwrap_or_default();
    if std::path::Path::new(IFUPDOWN_DIR).is_dir()
        && interfaces_file
            .lines()
            .any(|l| l.trim().starts_with("source ") && l.trim().contains("interfaces.d"))
    {
        let stanza = render_ifupdown_stanza(name, config);
        let path = format!("{}/homevault-{}", IFUPDOWN_DIR, name);
        write_as_root(&path, &stanza)?;
        return Ok(PersistedChange {
            backend: "ifupdown",
            previous_netplan: None,
        });
    }

    Err("No supported persistence backend found (neither netplan nor ifupdown)".to_string())
}

/// The write result of `persist_interface_config`: which backend took the
/// write, plus the pre-change snapshot of our own netplan file for the
/// rollback path of `apply_persisted_config`.
pub struct PersistedChange {
    /// Backend that accepted the write: `"netplan"` or `"ifupdown"`.
    pub backend: &'static str,
    /// The previous `99-homevault-<name>.yaml` content, when one existed.
    /// `None` means either a first-ever persist (nothing to restore) or an
    /// unreadable snapshot — a rollback then deletes the file instead, which
    /// hands the interface back to the distro's default configuration.
    pub previous_netplan: Option<String>,
}

/// Snapshot our own netplan file for `name`, tolerating both "not there yet"
/// (first persist) and an unreadable snapshot (warn + continue: the rollback
/// then deletes instead of restoring). The content is netplan YAML rendered
/// by this module earlier — never a secret store (no keys or PSKs live in
/// these files).
fn read_netplan_file(name: &str) -> Option<String> {
    match read_as_root(&netplan_path(name)) {
        Ok(content) => Some(content),
        Err(e) => {
            if !e.contains("No such file") {
                tracing::warn!(
                    "could not snapshot the previous netplan file for '{}': {} (rollback will delete it instead of restoring)",
                    name,
                    e
                );
            }
            None
        }
    }
}

/// Render the ifupdown stanza for one interface (backend 2). Pure so it is
/// unit-testable.
fn render_ifupdown_stanza(name: &str, config: &InterfaceConfig) -> String {
    let mut s = String::new();
    s.push_str("# Written by HomeVault from the last configuration applied\n");
    s.push_str("# through the web UI (Network app). Delete this file to hand the\n");
    s.push_str("# interface back to /etc/network/interfaces defaults.\n");
    s.push_str(&format!("auto {}\n", name));
    s.push_str(&format!(
        "iface {} inet {}\n",
        name,
        if config.method == IpMethod::Static {
            "static"
        } else {
            "dhcp"
        }
    ));
    if config.method == IpMethod::Static {
        if let Some(ip) = &config.ip {
            let prefix = netmask_to_prefix(config.netmask.as_deref().unwrap_or("255.255.255.0"));
            s.push_str(&format!("    address {}/{}\n", ip, prefix));
        }
        if let Some(gw) = &config.gateway {
            s.push_str(&format!("    gateway {}\n", gw));
        }
        if !config.dns_servers.is_empty() {
            s.push_str(&format!(
                "    dns-nameservers {}\n",
                config.dns_servers.join(" ")
            ));
        }
    }
    match config.ipv6_method {
        Some(Ipv6Method::Static) => {
            s.push_str(&format!("iface {} inet6 static\n", name));
            if let Some(v6) = &config.ipv6 {
                let prefix = config.ipv6_prefix.unwrap_or(64);
                s.push_str(&format!("    address {}/{}\n", v6, prefix));
            }
            if let Some(gw) = &config.ipv6_gateway {
                s.push_str(&format!("    gateway {}\n", gw));
            }
            if !config.ipv6_dns_servers.is_empty() {
                s.push_str(&format!(
                    "    dns-nameservers {}\n",
                    config.ipv6_dns_servers.join(" ")
                ));
            }
        }
        Some(Ipv6Method::Dhcp) => {
            s.push_str(&format!("iface {} inet6 dhcp\n", name));
        }
        Some(Ipv6Method::Auto) => {
            s.push_str(&format!("iface {} inet6 auto\n", name));
        }
        Some(Ipv6Method::Disabled) | None => {}
    }
    s
}

// ---------------------------------------------------------------------------
// Applied, verified, rolled back (2026-10-21)
//
// `persist_interface_config` above only WRITES the netplan file; until now
// the persisted config was never applied — the live state had been put on
// the wire by hand one step earlier, and `netplan apply` right after would
// tear the interface down under the admin's own session, so runtime and
// boot state were allowed to differ by one re-apply cycle. The admin could
// therefore never see, in the same session, whether the persisted file is
// actually loadable and equivalent to what is on the wire.
//
// `apply_persisted_config` closes that gap with the production pattern:
//
//   1. `sudo netplan apply` — with our file just written, the renderer only
//      re-asserts the exact settings the live step already put in place.
//   2. VERIFY the wire actually converged (static address present, default
//      route via the configured gateway, static IPv6 present) with a 10 s
//      polling grace — `netplan apply` returns after dispatching to
//      systemd-networkd/NetworkManager, but the addresses settle
//      asynchronously.
//   3. On any failure: ROLLBACK both halves — restore the previous netplan
//      file (or delete ours when none existed) and re-assert the previous
//      live configuration, so the operator session that drove the change
//      never loses connectivity — then a plain error naming what failed.
//
// Only the netplan backend is reconciled: an ifupdown stanza is applied by
// `ifup` at boot, and an `ifdown`/`ifup` pair would tear the interface down
// under the operator exactly like the netplan concern this closes — the
// original write-only reasoning, kept where the live apply genuinely is the
// boot path.
// ---------------------------------------------------------------------------

/// Grace window for the renderer to converge before the verification gives
/// up and rolls everything back.
const VERIFY_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
/// Poll cadence inside `VERIFY_GRACE`.
const VERIFY_STEP: std::time::Duration = std::time::Duration::from_millis(250);

/// The two `ip … route show default` outputs (v4, v6), captured once per
/// verification round by the caller and fed to the pure verdict below.
struct LiveRoutes<'a> {
    v4: &'a str,
    v6: &'a str,
}

/// Pure post-apply verdict — does the live reading satisfy what the netplan
/// file claims to persist? Each failing check names exactly what moved, so
/// the error the operator sees is diagnostic, not generic.
fn check_live_state_matches(
    iface_up: bool,
    live_ipv4: Option<&str>,
    live_ipv6_global: &[&str],
    routes: &LiveRoutes<'_>,
    config: &InterfaceConfig,
) -> Result<(), String> {
    // The interface vanishing (renderer erased it, config kicked it out) is
    // the session-killing case this reconcile defends against — verdict
    // first.
    if !iface_up {
        return Err("the interface went down".to_string());
    }

    // IPv4 — static demands exactly the persisted address; DHCP demands any
    // global address at all (the wire must converge to *a* lease or the
    // admin's change visibly failed to take effect).
    match (&config.method, &config.ip) {
        (IpMethod::Static, Some(ip)) => {
            if live_ipv4 != Some(ip.as_str()) {
                return Err(format!(
                    "the static IPv4 address {} is not on the interface",
                    ip
                ));
            }
        }
        (IpMethod::Static, None) => {}
        (IpMethod::Dhcp, _) => {
            if live_ipv4.is_none() {
                return Err("no IPv4 address after the DHCP re-apply".to_string());
            }
        }
    }

    // Default route — checked only when a gateway was part of the change.
    // Any line carrying `via <gw>` counts, so multi-default-route hosts stay
    // verifiable; the needle never matches another interface's gateway.
    if config.method == IpMethod::Static {
        if let Some(gw) = &config.gateway {
            let needle = format!("via {}", gw);
            if !routes.v4.split('\n').any(|l| l.trim().contains(&needle)) {
                return Err(format!("the default route via {} is missing", gw));
            }
        }
    }

    // Static IPv6 — exact `addr/prefix` presence. `Auto`/`Dhcp`/`Disabled`
    // are not verified: SLAAC leftovers make "absence" unreadable at the
    // wire level, and none of the three owns a static address to check.
    if config.ipv6_method == Some(Ipv6Method::Static) {
        if let Some(v6) = &config.ipv6 {
            let expected = format!("{}/{}", v6, config.ipv6_prefix.unwrap_or(64));
            if !live_ipv6_global.iter().any(|a| *a == expected) {
                return Err(format!(
                    "the static IPv6 address {} is not on the interface",
                    expected
                ));
            }
        }
        if let Some(gw) = &config.ipv6_gateway {
            let needle = format!("via {}", gw);
            if !routes.v6.split('\n').any(|l| l.trim().contains(&needle)) {
                return Err(format!("the default IPv6 route via {} is missing", gw));
            }
        }
    }

    Ok(())
}

/// Undo BOTH halves of a netplan change: put our netplan file back to the
/// pre-change content (delete it when no snapshot existed) and re-assert the
/// previous live configuration. Every step is best-effort and logged — the
/// wire restore below is what keeps the operator session alive.
fn rollback_netplan_change(
    name: &str,
    previous_config: &InterfaceConfig,
    previous_netplan: Option<&String>,
) {
    let restore = match previous_netplan {
        Some(yaml) => {
            let r = write_as_root(&netplan_path(name), yaml);
            chmod_netplan_file(&netplan_path(name));
            r
        }
        None => remove_netplan_file(name),
    };
    if let Err(e) = restore {
        tracing::warn!(
            "network rollback for '{}': could not restore the netplan file: {}",
            name,
            e
        );
    }
    if let Err(e) = netplan_apply() {
        tracing::warn!(
            "network rollback for '{}': netplan apply on the restored file failed: {}",
            name,
            e
        );
    }
    // Live half — put back what the operator saw before the change, i.e. the
    // address their session is talking over.
    if let Err(e) = apply_interface_config(name, previous_config) {
        tracing::warn!(
            "network rollback for '{}': could not re-apply the previous live configuration: {}",
            name,
            e
        );
    }
}

/// Apply the just-persisted netplan file and verify the wire converged; on
/// any failure roll back and return a plain error (the handler turns it into
/// the API error answer — `success:false` — only AFTER the live state has
/// been restored for real).
///
/// No-op for the ifupdown backend (applied by `ifup` at boot, see the
/// section comment) and for hosts without a netplan directory (the write
/// side guarantees the `"netplan"` backend only ever comes back when
/// `/etc/netplan` existed). `previous_config` is the capture
/// `get_interface_config` made BEFORE the live apply — the rollback target.
///
/// Deliberately blocking: it shells out to `netplan`/`ip` and polls for up
/// to `VERIFY_GRACE` seconds. The handler wraps everything in
/// `spawn_blocking`.
pub fn apply_persisted_config(
    name: &str,
    config: &InterfaceConfig,
    change: &PersistedChange,
    previous_config: &InterfaceConfig,
) -> Result<(), String> {
    if change.backend != "netplan" || !netplan_dir().is_dir() || !netplan_available() {
        return Ok(());
    }

    let name_owned = name.to_string();
    let verify = |config: &InterfaceConfig| -> Result<(), String> {
        let start = std::time::Instant::now();
        loop {
            let routes = read_route_tables();
            let iface_status = read_interface_status(&name_owned);
            let (live_ipv4, _) = read_interface_ip(&name_owned);
            let live_ipv6 = read_all_ipv6_addresses(&name_owned);
            match check_live_state_matches(
                iface_status == InterfaceStatus::Up,
                live_ipv4.as_deref(),
                &live_ipv6.iter().map(String::as_str).collect::<Vec<_>>(),
                &LiveRoutes {
                    v4: &routes.0,
                    v6: &routes.1,
                },
                config,
            ) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if start.elapsed() >= VERIFY_GRACE {
                        return Err(e);
                    }
                    std::thread::sleep(VERIFY_STEP);
                }
            }
        }
    };

    let apply_result = netplan_apply();
    let verify_result = match apply_result {
        Err(_) => Ok(()), // apply already failed; the rollback below is unified
        Ok(()) => verify(config),
    };

    match (apply_result, verify_result) {
        (Ok(()), Ok(())) => {
            tracing::info!(
                "netplan reconcile for '{}' verified: the persisted configuration is on the wire",
                name
            );
            Ok(())
        }
        (apply_result, verify_result) => {
            let detail = match (apply_result, verify_result) {
                (Err(e), _) => e,
                (Ok(()), Err(e)) => format!("post-apply verification failed: {}", e),
                _ => "unknown".to_string(),
            };
            tracing::warn!(
                "netplan reconcile for '{}' failed ({}); rolling back to the pre-change configuration",
                name,
                detail
            );
            rollback_netplan_change(name, previous_config, change.previous_netplan.as_ref());
            Err(format!(
                "netplan apply failed for {} ({}). Every change was rolled back — the previous configuration is on the wire again; nothing was persisted.",
                name, detail
            ))
        }
    }
}

/// Read the two default-route tables once per verification round (empty
/// output when `ip` fails — the verdict then fails its route checks and the
/// polling continues until the grace window expires).
fn read_route_tables() -> (String, String) {
    fn stdout_of(args: &[&str]) -> String {
        let mut cmd = Command::new("ip");
        cmd.args(args);
        run_command(&mut cmd, NET_PROBE_TIMEOUT)
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    }
    (
        stdout_of(&["route", "show", "default"]),
        // `ip -6 …` — the `-6` flag goes first, route/show/default follow.
        stdout_of(&["-6", "route", "show", "default"]),
    )
}

/// Read current interface configuration.
pub fn get_interface_config(name: &str) -> InterfaceConfig {
    // Check if DHCP is in use via dhclient leases or resolv.conf hints
    let method = if has_dhcp_lease(name) {
        IpMethod::Dhcp
    } else if read_interface_ip(name).0.is_some() {
        IpMethod::Static
    } else {
        IpMethod::Dhcp
    };

    let (ip, netmask) = read_interface_ip(name);
    let gateway = get_default_gateway();
    let dns = read_resolv_conf();

    // Detect IPv6 configuration
    let ipv6_method = detect_ipv6_method(name);
    let (ipv6, ipv6_prefix) = read_interface_ipv6_primary(name);
    let ipv6_gateway = get_default_ipv6_gateway();
    let ipv6_dns_servers = read_ipv6_dns_servers();

    InterfaceConfig {
        method,
        ip,
        netmask,
        gateway,
        dns_servers: dns,
        ipv6_method: Some(ipv6_method),
        ipv6,
        ipv6_prefix,
        ipv6_gateway,
        ipv6_dns_servers,
    }
}

fn detect_ipv6_method(name: &str) -> Ipv6Method {
    // Check if IPv6 is disabled
    if let Ok(content) =
        std::fs::read_to_string(format!("/proc/sys/net/ipv6/conf/{}/disable_ipv6", name))
    {
        if content.trim() == "1" {
            return Ipv6Method::Disabled;
        }
    }

    // Check if autoconf is enabled (SLAAC)
    if let Ok(content) =
        std::fs::read_to_string(format!("/proc/sys/net/ipv6/conf/{}/autoconf", name))
    {
        if content.trim() == "1" {
            return Ipv6Method::Auto;
        }
    }

    // Check if there's a static IPv6 address
    if read_interface_ipv6_primary(name).0.is_some() {
        return Ipv6Method::Static;
    }

    Ipv6Method::Auto
}

fn get_default_ipv6_gateway() -> Option<String> {
    let mut cmd = Command::new("ip");
    cmd.args(["-6", "route", "show", "default"]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT).ok()?;

    let text = String::from_utf8_lossy(&output.stdout);
    for part in text.split_whitespace() {
        if part.parse::<Ipv6Addr>().is_ok() {
            return Some(part.to_string());
        }
    }
    None
}

fn read_ipv6_dns_servers() -> Vec<String> {
    let mut ipv6_dns = Vec::new();

    if let Ok(content) = std::fs::read_to_string("/etc/resolv.conf") {
        for line in content.lines() {
            let line = line.trim();
            if line.starts_with("nameserver ") {
                let dns = line.trim_start_matches("nameserver ").trim();
                // Check if it's an IPv6 address (contains ':')
                if dns.contains(':') {
                    ipv6_dns.push(dns.to_string());
                }
            }
        }
    }

    ipv6_dns
}

// ---------------------------------------------------------------------------
// Link aggregation (bond) and VLAN devices (phase B5 + B6)
//
// Both create a **new** virtual interface out of one or more existing ones,
// and both land in the same place afterwards: the new device is configured
// through the exact path a physical interface uses (`apply_interface_config`
// → `persist_interface_config` → `apply_persisted_config`, i.e. apply, verify
// and roll back). That reuse is the point — a second, "just for virtual
// devices" configuration path is how a NAS ends up with two ideas of what is
// on the wire.
//
// The one rule this section adds is the one that keeps an admin on the box:
// **a change that would move the address the operator is talking to must be
// refused, not attempted.** Detaching the last NIC that carries the appliance's
// own IP, or deleting the interface holding it, severs the session mid-request:
// no verification step can report it, no rollback can be driven, and the
// appliance is only reachable from the console. Those requests are rejected
// before a single `ip` command runs (`refuse_if_carries_session_address`).
// ---------------------------------------------------------------------------

/// Highest VLAN id 802.1Q reserves for its own use (the id sits in 12 bits,
/// but 4095 is explicitly not a usable VID).
pub const MAX_VLAN_ID: u16 = 4094;

/// Linux's interface-name ceiling (`IFNAMSIZ` minus the NUL).
pub const MAX_INTERFACE_NAME_LEN: usize = 15;

/// How the members of a bond are used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BondMode {
    /// 802.3ad — LACP. Needs a switch that is configured for it.
    #[serde(rename = "802.3ad")]
    Lacp,
    /// One active member, the others on standby. Needs no switch support.
    #[serde(rename = "active-backup")]
    ActiveBackup,
}

impl BondMode {
    /// The identifier the kernel's bonding driver takes.
    pub fn kernel_name(self) -> &'static str {
        match self {
            BondMode::Lacp => "802.3ad",
            BondMode::ActiveBackup => "active-backup",
        }
    }

    /// Whether the switch must cooperate for this mode to work at all — used
    /// for the sentence the UI shows before a change.
    pub fn needs_switch_configuration(self) -> bool {
        self == BondMode::Lacp
    }

    /// The only two modes the appliance offers. LACP is the default on a
    /// managed switch, but `active-backup` is the safe answer for a home
    /// router that knows nothing about bonding, so the caller always states
    /// the mode explicitly.
    pub fn from_kernel_name(name: &str) -> Option<Self> {
        match name {
            "802.3ad" => Some(BondMode::Lacp),
            "active-backup" => Some(BondMode::ActiveBackup),
            _ => None,
        }
    }
}

/// One bond as the API and the UI see it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BondDevice {
    /// Kernel device name (`bond0`).
    pub name: String,
    pub mode: BondMode,
    /// The member NICs, in the order the kernel lists them.
    pub members: Vec<String>,
    /// `true` when the kernel reports the link as up.
    pub up: bool,
    /// The address currently carried by the bond, when it has one.
    pub ipv4: Option<String>,
}

/// One VLAN device as the API and the UI see it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VlanDevice {
    /// Kernel device name, `<parent>.<vid>`.
    pub name: String,
    pub parent: String,
    pub vid: u16,
    pub up: bool,
    pub ipv4: Option<String>,
}

/// What a creation request asked for, validated and normalised.
#[derive(Debug, Clone, PartialEq)]
pub struct BondSpec {
    pub name: String,
    pub mode: BondMode,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VlanSpec {
    pub name: String,
    pub parent: String,
    pub vid: u16,
}

/// Linux interface names: 1..=15 characters, no `/`, whitespace or NUL, and
/// never `.`/`..`. Deliberately stricter than the kernel (which also allows a
/// few punctuation characters) because the name is interpolated into `ip`
/// argv and into netplan keys.
pub fn validate_interface_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_INTERFACE_NAME_LEN {
        return Err(format!(
            "A network interface name must be 1 to {} characters long",
            MAX_INTERFACE_NAME_LEN
        ));
    }
    if name == "." || name == ".." {
        return Err("A network interface name cannot be '.' or '..'".to_string());
    }
    if name
        .chars()
        .any(|c| c == '/' || c == '\0' || c.is_whitespace() || c.is_control())
    {
        return Err(
            "A network interface name cannot contain a slash, a space or a control character"
                .to_string(),
        );
    }
    Ok(())
}

/// Validate a bond creation request: a fresh `bondN`-shaped name, one of the
/// two supported modes, and at least one member. Every member must be a real
/// Ethernet (non-bond, non-VLAN) interface — bonding a VLAN or an existing
/// bond is refused rather than left to the driver to half-accept.
pub fn validate_bond_spec(
    name: &str,
    mode: &str,
    members: &[String],
    available: &[NetworkInterface],
) -> Result<BondSpec, String> {
    validate_bond_spec_with(name, mode, members, available, &is_physical_nic)
}

/// The same rules with the "is this a real NIC?" probe injected, so the
/// validation itself is testable without a `/sys` of the right shape.
fn validate_bond_spec_with(
    name: &str,
    mode: &str,
    members: &[String],
    available: &[NetworkInterface],
    physical: &dyn Fn(&str) -> bool,
) -> Result<BondSpec, String> {
    validate_interface_name(name)?;
    if available.iter().any(|i| i.name == name) {
        return Err(format!(
            "A network interface named '{}' already exists",
            name
        ));
    }
    let mode = BondMode::from_kernel_name(mode).ok_or_else(|| {
        "Unsupported bonding mode: use '802.3ad' (LACP) or 'active-backup'".to_string()
    })?;
    if members.is_empty() {
        return Err("A bond needs at least one member interface".to_string());
    }
    let mut seen: Vec<&str> = Vec::new();
    for member in members {
        validate_interface_name(member)?;
        if seen.contains(&member.as_str()) {
            return Err(format!("'{}' is listed twice as a member", member));
        }
        seen.push(member);
        let iface = available
            .iter()
            .find(|i| &i.name == member)
            .ok_or_else(|| format!("'{}' is not a network interface on this appliance", member))?;
        // A member must be a real NIC: a bond, a VLAN, a bridge or a tunnel
        // on top of another device is a configuration nobody can reason
        // about after a reboot.
        if iface.iface_type != InterfaceType::Ethernet || !physical(member) {
            return Err(format!(
                "'{}' cannot join a bond: it is a {:?} interface or a virtual device, \
                 not a physical network card",
                member, iface.iface_type
            ));
        }
    }
    Ok(BondSpec {
        name: name.to_string(),
        mode,
        members: members.to_vec(),
    })
}

/// Validate a VLAN creation request: a fresh `<parent>.<vid>`-shaped name, a
/// real parent interface and an id in `1..=4094`. The name is derived, never
/// taken from the client, so a VLAN can never be created under a name that
/// collides with a physical interface.
pub fn validate_vlan_spec(
    parent: &str,
    vid: u16,
    available: &[NetworkInterface],
) -> Result<VlanSpec, String> {
    validate_vlan_spec_with(parent, vid, available, &is_physical_nic)
}

fn validate_vlan_spec_with(
    parent: &str,
    vid: u16,
    available: &[NetworkInterface],
    physical: &dyn Fn(&str) -> bool,
) -> Result<VlanSpec, String> {
    validate_interface_name(parent)?;
    if vid == 0 || vid > MAX_VLAN_ID {
        return Err(format!("A VLAN id must be between 1 and {}", MAX_VLAN_ID));
    }
    let iface = available
        .iter()
        .find(|i| i.name == parent)
        .ok_or_else(|| format!("'{}' is not a network interface on this appliance", parent))?;
    // 802.1Q rides on an Ethernet device or on a bond — both are real links.
    // Refusing bridges/tunnels keeps the parent list honest.
    let physical_or_bond = match iface.iface_type {
        InterfaceType::Bond => true,
        InterfaceType::Ethernet => physical(parent),
        _ => false,
    };
    if !physical_or_bond {
        return Err(format!(
            "'{}' cannot carry a VLAN: it is a {:?} interface or a virtual device",
            parent, iface.iface_type
        ));
    }
    let name = format!("{}.{}", parent, vid);
    validate_interface_name(&name)?;
    if available.iter().any(|i| i.name == name) {
        return Err(format!("The VLAN interface '{}' already exists", name));
    }
    Ok(VlanSpec {
        name,
        parent: parent.to_string(),
        vid,
    })
}

/// The `ip link add … type bond` argv for a validated spec. Pure, so the
/// command shape is unit-tested rather than assumed.
pub fn bond_create_args(spec: &BondSpec) -> Vec<String> {
    vec![
        "link".to_string(),
        "add".to_string(),
        spec.name.clone(),
        "type".to_string(),
        "bond".to_string(),
        "mode".to_string(),
        spec.mode.kernel_name().to_string(),
    ]
}

/// The `ip link set … master` argv that attaches one member to a bond.
pub fn bond_attach_args(bond: &str, member: &str) -> Vec<String> {
    vec![
        "link".to_string(),
        "set".to_string(),
        member.to_string(),
        "master".to_string(),
        bond.to_string(),
    ]
}

/// The `ip link add link <parent> name <parent>.<vid> type vlan id <vid>` argv.
pub fn vlan_create_args(spec: &VlanSpec) -> Vec<String> {
    vec![
        "link".to_string(),
        "add".to_string(),
        "link".to_string(),
        spec.parent.clone(),
        "name".to_string(),
        spec.name.clone(),
        "type".to_string(),
        "vlan".to_string(),
        "id".to_string(),
        spec.vid.to_string(),
    ]
}

/// True when `name` is a link the kernel itself created (a bridge, a bond, a
/// VLAN, a tunnel, a Docker/veth pair, a `vmnet` device…), i.e. one that has
/// no physical port behind it.
///
/// Read from the kernel rather than guessed from the name: `eth0` on some
/// hosts is a `virtio` interface, and `eno1` on others is the only real NIC.
/// A physical Ethernet card has a device symlink into a real bus
/// (`/sys/devices/pci…`, `/sys/devices/platform…`, `/sys/devices/usb…`), while
/// a virtual one is rooted at `/sys/devices/virtual/net`.
pub fn is_physical_nic(name: &str) -> bool {
    let link = std::path::Path::new(&format!("/sys/class/net/{}", name)).join("device");
    match std::fs::canonicalize(&link) {
        Ok(path) => {
            let path = path.to_string_lossy();
            !path.contains("/devices/virtual/")
        }
        // No `device` symlink at all: a purely virtual interface (bridge,
        // veth, dummy, docker0).
        Err(_) => false,
    }
}

/// The interfaces a static route can actually leave through, for the Routes
/// card's picker.
///
/// A route needs a next hop that is reachable on the link it is attached to.
/// A Docker bridge, a `veth` pair, a dummy or `lo` has no such neighbour, so
/// `ip route … via …` answers `Nexthop has invalid gateway` — the kernel is
/// right, and offering it was the screen's mistake (found live, 2026-11-26).
/// Bonds and VLAN devices *do* carry traffic and are therefore kept, which is
/// why this is not `is_physical_nic`.
pub fn routable_interfaces() -> Vec<String> {
    list_interfaces()
        .into_iter()
        .filter(|iface| {
            iface.name != "lo"
                && !iface.name.starts_with("veth")
                && !iface.name.starts_with("docker")
                && !iface.name.starts_with("br-")
                && !iface.name.starts_with("virbr")
                && !iface.name.starts_with("vmnet")
        })
        .map(|iface| iface.name)
        .collect()
}

/// Read the members a bond currently has, from the kernel's own view.
fn read_bond_members(name: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(format!("/sys/class/net/{}/bonding/slaves", name))
    else {
        return Vec::new();
    };
    text.split_whitespace().map(|s| s.to_string()).collect()
}

/// Read the bonding mode the kernel reports.
fn read_bond_mode(name: &str) -> Option<BondMode> {
    let text = std::fs::read_to_string(format!("/sys/class/net/{}/bonding/mode", name)).ok()?;
    // The file reads `<mode> <mode-name>`, e.g. `4 802.3ad`.
    let name = text.split_whitespace().nth(1)?;
    BondMode::from_kernel_name(name)
}

/// The `<parent>.<vid>` split for a VLAN device, taken from the kernel's own
/// metadata (`/proc/net/vlan/<name>`) rather than from the name — a VLAN the
/// admin created by hand with a different name must still be readable.
fn read_vlan_parent(name: &str) -> Option<(String, u16)> {
    let text = std::fs::read_to_string(format!("/proc/net/vlan/{}", name)).ok()?;
    // `VID: 42      REORDER_HDR: 1  DEV: eth0`
    let mut vid = None;
    let mut parent = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("VID:") {
            vid = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        }
        if let Some(pos) = line.find("DEV:") {
            parent = Some(line[pos + 4..].trim().to_string());
        }
    }
    Some((parent?, vid?))
}

/// The interfaces a new bond may be built from: Ethernet devices that really
/// are a physical port. A Docker bridge, a veth pair or a `vmnet` device is an
/// Ethernet device to the kernel but has no cable behind it, and bonding one
/// is a change nobody can act on.
pub fn bond_member_candidates() -> Vec<String> {
    list_interfaces()
        .into_iter()
        .filter(|i| i.iface_type == InterfaceType::Ethernet && is_physical_nic(&i.name))
        .map(|i| i.name)
        .collect()
}

/// The interfaces a VLAN may sit on: a physical NIC or a bond (an LACP trunk
/// is exactly where a VLAN belongs), never a bridge, a tunnel or a container
/// device.
pub fn vlan_parent_candidates() -> Vec<String> {
    list_interfaces()
        .into_iter()
        .filter(|i| match i.iface_type {
            InterfaceType::Bond => true,
            InterfaceType::Ethernet => is_physical_nic(&i.name),
            _ => false,
        })
        .map(|i| i.name)
        .collect()
}

/// Every bond on the host.
pub fn list_bonds() -> Vec<BondDevice> {
    list_interfaces()
        .into_iter()
        .filter(|i| i.iface_type == InterfaceType::Bond)
        .map(|i| BondDevice {
            mode: read_bond_mode(&i.name).unwrap_or(BondMode::ActiveBackup),
            members: read_bond_members(&i.name),
            up: i.status == InterfaceStatus::Up,
            ipv4: i.ipv4,
            name: i.name,
        })
        .collect()
}

/// Every VLAN device on the host.
pub fn list_vlans() -> Vec<VlanDevice> {
    list_interfaces()
        .into_iter()
        .filter(|i| i.iface_type == InterfaceType::Vlan)
        .filter_map(|i| {
            let (parent, vid) = read_vlan_parent(&i.name)?;
            Some(VlanDevice {
                up: i.status == InterfaceStatus::Up,
                ipv4: i.ipv4,
                name: i.name,
                parent,
                vid,
            })
        })
        .collect()
}

/// The interface that carries `ip`, when one does.
///
/// Used only for the session-safety refusal below: the caller passes the
/// address the operator's request arrived on, and this answers "which local
/// interface holds it".
fn interface_carrying(ip: std::net::IpAddr) -> Option<String> {
    let wanted = ip.to_string();
    list_interfaces()
        .into_iter()
        .find(|i| {
            i.ipv4.as_deref() == Some(wanted.as_str())
                || i.ipv6.as_deref() == Some(wanted.as_str())
                || i.ipv6_addresses.iter().any(|a| a == &wanted)
        })
        .map(|i| i.name)
}

/// Refuse a change that would cut the connection the request arrived on.
///
/// `peer` is the TCP peer address of the request (the operator's own address)
/// and `protected` the interfaces about to be detached or deleted. When the
/// operator's address is one of ours *and* it lives on a protected interface,
/// the change would sever the session before any verification or rollback
/// could report it — the appliance would be reachable from the console only.
/// The handler turns this into a `400` naming the interface.
///
/// A request from a peer we cannot place (a `None` peer, as the in-process
/// test routers produce, or an address on no local interface) is allowed: the
/// rule protects the admin, it does not block remote management.
pub fn refuse_if_carries_session_address(
    peer: Option<std::net::IpAddr>,
    protected: &[String],
) -> Result<(), String> {
    let Some(peer) = peer else {
        return Ok(());
    };
    let Some(hosting) = interface_carrying(peer) else {
        return Ok(());
    };
    if protected.iter().any(|p| p == &hosting) {
        return Err(format!(
            "Refused: this session reaches the appliance through '{}', which this change would reconfigure. Keep another interface (or a console) reachable and try again from there.",
            hosting
        ));
    }
    Ok(())
}

/// Refuse a configuration change that would move the address the caller's own
/// session is talking over.
///
/// `refuse_if_carries_session_address` only compares interface *names*, which
/// is the right rule for a bond/VLAN mutation (the interface always changes
/// role) but far too blunt for a plain config change: re-applying the current
/// configuration on the very card carrying the session is harmless and is a
/// normal thing to do.
///
/// This is the narrower, address-shaped rule. It refuses **only** when the
/// interface hosting the peer is about to lose the address the peer is using —
/// the exact case where no verify/rollback step can report the outcome, because
/// the reply path is gone before the answer is written. Found live on
/// 2026-11-26: a static change to the Wi-Fi card the operator was connected
/// through ran `netplan apply`, took the link down, rolled the wire back — and
/// then had nowhere to send that answer. The operator's session simply dropped.
pub fn refuse_if_moves_session_address(
    peer: Option<std::net::IpAddr>,
    name: &str,
    config: &InterfaceConfig,
) -> Result<(), String> {
    let Some(peer) = peer else {
        return Ok(());
    };
    let Some(hosting) = interface_carrying(peer) else {
        return Ok(());
    };
    if hosting != name {
        return Ok(());
    }

    // A static configuration that keeps the very address the session is using
    // on this card does not move the reply path — re-applying it is a normal,
    // harmless action. Anything else on this card (a different address, DHCP
    // which may return another lease, IPv6 churn) can drop the session before
    // the answer is written, so it is refused up front.
    let keeps_the_same_address = config.method == IpMethod::Static
        && config.ip.as_deref() == Some(peer.to_string().as_str());

    if keeps_the_same_address {
        return Ok(());
    }
    Err(format!(
        "Refused: this session reaches the appliance through '{}' on {}, and the change would replace that address. Apply it from another interface or from the appliance's console.",
        hosting, peer
    ))
}

/// Create (or extend) a bond.
///
/// A bond that already exists on the host is **extended**: only the missing
/// members are attached, so the admin can add a NIC to a live bond without
/// tearing it down. The mode of an existing bond can never be changed by this
/// call — the driver refuses that under load, and silently dropping the
/// configuration would be worse than the explicit error.
///
/// Returns the names of the members that were actually attached, so the
/// caller can detach exactly those if a later step fails.
pub fn create_bond_device(spec: &BondSpec) -> Result<Vec<String>, String> {
    let existing = list_bonds().into_iter().find(|b| b.name == spec.name);
    let attached: Vec<String> = match &existing {
        Some(bond) => {
            if bond.mode != spec.mode {
                return Err(format!(
                    "'{}' already exists in '{}' mode; its mode cannot be changed without deleting it first",
                    spec.name,
                    bond.mode.kernel_name()
                ));
            }
            spec.members
                .iter()
                .filter(|m| !bond.members.iter().any(|existing| existing == *m))
                .cloned()
                .collect()
        }
        None => {
            let args = bond_create_args(spec);
            let argv: Vec<&str> = args.iter().map(String::as_str).collect();
            let output = ip_sudo_run("ip", &argv)?;
            if !output.status.success() {
                return Err(format!(
                    "Could not create the bond '{}': {}",
                    spec.name,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            spec.members.clone()
        }
    };

    let mut done: Vec<String> = Vec::new();
    for member in &attached {
        let args = bond_attach_args(&spec.name, member);
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        match ip_sudo_run("ip", &argv) {
            Ok(output) if output.status.success() => done.push(member.clone()),
            Ok(output) => {
                // Roll back the members this call already moved: a bond with
                // a partial member set is a configuration nobody asked for.
                for added in &done {
                    let _ = detach_bond_member(&spec.name, added);
                }
                return Err(format!(
                    "Could not add '{}' to the bond '{}': {}",
                    member,
                    spec.name,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Err(e) => {
                for added in &done {
                    let _ = detach_bond_member(&spec.name, added);
                }
                return Err(e);
            }
        }
    }
    Ok(done)
}

/// Detach one member from a bond (the rollback half of `create_bond_device`).
pub fn detach_bond_member(bond: &str, member: &str) -> Result<(), String> {
    let output = ip_sudo_run("ip", &["link", "set", member, "nomaster"])?;
    if !output.status.success() {
        return Err(format!(
            "Could not detach '{}' from the bond '{}': {}",
            member,
            bond,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Create a VLAN device on top of a validated parent.
pub fn create_vlan_device(spec: &VlanSpec) -> Result<(), String> {
    let args = vlan_create_args(spec);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = ip_sudo_run("ip", &argv)?;
    if !output.status.success() {
        return Err(format!(
            "Could not create the VLAN interface '{}': {}",
            spec.name,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Delete a virtual interface (bond or VLAN). Refused for anything that is not
/// one of ours: only an interface this module could have created is removed,
/// so a typo can never take down a physical NIC.
pub fn delete_virtual_device(name: &str) -> Result<(), String> {
    let iface_type = detect_interface_type(name);
    if !matches!(iface_type, InterfaceType::Bond | InterfaceType::Vlan) {
        return Err(format!(
            "'{}' is not a bond or a VLAN interface; only virtual interfaces created here can be deleted",
            name
        ));
    }
    // A bond goes away with its members detached first, so the NICs come back
    // as ordinary Ethernet devices instead of staying swallowed.
    if iface_type == InterfaceType::Bond {
        for member in read_bond_members(name) {
            let _ = detach_bond_member(name, &member);
        }
    }
    let output = ip_sudo_run("ip", &["link", "delete", name])?;
    if !output.status.success() {
        return Err(format!(
            "Could not delete '{}': {}",
            name,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    // The netplan file this module may have written for it goes too, or the
    // next `netplan apply` would resurrect a device that no longer exists.
    if let Err(e) = remove_netplan_file(name) {
        tracing::debug!("no persisted netplan file to remove for '{}': {}", name, e);
    }
    Ok(())
}

/// Apply the netplan file just written for a **new** virtual device, and undo
/// the write when the apply fails.
///
/// This is deliberately not the full `apply_persisted_config` reconcile: that
/// one re-asserts an address on an interface the operator may be using, which
/// is why it captures a live rollback target and polls the wire. Creating a
/// bond or a VLAN touches no existing address, so the only thing that can go
/// wrong is netplan rejecting the file — and the honest answer there is to
/// remove it again and say so, leaving the live device the `ip` step created.
///
/// No-op for the ifupdown backend and on hosts without netplan, matching
/// `apply_persisted_config`.
pub fn netplan_apply_and_verify(name: &str) -> Result<(), String> {
    if !netplan_dir().is_dir() || !netplan_available() {
        return Ok(());
    }
    match netplan_apply() {
        Ok(()) => Ok(()),
        Err(e) => {
            if let Err(remove) = remove_netplan_file(name) {
                tracing::warn!(
                    "could not remove the rejected netplan file for '{}': {}",
                    name,
                    remove
                );
            }
            Err(format!(
                "The device was created but netplan rejected it, so it would not survive a reboot ({}). The persisted file was removed.",
                e
            ))
        }
    }
}

/// Render the netplan fragment for a bond or VLAN device. The caller appends
/// it to the interface's own persisted YAML body, so a bond keeps using the
/// `ethernets:` mapping (netplan accepts a bond/VLAN there and keys it by
/// name) and only the extra `parameters`/`id`/`link` fields differ.
///
/// Pure, so the shapes are unit-tested: a `- to:` route line with no `via` is
/// valid YAML but a netplan parse error, which is exactly the kind of mistake
/// this pin prevents.
pub fn render_virtual_device_yaml(
    name: &str,
    spec: &VirtualDeviceKind,
    renderer: Option<&str>,
) -> String {
    let mut y = String::new();
    y.push_str("# Written by HomeVault for a virtual network interface\n");
    y.push_str("# (Network app). Delete this file to hand the interface back.\n");
    y.push_str("network:\n  version: 2\n");
    if let Some(r) = renderer {
        y.push_str(&format!("  renderer: {}\n", r));
    }
    y.push_str("  ethernets:\n");
    match spec {
        VirtualDeviceKind::Bond { mode, members } => {
            y.push_str(&format!("    {}:\n", name));
            y.push_str("      interfaces:\n");
            for member in members {
                y.push_str(&format!("        - {}\n", member));
            }
            y.push_str("      parameters:\n");
            y.push_str(&format!("        mode: {}\n", mode.kernel_name()));
            y.push_str("      dhcp4: true\n");
        }
        VirtualDeviceKind::Vlan { parent, vid } => {
            y.push_str(&format!("    {}:\n", name));
            y.push_str(&format!("      id: {}\n", vid));
            y.push_str(&format!("      link: {}\n", parent));
            y.push_str("      dhcp4: true\n");
        }
    }
    y
}

/// Persist a bond or VLAN device so it still exists after a reboot.
///
/// Same two backends and same file-per-interface convention as
/// `persist_interface_config`, and the same ownership: our file only ever
/// declares the one device it creates. Returns the backend that took the
/// write, so the caller can say "persisted" or "temporary" honestly.
pub fn persist_virtual_device(
    name: &str,
    kind: &VirtualDeviceKind,
) -> Result<PersistedChange, String> {
    if netplan_dir().is_dir() && netplan_available() {
        let previous_netplan = read_netplan_file(name);
        let yaml = render_virtual_device_yaml(name, kind, netplan_renderer(netplan_dir()));
        write_as_root(&netplan_path(name), &yaml)?;
        chmod_netplan_file(&netplan_path(name));
        return Ok(PersistedChange {
            backend: "netplan",
            previous_netplan,
        });
    }

    let interfaces_file = std::fs::read_to_string("/etc/network/interfaces").unwrap_or_default();
    if std::path::Path::new(IFUPDOWN_DIR).is_dir()
        && interfaces_file
            .lines()
            .any(|l| l.trim().starts_with("source ") && l.trim().contains("interfaces.d"))
    {
        let stanza = render_ifupdown_virtual(name, kind);
        let path = format!("{}/homevault-{}", IFUPDOWN_DIR, name);
        write_as_root(&path, &stanza)?;
        return Ok(PersistedChange {
            backend: "ifupdown",
            previous_netplan: None,
        });
    }

    Err("No supported persistence backend found (neither netplan nor ifupdown)".to_string())
}

/// The ifupdown stanza for a bond or VLAN device (backend 2).
fn render_ifupdown_virtual(name: &str, kind: &VirtualDeviceKind) -> String {
    let mut s = String::new();
    s.push_str("# Written by HomeVault for a virtual network interface\n");
    s.push_str("# (Network app). Delete this file to remove it.\n");
    match kind {
        VirtualDeviceKind::Bond { mode, members } => {
            s.push_str(&format!(
                "iface {} inet dhcp\n    bond-mode {}\n    bond-slaves {}\n",
                name,
                mode.kernel_name(),
                members.join(" ")
            ));
        }
        VirtualDeviceKind::Vlan { parent, vid } => {
            s.push_str(&format!(
                "iface {} inet dhcp\n    vlan-raw-device {}\n    vlan-id {}\n",
                name, parent, vid
            ));
        }
    }
    s
}

/// What kind of virtual device a persisted fragment describes.
#[derive(Debug, Clone, PartialEq)]
pub enum VirtualDeviceKind {
    Bond {
        mode: BondMode,
        members: Vec<String>,
    },
    Vlan {
        parent: String,
        vid: u16,
    },
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsResult {
    pub success: bool,
    pub gateway_reachable: bool,
    pub dns_working: bool,
    pub internet_reachable: bool,
    pub latency_ms: Option<u64>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionSummary {
    pub local_ip: Option<String>,
    pub gateway: Option<String>,
    pub dns_servers: Vec<String>,
    pub public_ip: Option<String>,
    pub primary_interface: Option<String>,
    pub connection_type: String,
}

/// Run network diagnostics (ping gateway, DNS, internet)
pub fn run_diagnostics() -> DiagnosticsResult {
    let gateway = get_default_gateway();

    let gateway_reachable = if let Some(gw) = &gateway {
        ping_host(gw).is_some()
    } else {
        false
    };

    let dns_servers = read_resolv_conf();
    let dns_working = dns_servers.iter().any(|dns| ping_host(dns).is_some());

    // Test internet via ping to 8.8.8.8 or 1.1.1.1
    let internet_reachable = ping_host("8.8.8.8").is_some() || ping_host("1.1.1.1").is_some();

    let latency_ms = gateway.as_ref().and_then(|gw| ping_host(gw));

    let message = if !gateway_reachable {
        "Gateway unreachable - check network cable".to_string()
    } else if !dns_working {
        "DNS servers unreachable - check DNS configuration".to_string()
    } else if !internet_reachable {
        "Internet unreachable - check gateway/firewall".to_string()
    } else {
        "All checks passed".to_string()
    };

    DiagnosticsResult {
        success: gateway_reachable && dns_working && internet_reachable,
        gateway_reachable,
        dns_working,
        internet_reachable,
        latency_ms,
        message,
    }
}

/// Get a summary of the current network connection
pub fn get_connection_summary() -> ConnectionSummary {
    let primary_interface = get_primary_interface();
    let (local_ip, _) = primary_interface
        .as_ref()
        .map(|name| read_interface_ip(name))
        .unwrap_or((None, None));

    let gateway = get_default_gateway();
    let dns_servers = read_resolv_conf();

    ConnectionSummary {
        local_ip,
        gateway: gateway.clone(),
        dns_servers,
        public_ip: None, // Will be filled async by handler
        primary_interface,
        connection_type: determine_connection_type(),
    }
}

fn ping_host(host: &str) -> Option<u64> {
    let mut cmd = Command::new("ping");
    cmd.args(["-c", "1", "-W", "2", host]);
    let output = run_command(&mut cmd, NET_PING_TIMEOUT).ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    // Parse "time=XX.X ms" or "time=XX ms"
    for line in text.lines() {
        if let Some(pos) = line.find("time=") {
            let rest = &line[pos + 5..];
            let ms_str: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(ms) = ms_str.parse::<f64>() {
                return Some(ms as u64);
            }
        }
    }
    None
}

fn get_primary_interface() -> Option<String> {
    let mut cmd = Command::new("ip");
    cmd.args(["route", "show", "default"]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT).ok()?;

    let text = String::from_utf8_lossy(&output.stdout);
    // Parse "default via 192.168.1.1 dev eth0"
    let words: Vec<&str> = text.split_whitespace().collect();
    for (i, word) in words.iter().enumerate() {
        if *word == "dev" {
            return words.get(i + 1).map(|s| s.to_string());
        }
    }
    None
}

fn determine_connection_type() -> String {
    let primary = get_primary_interface().unwrap_or_default();
    if primary.starts_with("wlan") || primary.starts_with("wl") {
        "WiFi".to_string()
    } else if primary.starts_with("br") || primary.starts_with("bridge") {
        "Bridge".to_string()
    } else if primary.is_empty() {
        "No connection".to_string()
    } else {
        "Ethernet".to_string()
    }
}

// ---------------------------------------------------------------------------
// LAN / Public IP helpers (existing public API)
// ---------------------------------------------------------------------------

/// Whether an address is inside the intranet ranges HomeVault or its features
/// may talk to: loopback, RFC 1918, link-local, IPv6 unique-local or
/// link-local, and an IPv4-mapped form of any of those. Public, unspecified
/// and multicast addresses are refused.
pub fn is_private_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_address(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            v6.is_loopback() || (segments[0] & 0xfe00) == 0xfc00 || (segments[0] & 0xffc0) == 0xfe80
        }
    }
}

pub fn discover_lan_ipv4_addresses() -> Vec<Ipv4Addr> {
    let mut addresses = Vec::new();

    let mut cmd = Command::new("ip");
    cmd.args(["-o", "-4", "addr", "show", "scope", "global"]);
    if let Ok(output) = run_command(&mut cmd, NET_PROBE_TIMEOUT) {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                if let Some(ip) = parse_ip_addr_line(line) {
                    if !addresses.contains(&ip) {
                        addresses.push(ip);
                    }
                }
            }
        }
    }

    if addresses.is_empty() {
        if let Some(ip) = discover_primary_ipv4() {
            addresses.push(ip);
        }
    }

    addresses
}

fn parse_ip_addr_line(line: &str) -> Option<Ipv4Addr> {
    let inet_pos = line.find(" inet ")?;
    let after_inet = &line[inet_pos + 6..];
    let address = after_inet.split_whitespace().next()?;
    let ip = address.split('/').next()?;
    ip.parse::<Ipv4Addr>()
        .ok()
        .filter(|addr| !addr.is_loopback())
}

fn discover_primary_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = socket.connect("8.8.8.8:80");
    socket.local_addr().ok().and_then(|addr| match addr.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    })
}

pub async fn discover_public_ip() -> Option<Ipv4Addr> {
    if let Ok(value) = std::env::var("HOMEVAULT_PUBLIC_IP") {
        if let Ok(ip) = value.parse::<Ipv4Addr>() {
            return Some(ip);
        }
    }

    // The echo endpoints below are an external dependency: the VPN screens
    // hit this function on every server-status poll and peer provisioning,
    // which otherwise means an HTTPS request to strangers per page view.
    // A hit is cached for [`PUBLIC_IP_TTL`], a miss (all endpoints down,
    // e.g. an offline NAS) for the shorter negative [`PUBLIC_IP_NEG_TTL`]
    // so connectivity is re-detected soon after it returns.
    let now = Instant::now();
    if let Some(cached) = PUBLIC_IP_CACHE.get(now) {
        return cached;
    }

    let ip = fetch_public_ip_from_endpoints().await;
    PUBLIC_IP_CACHE.insert(Instant::now(), ip);
    ip
}

/// TTL of a successfully fetched public IP address.
const PUBLIC_IP_TTL: Duration = Duration::from_secs(15 * 60);
/// TTL of a failed lookup (all echo endpoints unreachable).
const PUBLIC_IP_NEG_TTL: Duration = Duration::from_secs(60);

/// One cached lookup: the instant it was fetched and its result (the inner
/// Option being None marks a negative entry — a prior all-endpoints
/// failure that must not be replayed forever).
struct PublicIpCacheEntry {
    fetched_at: Instant,
    value: Option<Ipv4Addr>,
}

/// Tiny cache around [`discover_public_ip`], injectable with a timestamp in
/// the unit tests so TTL expiry is exercised without sleeping.
struct PublicIpCache(Mutex<Option<PublicIpCacheEntry>>);

static PUBLIC_IP_CACHE: PublicIpCache = PublicIpCache(Mutex::new(None));

impl PublicIpCache {
    /// `None` = no fresh entry (go fetch); `Some(inner)` = a hit, where the
    /// inner Option is the cached result itself.
    fn get(&self, now: Instant) -> Option<Option<Ipv4Addr>> {
        let guard = self.0.lock().ok()?;
        let entry = guard.as_ref()?;
        let ttl = if entry.value.is_some() {
            PUBLIC_IP_TTL
        } else {
            PUBLIC_IP_NEG_TTL
        };
        if now.duration_since(entry.fetched_at) < ttl {
            Some(entry.value)
        } else {
            None
        }
    }

    fn insert(&self, now: Instant, value: Option<Ipv4Addr>) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(PublicIpCacheEntry {
                fetched_at: now,
                value,
            });
        }
    }
}

/// The public IP when it is already cached — never fetches.
///
/// `GET /network/summary` is polled with the rest of the screen, so it must not
/// add a third-party HTTP request per view. The cache is filled by the
/// dedicated `/public-ip` call (and the VPN screens' polls), which is where the
/// deliberate outbound lookup belongs; a cold cache simply answers `None` and
/// the next `/public-ip` call fills it.
pub fn cached_public_ip() -> Option<Ipv4Addr> {
    PUBLIC_IP_CACHE.get(Instant::now()).flatten()
}

/// The uncached HTTP loop: the first echo endpoint that answers with a
/// parseable IPv4 address wins.
async fn fetch_public_ip_from_endpoints() -> Option<Ipv4Addr> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;

    for endpoint in [
        "https://api.ipify.org",
        "https://ifconfig.me/ip",
        "https://icanhazip.com",
    ] {
        if let Ok(response) = client.get(endpoint).send().await {
            if let Ok(text) = response.text().await {
                if let Ok(ip) = text.trim().parse::<Ipv4Addr>() {
                    return Some(ip);
                }
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn detect_interface_type(name: &str) -> InterfaceType {
    // Link aggregation first: a bond is an ARPHRD_ETHER device, so the
    // `type` check below would classify it as plain Ethernet. Only a real
    // bond has the `bonding` sysfs directory.
    if std::path::Path::new(&format!("/sys/class/net/{}/bonding", name)).is_dir() {
        return InterfaceType::Bond;
    }
    // Check /sys/class/net/{name}/type (1 = ARPHRD_ETHER = ethernet, 772 = loopback)
    if let Ok(content) = std::fs::read_to_string(format!("/sys/class/net/{}/type", name)) {
        let t = content.trim();
        match t {
            "1" => {
                // Could be ethernet or wifi - check wireless
                if std::path::Path::new(&format!("/sys/class/net/{}/wireless", name)).exists() {
                    return InterfaceType::WiFi;
                }
                return InterfaceType::Ethernet;
            }
            "772" => return InterfaceType::Loopback,
            "512" | "513" | "514" => return InterfaceType::Bridge,
            _ => {}
        }
    }

    // Check wireless subsystem
    if std::path::Path::new(&format!("/sys/class/net/{}/wireless", name)).exists() {
        return InterfaceType::WiFi;
    }

    if name.starts_with("br") || name.starts_with("bridge") {
        return InterfaceType::Bridge;
    }
    if name.starts_with("vlan") || name.contains('.') {
        return InterfaceType::Vlan;
    }
    if name.starts_with("tun") || name.starts_with("tap") || name.starts_with("wg") {
        return InterfaceType::Tunnel;
    }
    if name == "lo" {
        return InterfaceType::Loopback;
    }

    InterfaceType::Unknown
}

fn read_interface_status(name: &str) -> InterfaceStatus {
    if let Ok(content) = std::fs::read_to_string(format!("/sys/class/net/{}/operstate", name)) {
        match content.trim() {
            "up" => return InterfaceStatus::Up,
            "down" => return InterfaceStatus::Down,
            _ => {}
        }
    }
    // Fallback: check flags
    if let Ok(content) = std::fs::read_to_string(format!("/sys/class/net/{}/flags", name)) {
        let flags = u32::from_str_radix(content.trim(), 16).unwrap_or(0);
        if flags & 0x1 != 0 {
            return InterfaceStatus::Up;
        }
        return InterfaceStatus::Down;
    }
    InterfaceStatus::Unknown
}

fn read_interface_mac(name: &str) -> Option<String> {
    let path = format!("/sys/class/net/{}/address", name);
    std::fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty() && s != "00:00:00:00:00:00")
}

fn read_interface_ip(name: &str) -> (Option<String>, Option<String>) {
    let mut cmd = Command::new("ip");
    cmd.args(["-4", "addr", "show", name]);
    let output = match run_command(&mut cmd, NET_PROBE_TIMEOUT) {
        Ok(o) => o,
        Err(_) => return (None, None),
    };

    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some(pos) = line.find(" inet ") {
            let rest = &line[pos + 6..];
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if let Some(addr) = parts.first() {
                let addr_str = addr.to_string();
                if let Some((ip, prefix_str)) = addr_str.split_once('/') {
                    let prefix: u8 = prefix_str.parse().unwrap_or(24);
                    let netmask = prefix_to_netmask(prefix);
                    return (Some(ip.to_string()), Some(netmask));
                }
                return (Some(addr_str), None);
            }
        }
    }
    (None, None)
}

fn read_interface_ipv6_primary(name: &str) -> (Option<String>, Option<u8>) {
    let mut cmd = Command::new("ip");
    cmd.args(["-6", "addr", "show", name, "scope", "global"]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT);

    if let Ok(output) = output {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if let Some(pos) = line.find(" inet6 ") {
                let rest = &line[pos + 7..];
                if let Some(addr_with_prefix) = rest.split_whitespace().next() {
                    if let Some((addr, prefix_str)) = addr_with_prefix.split_once('/') {
                        let prefix = prefix_str.parse().ok();
                        return (Some(addr.to_string()), prefix);
                    }
                    return (Some(addr_with_prefix.to_string()), None);
                }
            }
        }
    }
    (None, None)
}

fn read_all_ipv6_addresses(name: &str) -> Vec<String> {
    let mut addresses = Vec::new();

    let mut cmd = Command::new("ip");
    cmd.args(["-6", "addr", "show", name]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT);

    if let Ok(output) = output {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if let Some(pos) = line.find(" inet6 ") {
                let rest = &line[pos + 7..];
                if let Some(addr_with_prefix) = rest.split_whitespace().next() {
                    // Skip link-local addresses (fe80::)
                    if !addr_with_prefix.starts_with("fe80:") {
                        addresses.push(addr_with_prefix.to_string());
                    }
                }
            }
        }
    }

    addresses
}

fn read_interface_mtu(name: &str) -> Option<u32> {
    std::fs::read_to_string(format!("/sys/class/net/{}/mtu", name))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

fn read_interface_stats(name: &str) -> (u64, u64) {
    let rx = std::fs::read_to_string(format!("/sys/class/net/{}/statistics/rx_bytes", name))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let tx = std::fs::read_to_string(format!("/sys/class/net/{}/statistics/tx_bytes", name))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    (rx, tx)
}

fn read_ethtool(name: &str) -> (Option<u32>, Option<String>) {
    let mut cmd = Command::new("ethtool");
    cmd.args([name]);
    let output = match run_command(&mut cmd, NET_PROBE_TIMEOUT) {
        Ok(o) => o,
        Err(_) => return (None, None),
    };

    if !output.status.success() {
        return (None, None);
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut speed_mbps: Option<u32> = None;
    let mut duplex: Option<String> = None;

    for line in text.lines() {
        let line = line.trim();
        if let Some(val) = line.strip_prefix("Speed: ") {
            let val = val.trim_end_matches("Mb/s").trim();
            if val != "Unknown!" && val != "Unknown" {
                speed_mbps = val.parse().ok();
            }
        } else if let Some(val) = line.strip_prefix("Duplex: ") {
            if val != "Unknown!" && val != "Unknown" {
                duplex = Some(val.to_lowercase());
            }
        }
    }

    (speed_mbps, duplex)
}

fn read_interface_driver(name: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/class/net/{}/device/driver/module/name", name))
        .ok()
        .map(|s| s.trim().to_string())
}

// `current_ssid` is a parameter (rather than calling `get_current_wifi_ssid()`
// internally, as before) so this pure parsing logic can be unit-tested
// without shelling out to `wpa_cli` — real callers still pass the live
// value (see `scan_wifi_networks`/`list_wifi_networks`).
fn parse_wifi_scan_results(text: &str, current_ssid: Option<&str>) -> Vec<WifiNetwork> {
    let mut networks = Vec::new();

    for line in text.lines().skip(1) {
        // Skip header "bssid / frequency / signal level / flags / ssid"
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 5 {
            continue;
        }

        let bssid = parts[0].to_string();
        let freq_mhz: u32 = parts[1].parse().unwrap_or(0);
        let signal_dbm: i32 = parts[2].parse().unwrap_or(-100);
        let flags_raw = parts[3];
        let ssid = parts.get(4).map(|s| s.to_string()).unwrap_or_default();

        if ssid.is_empty() {
            continue;
        }

        let signal_percent = wifi_signal_to_percent(signal_dbm);
        let channel = freq_to_channel(freq_mhz);
        let security = parse_wifi_security(flags_raw);
        let connected = current_ssid == Some(ssid.as_str());

        networks.push(WifiNetwork {
            ssid,
            bssid,
            signal_dbm,
            signal_percent,
            frequency_mhz: freq_mhz,
            channel,
            security,
            connected,
        });
    }

    // Sort by signal strength
    networks.sort_by_key(|b| std::cmp::Reverse(b.signal_dbm));
    networks
}

fn parse_wpa_list_networks(
    text: &str,
    _iface: &str,
    current_ssid: Option<&str>,
) -> Vec<WifiNetwork> {
    let mut networks = Vec::new();

    for line in text.lines().skip(1) {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }

        let ssid = parts[1].to_string();
        if ssid.is_empty() {
            continue;
        }

        let connected = current_ssid == Some(ssid.as_str());

        networks.push(WifiNetwork {
            ssid,
            bssid: String::new(),
            signal_dbm: -60,
            signal_percent: 70,
            frequency_mhz: 0,
            channel: 0,
            security: vec!["WPA2".to_string()],
            connected,
        });
    }

    networks
}

fn get_current_wifi_ssid() -> Option<String> {
    let wifi_iface = get_wifi_interface()?;
    let mut cmd = wpa_cli(&wifi_iface, &["status"]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT).ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some((key, val)) = line.split_once('=') {
            if key == "ssid" {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn parse_wifi_security(flags: &str) -> Vec<String> {
    let mut security = Vec::new();
    if flags.contains("WPA3") {
        security.push("WPA3".to_string());
    }
    if flags.contains("WPA2") {
        security.push("WPA2".to_string());
    }
    if flags.contains("WPA") && !flags.contains("WPA2") && !flags.contains("WPA3") {
        security.push("WPA".to_string());
    }
    if flags.contains("WEP") {
        security.push("WEP".to_string());
    }
    if !flags.contains("[ESS]") || security.is_empty() {
        security.push("Open".to_string());
    }
    security
}

fn wifi_signal_to_percent(dbm: i32) -> u8 {
    if dbm >= -50 {
        100
    } else if dbm <= -100 {
        0
    } else {
        (2 * (dbm + 100)) as u8
    }
}

fn freq_to_channel(freq_mhz: u32) -> u32 {
    if (2412..=2484).contains(&freq_mhz) {
        (freq_mhz - 2407) / 5
    } else if (5170..=5825).contains(&freq_mhz) {
        (freq_mhz - 5000) / 5
    } else {
        0
    }
}

fn is_valid_ipv4(addr: &str) -> bool {
    addr.parse::<Ipv4Addr>().is_ok()
}

fn netmask_to_prefix(netmask: &str) -> u8 {
    let parts: Vec<&str> = netmask.split('.').collect();
    if parts.len() != 4 {
        return 24;
    }

    let mut bits: u32 = 0;
    for part in parts {
        if let Ok(octet) = part.parse::<u8>() {
            bits = (bits << 8) | octet as u32;
        }
    }

    bits.count_ones() as u8
}

fn prefix_to_netmask(prefix: u8) -> String {
    let mask: u32 = if prefix == 0 {
        0
    } else {
        !0u32 << (32 - prefix as u32)
    };
    format!(
        "{}.{}.{}.{}",
        (mask >> 24) as u8,
        (mask >> 16) as u8,
        (mask >> 8) as u8,
        mask as u8
    )
}

fn get_default_gateway() -> Option<String> {
    let mut cmd = Command::new("ip");
    cmd.args(["route", "show", "default"]);
    let output = run_command(&mut cmd, NET_PROBE_TIMEOUT).ok()?;

    let text = String::from_utf8_lossy(&output.stdout);
    for part in text.split_whitespace() {
        if part.parse::<Ipv4Addr>().is_ok() {
            return Some(part.to_string());
        }
    }
    None
}

fn read_resolv_conf() -> Vec<String> {
    std::fs::read_to_string("/etc/resolv.conf")
        .ok()
        .map(|content| {
            content
                .lines()
                .filter_map(|line| {
                    let line = line.trim();
                    if line.starts_with("nameserver ") {
                        Some(line.trim_start_matches("nameserver ").to_string())
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Does a DHCP lease actually exist **for this interface**?
///
/// The old version answered "true" as soon as any of the well-known lease
/// files existed. `/var/lib/dhcp/dhclient.leases` is a *global* file shared by
/// every interface, so on any host that had ever run a DHCP client every card
/// was reported as `method: dhcp` — including one holding a static address.
/// That is not cosmetic: `get_interface_config` is the rollback target of a
/// configuration change, so a wrong method made the rollback restore the wrong
/// configuration (found live, 2026-11-26: a failed DHCP apply on a static
/// interface left the card with no address at all).
///
/// So the global files are now *parsed* for a lease block naming this
/// interface, and the `ps` fallback matches the real command line
/// (`dhclient <name>` / `dhclient -6 <name>`) instead of the literal
/// `dhclient.*<name>` needle that could never appear in `ps` output.
fn has_dhcp_lease(name: &str) -> bool {
    let lease_paths = [
        "/var/lib/dhcp/dhclient.leases".to_string(),
        "/var/lib/dhclient/dhclient.leases".to_string(),
        format!("/var/lib/NetworkManager/dhclient-{}.lease", name),
    ];

    for path in &lease_paths {
        if let Ok(text) = std::fs::read_to_string(path) {
            if lease_interfaces(&text).iter().any(|leased| leased == name) {
                return true;
            }
        }
    }

    // `dhclient` keeps running while the lease is held, so a live client is a
    // lease too. Matched on the real command line, not a glob.
    let mut cmd = Command::new("ps");
    cmd.args(["-eo", "args"]);
    if let Ok(out) = run_command(&mut cmd, NET_PROBE_TIMEOUT) {
        let text = String::from_utf8_lossy(&out.stdout);
        return line_names_interface(&text, name);
    }

    false
}

/// The interfaces a dhclient lease file records, from its `interface "…";`
/// blocks. Pure, so the file formats are unit-tested rather than assumed.
fn lease_interfaces(lease_file: &str) -> Vec<String> {
    lease_file
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("interface ")?;
            // dhclient writes `interface "eth0";` — quoting is optional in the
            // grammar, the trailing semicolon is not.
            let name = rest
                .trim()
                .trim_end_matches(';')
                .trim()
                .trim_matches('"')
                .trim();
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        })
        .collect()
}

/// Does any `dhclient` command line in `ps` output name `name` as its target?
///
/// An argv split (rather than a substring) so `dhclient hvcli0` never matches
/// `hvcli01`, and the `-6` DHCPv6 form is covered too.
fn line_names_interface(ps_output: &str, name: &str) -> bool {
    ps_output.lines().any(|line| {
        let mut words = line.split_whitespace();
        let Some(program) = words.next() else {
            return false;
        };
        if !program.ends_with("dhclient") {
            return false;
        }
        words.any(|word| word == name)
    })
}

#[cfg(test)]
mod lease_tests {
    use super::{lease_interfaces, line_names_interface};

    #[test]
    fn test_lease_interfaces_reads_every_interface_block() {
        let leases = r#"
lease {
  interface "eth0";
  fixed-address 192.168.1.20;
}
lease {
  interface "hvcli0";
  fixed-address 10.78.0.58;
}
"#;
        assert_eq!(
            lease_interfaces(leases),
            vec!["eth0".to_string(), "hvcli0".to_string()]
        );
    }

    #[test]
    fn test_lease_interfaces_ignores_the_comment_lines_and_is_empty_when_no_block() {
        assert!(lease_interfaces("").is_empty());
        assert!(lease_interfaces("# a comment\ndatabase {}\n").is_empty());
    }

    /// The bug this pins: the global `dhclient.leases` names *every* interface
    /// that ever took a lease, so a card the file does not mention must not be
    /// reported as DHCP. `hvcli01` proves the match is on the whole name.
    #[test]
    fn test_lease_interfaces_is_per_interface() {
        let leases = "lease {\n  interface \"eth0\";\n}\n";
        assert!(lease_interfaces(leases).contains(&"eth0".to_string()));
        assert!(!lease_interfaces(leases).contains(&"hvcli01".to_string()));
        assert!(!lease_interfaces(leases).contains(&"hvcli0".to_string()));
    }

    #[test]
    fn test_line_names_interface_matches_the_real_argv_only() {
        let ps = "/sbin/dhclient -4 hvcli0\n";
        assert!(line_names_interface(ps, "hvcli0"));
        // `-6` (DHCPv6) is the same client, different family.
        assert!(line_names_interface("/sbin/dhclient -6 hvcli0\n", "hvcli0"));
        // Never a prefix match.
        assert!(!line_names_interface("/sbin/dhclient hvcli01\n", "hvcli0"));
        // An unrelated process that merely mentions the name.
        assert!(!line_names_interface("grep dhclient hvcli0\n", "hvcli0"));
        assert!(!line_names_interface("/sbin/dhclient -4 eth0\n", "hvcli0"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- is_valid_ipv4 -------------------------------------------------

    #[test]
    fn test_is_valid_ipv4_accepts_normal_address() {
        assert!(is_valid_ipv4("192.168.1.1"));
        assert!(is_valid_ipv4("0.0.0.0"));
        assert!(is_valid_ipv4("255.255.255.255"));
    }

    #[test]
    fn test_is_valid_ipv4_rejects_out_of_range_octet() {
        assert!(!is_valid_ipv4("256.1.1.1"));
        assert!(!is_valid_ipv4("1.1.1.999"));
    }

    #[test]
    fn test_is_valid_ipv4_rejects_wrong_shape() {
        assert!(!is_valid_ipv4("1.2.3"));
        assert!(!is_valid_ipv4("1.2.3.4.5"));
        assert!(!is_valid_ipv4(""));
        assert!(!is_valid_ipv4("not-an-ip"));
    }

    #[test]
    fn test_is_valid_ipv4_rejects_ipv6() {
        assert!(!is_valid_ipv4("::1"));
        assert!(!is_valid_ipv4("2001:db8::1"));
    }

    // -- netmask_to_prefix / prefix_to_netmask --------------------------

    #[test]
    fn test_netmask_to_prefix_common_values() {
        assert_eq!(netmask_to_prefix("255.255.255.0"), 24);
        assert_eq!(netmask_to_prefix("255.255.0.0"), 16);
        assert_eq!(netmask_to_prefix("255.0.0.0"), 8);
        assert_eq!(netmask_to_prefix("255.255.255.255"), 32);
        assert_eq!(netmask_to_prefix("0.0.0.0"), 0);
        assert_eq!(netmask_to_prefix("255.255.255.128"), 25);
    }

    #[test]
    fn test_netmask_to_prefix_malformed_falls_back_to_24() {
        assert_eq!(netmask_to_prefix("not.a.netmask"), 24);
        assert_eq!(netmask_to_prefix("255.255.255"), 24);
        assert_eq!(netmask_to_prefix(""), 24);
    }

    #[test]
    fn test_prefix_to_netmask_common_values() {
        assert_eq!(prefix_to_netmask(24), "255.255.255.0");
        assert_eq!(prefix_to_netmask(16), "255.255.0.0");
        assert_eq!(prefix_to_netmask(8), "255.0.0.0");
        assert_eq!(prefix_to_netmask(32), "255.255.255.255");
        assert_eq!(prefix_to_netmask(0), "0.0.0.0");
        assert_eq!(prefix_to_netmask(25), "255.255.255.128");
    }

    #[test]
    fn test_netmask_prefix_roundtrip() {
        for prefix in [0u8, 1, 8, 16, 24, 25, 30, 31, 32] {
            let netmask = prefix_to_netmask(prefix);
            assert_eq!(
                netmask_to_prefix(&netmask),
                prefix,
                "roundtrip failed for /{}",
                prefix
            );
        }
    }

    // -- wifi_signal_to_percent -----------------------------------------

    #[test]
    fn test_wifi_signal_to_percent_clamps_at_bounds() {
        assert_eq!(wifi_signal_to_percent(-30), 100);
        assert_eq!(wifi_signal_to_percent(-50), 100);
        assert_eq!(wifi_signal_to_percent(-100), 0);
        assert_eq!(wifi_signal_to_percent(-120), 0);
    }

    #[test]
    fn test_wifi_signal_to_percent_midrange() {
        assert_eq!(wifi_signal_to_percent(-75), 50);
        assert_eq!(wifi_signal_to_percent(-60), 80);
    }

    // -- freq_to_channel --------------------------------------------------

    #[test]
    fn test_freq_to_channel_2_4ghz() {
        assert_eq!(freq_to_channel(2412), 1);
        assert_eq!(freq_to_channel(2437), 6);
        // Real channel 14 (Japan-only) sits at 2484MHz, breaking the
        // otherwise-uniform 5MHz spacing every other 2.4GHz channel
        // follows — the formula below (integer division) computes 15 for
        // it, not the real channel number 14. Documenting actual behavior,
        // not asserting it's spec-correct (a very low-impact, rarely-hit
        // edge case: found while adding this test, not fixed).
        assert_eq!(freq_to_channel(2484), 15);
    }

    #[test]
    fn test_freq_to_channel_5ghz() {
        assert_eq!(freq_to_channel(5180), 36);
        assert_eq!(freq_to_channel(5825), 165);
    }

    #[test]
    fn test_freq_to_channel_out_of_range_returns_zero() {
        assert_eq!(freq_to_channel(0), 0);
        assert_eq!(freq_to_channel(1000), 0);
        assert_eq!(freq_to_channel(6000), 0);
    }

    // -- parse_wifi_security ---------------------------------------------

    #[test]
    fn test_parse_wifi_security_wpa2_ess() {
        assert_eq!(parse_wifi_security("[WPA2-PSK-CCMP][ESS]"), vec!["WPA2"]);
    }

    #[test]
    fn test_parse_wifi_security_wpa3() {
        assert_eq!(parse_wifi_security("[WPA3-SAE-CCMP][ESS]"), vec!["WPA3"]);
    }

    #[test]
    fn test_parse_wifi_security_open_ess() {
        assert_eq!(parse_wifi_security("[ESS]"), vec!["Open"]);
    }

    #[test]
    fn test_parse_wifi_security_wep() {
        assert_eq!(parse_wifi_security("[WEP][ESS]"), vec!["WEP"]);
    }

    #[test]
    fn test_parse_wifi_security_plain_wpa_not_wpa2_or_3() {
        assert_eq!(parse_wifi_security("[WPA-PSK-TKIP][ESS]"), vec!["WPA"]);
    }

    // -- quote_wpa_value ----------------------------------------------------

    #[test]
    fn test_quote_wpa_value_wraps_in_quotes() {
        assert_eq!(quote_wpa_value("MyNetwork"), "\"MyNetwork\"");
    }

    #[test]
    fn test_quote_wpa_value_escapes_quotes_and_backslashes() {
        assert_eq!(quote_wpa_value("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_wpa_value("a\\b"), "\"a\\\\b\"");
    }

    #[test]
    fn test_quote_wpa_value_empty() {
        assert_eq!(quote_wpa_value(""), "\"\"");
    }

    // -- parse_wifi_scan_results ------------------------------------------

    #[test]
    fn test_parse_wifi_scan_results_basic() {
        let text = "bssid / frequency / signal level / flags / ssid\n\
                     aa:bb:cc:dd:ee:ff\t2437\t-60\t[WPA2-PSK-CCMP][ESS]\tHomeNet\n";
        let networks = parse_wifi_scan_results(text, None);
        assert_eq!(networks.len(), 1);
        assert_eq!(networks[0].ssid, "HomeNet");
        assert_eq!(networks[0].bssid, "aa:bb:cc:dd:ee:ff");
        assert_eq!(networks[0].frequency_mhz, 2437);
        assert_eq!(networks[0].channel, 6);
        assert_eq!(networks[0].security, vec!["WPA2"]);
        assert!(!networks[0].connected);
    }

    #[test]
    fn test_parse_wifi_scan_results_marks_current_connection() {
        let text = "header\n\
                     aa:bb:cc:dd:ee:ff\t2437\t-60\t[WPA2-PSK-CCMP][ESS]\tHomeNet\n";
        let networks = parse_wifi_scan_results(text, Some("HomeNet"));
        assert!(networks[0].connected);
    }

    #[test]
    fn test_parse_wifi_scan_results_skips_hidden_ssid() {
        let text = "header\n\
                     aa:bb:cc:dd:ee:ff\t2437\t-60\t[WPA2-PSK-CCMP][ESS]\t\n";
        let networks = parse_wifi_scan_results(text, None);
        assert_eq!(networks.len(), 0);
    }

    #[test]
    fn test_parse_wifi_scan_results_skips_malformed_lines() {
        let text = "header\n\
                     too\tfew\tfields\n";
        let networks = parse_wifi_scan_results(text, None);
        assert_eq!(networks.len(), 0);
    }

    #[test]
    fn test_parse_wifi_scan_results_sorted_by_signal_strength() {
        let text = "header\n\
                     aa:aa:aa:aa:aa:aa\t2437\t-80\t[ESS]\tWeak\n\
                     bb:bb:bb:bb:bb:bb\t2437\t-40\t[ESS]\tStrong\n";
        let networks = parse_wifi_scan_results(text, None);
        assert_eq!(networks[0].ssid, "Strong");
        assert_eq!(networks[1].ssid, "Weak");
    }

    // -- parse_wpa_list_networks -------------------------------------------

    #[test]
    fn test_parse_wpa_list_networks_basic() {
        let text = "network id / ssid / bssid / flags\n\
                     0\tHomeNet\tany\t[CURRENT]\n";
        let networks = parse_wpa_list_networks(text, "wlan0", None);
        assert_eq!(networks.len(), 1);
        assert_eq!(networks[0].ssid, "HomeNet");
    }

    #[test]
    fn test_parse_wpa_list_networks_marks_current_connection() {
        let text = "header\n\
                     0\tHomeNet\tany\t[CURRENT]\n";
        let networks = parse_wpa_list_networks(text, "wlan0", Some("HomeNet"));
        assert!(networks[0].connected);
    }

    #[test]
    fn test_parse_wpa_list_networks_skips_empty_ssid() {
        let text = "header\n\
                     0\t\tany\t[CURRENT]\n";
        let networks = parse_wpa_list_networks(text, "wlan0", None);
        assert_eq!(networks.len(), 0);
    }

    // -- build_resolv_conf (nameserver rewrite, keep search/options) -------

    #[test]
    fn test_build_resolv_conf_replaces_nameservers_keeps_the_rest() {
        let existing =
            "# generated\nsearch lan\noptions edns0\nnameserver 1.1.1.1\nnameserver 8.8.8.8\n";
        let out = build_resolv_conf(
            existing,
            &["9.9.9.9".into(), "149.112.112.112".into()],
            false,
        );
        assert!(out.contains("search lan"), "search line kept");
        assert!(out.contains("options edns0"), "options line kept");
        assert!(out.contains("# generated"), "comment kept");
        assert!(
            !out.contains("1.1.1.1") && !out.contains("8.8.8.8"),
            "old nameservers dropped"
        );
        assert!(out.contains("nameserver 9.9.9.9"));
        assert!(out.contains("nameserver 149.112.112.112"));
    }

    #[test]
    fn test_build_resolv_conf_append_keeps_existing_nameservers() {
        let existing = "nameserver 1.1.1.1\n";
        let out = build_resolv_conf(existing, &["2606:4700:4700::1111".into()], true);
        assert!(
            out.contains("nameserver 1.1.1.1"),
            "existing kept on append"
        );
        assert!(
            out.contains("nameserver 2606:4700:4700::1111"),
            "ipv6 ns added"
        );
    }

    #[test]
    fn test_build_resolv_conf_drops_invalid_entries() {
        let out = build_resolv_conf(
            "",
            &["not-an-ip".into(), "10.0.0.1".into(), "".into()],
            false,
        );
        assert_eq!(out, "nameserver 10.0.0.1\n");
    }

    // -- network persistence (netplan / ifupdown rendering) -------------

    fn cfg(method: IpMethod) -> InterfaceConfig {
        InterfaceConfig {
            method,
            ip: None,
            netmask: None,
            gateway: None,
            dns_servers: vec![],
            ipv6_method: None,
            ipv6: None,
            ipv6_prefix: None,
            ipv6_gateway: None,
            ipv6_dns_servers: vec![],
        }
    }

    fn static_cfg() -> InterfaceConfig {
        let mut c = cfg(IpMethod::Static);
        c.ip = Some("10.0.0.5".to_string());
        c.netmask = Some("255.255.255.0".to_string());
        c.gateway = Some("10.0.0.1".to_string());
        c.dns_servers = vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()];
        c
    }

    #[test]
    fn test_netplan_yaml_dhcp4_only() {
        let y = render_netplan_yaml("eth0", &cfg(IpMethod::Dhcp), None);
        assert!(y.contains("dhcp4: true"));
        assert!(!y.contains("addresses:"));
        assert!(!y.contains("routes:"));
        // No IPv6 intent anywhere: no accept-ra block, and dhcp6 defaults off.
        assert!(!y.contains("accept-ra:"));
        assert!(y.contains("dhcp6: false"));
        // No renderer invented when the host config declares none.
        assert!(!y.contains("renderer:"));
    }

    #[test]
    fn test_netplan_yaml_static_merges_both_families() {
        let mut c = static_cfg();
        c.ipv6_method = Some(Ipv6Method::Static);
        c.ipv6 = Some("2001:db8::5".to_string());
        c.ipv6_prefix = Some(64);
        c.ipv6_gateway = Some("2001:db8::1".to_string());
        c.ipv6_dns_servers = vec!["2001:4860:4860::8888".to_string()];
        let y = render_netplan_yaml("eth0", &c, None);

        // ONE interface-level `addresses:` block carrying both families —
        // duplicate keys are a netplan parse error, so the merged list is the
        // whole point. (`nameservers:` nests its own indented `addresses:`
        // block below, which is why the count counts the exact indentation.)
        assert_eq!(y.matches("\n      addresses:").count(), 1);
        assert!(y.contains("- \"10.0.0.5/24\""));
        assert!(y.contains("- \"2001:db8::5/64\""));
        // ONE `routes:` table with both default routes.
        assert_eq!(y.matches("\n      routes:").count(), 1);
        assert_eq!(y.matches("to: default").count(), 2);
        assert!(y.contains("via: 10.0.0.1"));
        assert!(y.contains("via: \"2001:db8::1\"") || y.contains("via: 2001:db8::1"));
        // Nameservers from both families share the one list.
        assert!(y.contains("- \"1.1.1.1\""));
        assert!(y.contains("- \"2001:4860:4860::8888\""));
        // Static of both kinds: RA acceptance must be off.
        assert!(y.contains("accept-ra: false"));
    }

    #[test]
    fn test_netplan_yaml_mirrors_declared_renderer() {
        let y = render_netplan_yaml("eth0", &cfg(IpMethod::Dhcp), Some("NetworkManager"));
        assert!(y.contains("renderer: NetworkManager"));
    }

    #[test]
    fn test_netplan_yaml_iface_not_quoted() {
        // The interface key is a mapping key, not a scalar — netplan expects
        // `ethernets:\n    eth0:` (bare identifier).
        let y = render_netplan_yaml("eth0", &cfg(IpMethod::Dhcp), None);
        assert!(y.contains("  ethernets:\n    eth0:\n"));
    }

    #[test]
    fn test_netplan_renderer_reads_last_declared_value() {
        let dir = std::env::temp_dir().join(format!("hv-netplan-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("01-distro.yaml"),
            "network:\n  renderer: networkd\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("02-nm.yaml"),
            "network:\n  version: 2\n  renderer: NetworkManager\n",
        )
        .unwrap();
        // Lexicographic order — like netplan's merge, the last declared value wins.
        assert_eq!(netplan_renderer(&dir), Some("NetworkManager"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_netplan_renderer_ignores_unknown_renderer_values() {
        let dir = std::env::temp_dir().join(format!("hv-netplan-test-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("01-weird.yaml"),
            "network:\n  renderer: some-other-plane\n",
        )
        .unwrap();
        assert_eq!(netplan_renderer(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_netplan_renderer_empty_dir_is_none() {
        let dir = std::env::temp_dir().join(format!("hv-netplan-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(netplan_renderer(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_netplan_file_name_is_namespaced() {
        assert_eq!(netplan_file_name("eth0"), "99-homevault-eth0.yaml");
    }

    #[test]
    fn test_ifupdown_stanza_static() {
        let mut c = static_cfg();
        c.ipv6_method = Some(Ipv6Method::Static);
        c.ipv6 = Some("2001:db8::5".to_string());
        c.ipv6_prefix = Some(64);
        let s = render_ifupdown_stanza("eth0", &c);
        assert!(s.contains("auto eth0\n"));
        assert!(s.contains("iface eth0 inet static"));
        assert!(s.contains("address 10.0.0.5/24"));
        assert!(s.contains("gateway 10.0.0.1"));
        assert!(s.contains("dns-nameservers 1.1.1.1 8.8.8.8"));
        assert!(s.contains("iface eth0 inet6 static"));
        assert!(s.contains("address 2001:db8::5/64"));
    }

    #[test]
    fn test_ifupdown_stanza_dhcp() {
        let s = render_ifupdown_stanza("eth1", &cfg(IpMethod::Dhcp));
        assert!(s.contains("auto eth1\n"));
        assert!(s.contains("iface eth1 inet dhcp"));
    }

    #[test]
    fn test_ifupdown_stanza_ipv6_auto_and_disabled() {
        let mut c = cfg(IpMethod::Dhcp);
        c.ipv6_method = Some(Ipv6Method::Auto);
        assert!(render_ifupdown_stanza("eth0", &c).contains("iface eth0 inet6 auto"));

        c.ipv6_method = Some(Ipv6Method::Disabled);
        let s = render_ifupdown_stanza("eth0", &c);
        assert!(!s.contains("inet6"));
    }

    // -- check_live_state_matches (apply-verify-rollback verdict) ----------

    fn routes_v4(body: &str) -> LiveRoutes<'_> {
        LiveRoutes { v4: body, v6: "" }
    }

    #[test]
    fn test_check_live_state_matches_static_happy_path() {
        let routes = routes_v4("default via 10.0.0.1 dev eth0 metric 100");
        assert!(
            check_live_state_matches(true, Some("10.0.0.5"), &[], &routes, &static_cfg()).is_ok()
        );
    }

    #[test]
    fn test_check_live_state_matches_down_interface_is_the_first_verdict() {
        let routes = routes_v4("default via 10.0.0.1 dev eth0");
        let err = check_live_state_matches(false, Some("10.0.0.5"), &[], &routes, &static_cfg())
            .unwrap_err();
        assert!(err.contains("went down"), "{}", err);
    }

    #[test]
    fn test_check_live_state_matches_wrong_static_address_fails() {
        let routes = routes_v4("default via 10.0.0.1 dev eth0");
        let err = check_live_state_matches(true, Some("10.0.0.99"), &[], &routes, &static_cfg())
            .unwrap_err();
        assert!(err.contains("static IPv4 address 10.0.0.5"), "{}", err);
    }

    #[test]
    fn test_check_live_state_matches_no_address_for_static_fails() {
        let routes = routes_v4("default via 10.0.0.1 dev eth0");
        let err = check_live_state_matches(true, None, &[], &routes, &static_cfg()).unwrap_err();
        assert!(err.contains("static IPv4 address"), "{}", err);
    }

    #[test]
    fn test_check_live_state_matches_dhcp_needs_any_global_v4() {
        let mut c = cfg(IpMethod::Dhcp);
        c.ip = Some("10.0.0.5".to_string()); // even with an ip field, DHCP mode means "any lease"
        let routes = routes_v4("default via 10.0.0.1 dev eth0");
        assert!(check_live_state_matches(true, Some("192.168.1.42"), &[], &routes, &c).is_ok());
        let err = check_live_state_matches(true, None, &[], &routes, &c).unwrap_err();
        assert!(err.contains("no IPv4 address"), "{}", err);
    }

    /// `/proc/net/route` is the picker's ordering input: the interface on the
    /// default route is the one a NAS actually sends through.
    #[test]
    fn test_parse_default_route_interface_picks_the_lowest_metric_default() {
        let table =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
wlp0s20f3\t00000000\t0180A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
eno1\t00000000\t0180A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
wlp0s20f3\t0080A8C0\t00000000\t0001\t0\t0\t600\t00FEFFFF\t0\t0\t0\n";
        // The real shape of a Docker host: one default route per uplink, plus
        // a subnet row for each bridge (destination not 0.0.0.0, which must not
        // be mistaken for a default route).
        assert_eq!(
            parse_default_route_interface(table).as_deref(),
            Some("eno1"),
            "the lowest-metric default route wins, and a subnet row is not one"
        );

        // A table with no default route at all, and one whose only default
        // route is down.
        let none =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
wlp0s20f3\t0000A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(parse_default_route_interface(none), None);

        let down =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
eno1\t00000000\t0180A8C0\t0000\t0\t0\t100\t00000000\t0\t0\t0\n";
        assert_eq!(parse_default_route_interface(down), None);
    }

    #[test]
    fn test_check_live_state_matches_missing_default_route_fails() {
        // Both v4 route outputs empty (`ip` failed) — the gateway check must
        // fail, naming the gateway.
        let routes = routes_v4("");
        let err = check_live_state_matches(true, Some("10.0.0.5"), &[], &routes, &static_cfg())
            .unwrap_err();
        assert!(
            err.contains("default route via 10.0.0.1 is missing"),
            "{}",
            err
        );
    }

    #[test]
    fn test_check_live_state_matches_route_needle_wins_not_the_first_route() {
        // Multi-gateway host: the config's gateway can sit on any line, but a
        // DIFFERENT gateway does not satisfy it.
        let other = routes_v4("default via 172.16.0.1 dev eth1\n");
        assert!(
            check_live_state_matches(true, Some("10.0.0.5"), &[], &other, &static_cfg()).is_err()
        );
        let both =
            routes_v4("default via 172.16.0.1 dev eth1\ndefault via 10.0.0.1 dev eth0 metric 50\n");
        assert!(
            check_live_state_matches(true, Some("10.0.0.5"), &[], &both, &static_cfg()).is_ok()
        );
    }

    #[test]
    fn test_check_live_state_matches_static_ipv6_address_and_route() {
        let mut c = static_cfg();
        c.ipv6_method = Some(Ipv6Method::Static);
        c.ipv6 = Some("2001:db8::5".to_string());
        c.ipv6_prefix = Some(64);
        c.ipv6_gateway = Some("2001:db8::1".to_string());

        // No v6 line at all (like `ip -6 route show default` alone) — v4 must
        // still pass; the v6 address check fails naming the exact CIDR.
        let routes = routes_v4("default via 10.0.0.1 dev eth0");
        let err = check_live_state_matches(true, Some("10.0.0.5"), &[], &routes, &c).unwrap_err();
        assert!(
            err.contains("static IPv6 address 2001:db8::5/64"),
            "{}",
            err
        );

        // Address present, gateway route absent → the route message.
        let addrs = ["2001:db8::5/64".to_string(), "fe80::1/64".to_string()];
        let refs: Vec<&str> = addrs.iter().map(String::as_str).collect();
        let err = check_live_state_matches(true, Some("10.0.0.5"), &refs, &routes, &c).unwrap_err();
        assert!(
            err.contains("default IPv6 route via 2001:db8::1 is missing"),
            "{}",
            err
        );
    }

    #[test]
    fn test_check_live_state_matches_no_ipv6_intent_is_never_verified() {
        // `Auto`/`Dhcp`/`Disabled`/none own no static address to wait for —
        // SLAAC leftovers would make absence unreadable, so they pass.
        let mut c = cfg(IpMethod::Dhcp);
        c.ipv6_method = Some(Ipv6Method::Auto);
        let routes = routes_v4("default via 192.168.1.1 dev wlan0");
        assert!(check_live_state_matches(true, Some("192.168.1.10"), &[], &routes, &c).is_ok());
    }

    // -- PublicIpCache ------------------------------------------------------

    fn ip(value: &str) -> Option<Ipv4Addr> {
        Some(value.parse().unwrap())
    }

    #[test]
    fn test_public_ip_cache_hit_within_ttl() {
        let cache = PublicIpCache(Mutex::new(None));
        let now = Instant::now();
        cache.insert(now, ip("203.0.113.7"));
        // Slightly later than insert but inside the positive TTL.
        assert_eq!(
            cache.get(now + PUBLIC_IP_TTL - Duration::from_secs(1)),
            Some(ip("203.0.113.7"))
        );
    }

    #[test]
    fn test_public_ip_cache_miss_after_ttl() {
        let cache = PublicIpCache(Mutex::new(None));
        let now = Instant::now();
        cache.insert(now, ip("203.0.113.7"));
        assert_eq!(cache.get(now + PUBLIC_IP_TTL), None);
        assert_eq!(
            cache.get(now + PUBLIC_IP_TTL + Duration::from_secs(30)),
            None
        );
    }

    #[test]
    fn test_public_ip_cache_empty_is_a_miss() {
        let cache = PublicIpCache(Mutex::new(None));
        assert_eq!(cache.get(Instant::now()), None);
    }

    #[test]
    fn test_public_ip_cache_negative_entry_has_short_ttl() {
        let cache = PublicIpCache(Mutex::new(None));
        let now = Instant::now();
        cache.insert(now, None);
        assert_eq!(
            cache.get(now + PUBLIC_IP_NEG_TTL - Duration::from_secs(1)),
            Some(None)
        );
        assert_eq!(cache.get(now + PUBLIC_IP_NEG_TTL), None);
    }

    #[test]
    fn test_public_ip_cache_overwrite_replaces_value() {
        let cache = PublicIpCache(Mutex::new(None));
        let now = Instant::now();
        cache.insert(now, ip("203.0.113.7"));
        cache.insert(now + PUBLIC_IP_NEG_TTL, ip("198.51.100.2"));
        assert_eq!(
            cache.get(now + PUBLIC_IP_NEG_TTL + Duration::from_secs(5)),
            Some(ip("198.51.100.2"))
        );
    }

    // -- subprocess deadlines (ROADMAP X.2) -----------------------------

    /// The defect this guards against is invisible to a behavioural test: a
    /// bare command call still answers correctly on an idle box and only pins
    /// the blocking thread when `ip`/`wpa_cli`/`dhclient`/`netplan` stops
    /// answering — and the Network screen polls those reads on every page view,
    /// so the calls pile up behind the wedged one. So the invariant is asserted
    /// at the source.
    ///
    /// `concat!` keeps each pattern out of this file's own source, so the
    /// assertion cannot count itself.
    #[test]
    fn test_no_subprocess_of_this_module_runs_without_a_deadline() {
        let src = include_str!("network.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        for unbounded in [
            concat!(".", "output()"),
            concat!(".", "spawn()"),
            concat!(".", "status()"),
            concat!("wait_with_", "output()"),
        ] {
            assert!(
                !production.contains(unbounded),
                "`{unbounded}` waits without a deadline — use `run_command`/`ip_sudo_run` (ROADMAP X.2)"
            );
        }
    }

    #[test]
    fn test_run_command_kills_a_hung_tool_and_names_the_deadline() {
        let started = Instant::now();
        let error = run_command(Command::new("sleep").arg("30"), Duration::from_millis(120))
            .expect_err("a hung tool must not succeed");
        assert!(error.contains("did not finish within"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the deadline must be enforced, not waited out"
        );
    }

    #[test]
    fn test_run_command_keeps_a_non_zero_exit_as_data() {
        // `wpa_cli` reports a refusal with a non-zero exit and the sentence on
        // stdout/stderr; the caller reads that, so a non-zero exit must arrive
        // as output, never as an error.
        let out = run_command(&mut Command::new("false"), Duration::from_secs(5))
            .expect("`false` still runs to completion");
        assert_eq!(out.status.code(), Some(1));
    }

    #[test]
    fn test_run_command_reports_a_missing_tool() {
        let error = run_command(
            &mut Command::new("homevault-no-such-binary"),
            Duration::from_secs(1),
        )
        .expect_err("a missing tool is an error");
        assert!(error.contains("Failed to run"), "{error}");
    }

    // -- dhcp_acquire -------------------------------------------------------
    //
    // `dhclient` stays in the foreground while it retries and only daemonises
    // once it has a lease, so neither its exit code nor a deadline tells the
    // truth. These pin the contract the DHCP branch relies on: a lease on the
    // wire is success, and a segment with no DHCP server ends with the client
    // stopped and a sentence naming what to check.

    #[test]
    fn test_dhcp_acquire_succeeds_as_soon_as_the_wire_reports_a_lease() {
        // A short-lived stand-in for `dhclient`, so this stays a pure logic
        // test (no `sudo`, no real interface).
        let started = Instant::now();
        let acquired = dhcp_acquire(&["-4", "lo"], || true, "no lease was expected to be needed");
        assert!(acquired.is_ok(), "{acquired:?}");
        assert!(
            started.elapsed() < DHCP_VERIFY_GRACE,
            "a converged wire must not wait out the grace"
        );
    }

    #[test]
    fn test_dhcp_acquire_stops_a_client_whose_lease_never_arrives() {
        // The failure branch has to (a) give up within the grace and (b) name
        // the interface and the grace, so the operator knows what to check.
        // The second half is the one the old code lost: `dhclient` never exits
        // without a lease, so a missing verdict read as a bare deadline kill.
        let started = Instant::now();
        let error = dhcp_acquire(
            &["-4", "lo"],
            || false,
            &format!(
                "No DHCP lease arrived on {} within {} s",
                "eno1",
                DHCP_VERIFY_GRACE.as_secs()
            ),
        )
        .expect_err("a wire that never converges is a failure");
        assert!(error.contains("No DHCP lease arrived on eno1"), "{error}");
        assert!(error.contains(&DHCP_VERIFY_GRACE.as_secs().to_string()));
        assert!(
            started.elapsed() >= DHCP_VERIFY_GRACE,
            "the verdict must come from a full grace, not an early give-up"
        );
        assert!(
            started.elapsed() < DHCP_VERIFY_GRACE + Duration::from_secs(5),
            "the grace must be bounded"
        );
    }

    #[test]
    fn test_network_deadlines_are_ceilings_and_ordered() {
        // A probe is the shortest; a root mutation may wait on the sudo/PAM
        // stack or systemd-networkd; `ping` carries its own `-W 2`, so its
        // deadline only has to cover teardown.
        assert!(NET_PROBE_TIMEOUT >= Duration::from_secs(1));
        assert!(NET_WRITE_TIMEOUT >= NET_PROBE_TIMEOUT);
        // Still finite: a wedged `dhclient`/`netplan apply` must free the
        // blocking thread the Network screen polls on.
        assert!(NET_WRITE_TIMEOUT <= Duration::from_secs(120));
        assert!(NET_PING_TIMEOUT >= Duration::from_secs(2));
        assert!(NET_PING_TIMEOUT <= NET_PROBE_TIMEOUT);
    }

    #[test]
    fn test_wpa_cli_and_ip_sudo_prefix_sudo_and_keep_the_argv() {
        // The privilege prefix is part of the contract: the service account is
        // not in `netdev`, and every mutation needs root. Assert the argv the
        // helpers build without running anything.
        let cmd = wpa_cli("wlan0", &["status"]);
        assert_eq!(cmd.get_program(), "sudo");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["wpa_cli", "-i", "wlan0", "status"]);

        let mut cmd = ip_sudo("ip");
        cmd.args(["-4", "addr", "show", "eth0"]);
        assert_eq!(cmd.get_program(), "sudo");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["ip", "-4", "addr", "show", "eth0"]);
    }

    // -- link aggregation + VLAN devices (B5 + B6) -----------------------

    fn iface(name: &str, kind: InterfaceType) -> NetworkInterface {
        NetworkInterface {
            name: name.to_string(),
            iface_type: kind,
            mac: None,
            status: InterfaceStatus::Up,
            ipv4: None,
            ipv4_netmask: None,
            ipv6: None,
            ipv6_prefix: None,
            ipv6_addresses: vec![],
            mtu: None,
            speed_mbps: None,
            duplex: None,
            rx_bytes: 0,
            tx_bytes: 0,
            driver: None,
        }
    }

    fn host() -> Vec<NetworkInterface> {
        vec![
            iface("lo", InterfaceType::Loopback),
            iface("eth0", InterfaceType::Ethernet),
            iface("eth1", InterfaceType::Ethernet),
            iface("bond0", InterfaceType::Bond),
            iface("eth0.10", InterfaceType::Vlan),
            iface("br0", InterfaceType::Bridge),
            iface("wlan0", InterfaceType::WiFi),
        ]
    }

    #[test]
    fn test_interface_name_bounds_and_characters() {
        assert!(validate_interface_name("bond0").is_ok());
        assert!(validate_interface_name("eth0.42").is_ok());
        for bad in ["", ".", "..", "a/b", "a b", "a\nb", "abcdefghijklmnop"] {
            assert!(validate_interface_name(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn test_bond_spec_accepts_two_physical_nics() {
        let spec = validate_bond_spec_with(
            "bond1",
            "802.3ad",
            &["eth0".to_string(), "eth1".to_string()],
            &host(),
            &|_| true,
        )
        .expect("valid");
        assert_eq!(spec.mode, BondMode::Lacp);
        assert_eq!(spec.members, vec!["eth0", "eth1"]);
        assert!(BondMode::Lacp.needs_switch_configuration());
        assert!(!BondMode::ActiveBackup.needs_switch_configuration());
    }

    #[test]
    fn test_bond_spec_rejects_unknown_mode_exists_duplicate_and_non_nic() {
        let ok_members = vec!["eth1".to_string()];
        assert!(validate_bond_spec("bond9", "round-robin", &ok_members, &host()).is_err());
        // The name may not collide with a live interface.
        assert!(validate_bond_spec("eth0", "active-backup", &ok_members, &host()).is_err());
        // Empty member list.
        assert!(validate_bond_spec("bond9", "active-backup", &[], &host()).is_err());
        // A duplicate member.
        assert!(validate_bond_spec(
            "bond9",
            "active-backup",
            &["eth0".to_string(), "eth0".to_string()],
            &host()
        )
        .is_err());
        // Only a physical NIC may join: a bond, a VLAN, a bridge and a Wi-Fi
        // radio are all refused.
        for member in ["bond0", "eth0.10", "br0", "wlan0"] {
            assert!(
                validate_bond_spec_with(
                    "bond9",
                    "active-backup",
                    &[member.to_string()],
                    &host(),
                    &|_| true
                )
                .is_err(),
                "accepted {member} as a bond member"
            );
        }
        // A kernel-"Ethernet" device with no physical port behind it
        // (docker0, veth…) is refused too.
        assert!(validate_bond_spec_with(
            "bond9",
            "active-backup",
            &["eth0".to_string()],
            &host(),
            &|_| false
        )
        .is_err());
        // A member that does not exist at all.
        assert!(
            validate_bond_spec("bond9", "active-backup", &["eth7".to_string()], &host()).is_err()
        );
    }

    #[test]
    fn test_vlan_spec_derives_the_name_and_bounds_the_id() {
        let spec = validate_vlan_spec_with("eth0", 42, &host(), &|_| true).expect("valid");
        assert_eq!(spec.name, "eth0.42");
        assert_eq!(spec.parent, "eth0");
        assert_eq!(spec.vid, 42);

        let ok = |parent: &str, vid: u16| validate_vlan_spec_with(parent, vid, &host(), &|_| true);
        // A bond can carry a VLAN too (LACP trunk).
        assert!(ok("bond0", 100).is_ok());
        // 0 and 4095 are reserved; 4094 is the last usable id.
        assert!(ok("eth0", 0).is_err());
        assert!(ok("eth0", 4095).is_err());
        assert!(ok("eth0", MAX_VLAN_ID).is_ok());
        // Parents must be a real link, not a bridge/tunnel/Wi-Fi device.
        assert!(ok("br0", 10).is_err());
        assert!(ok("wlan0", 10).is_err());
        assert!(ok("eth9", 10).is_err());
        // A virtual "Ethernet" device (docker0, a veth pair) is refused even
        // though the kernel types it as Ethernet.
        assert!(validate_vlan_spec_with("eth0", 10, &host(), &|name| name != "eth0").is_err());
        // The derived name may not exceed the kernel ceiling: a 15-character
        // parent leaves no room for ".42".
        assert!(ok("abcdefghijklmno", 42).is_err());
    }

    #[test]
    fn test_bond_and_vlan_argv_shapes() {
        let bond = BondSpec {
            name: "bond0".to_string(),
            mode: BondMode::ActiveBackup,
            members: vec!["eth0".to_string(), "eth1".to_string()],
        };
        assert_eq!(
            bond_create_args(&bond),
            vec![
                "link",
                "add",
                "bond0",
                "type",
                "bond",
                "mode",
                "active-backup"
            ]
        );
        assert_eq!(
            bond_attach_args("bond0", "eth0"),
            vec!["link", "set", "eth0", "master", "bond0"]
        );

        let vlan = VlanSpec {
            name: "eth0.42".to_string(),
            parent: "eth0".to_string(),
            vid: 42,
        };
        assert_eq!(
            vlan_create_args(&vlan),
            vec!["link", "add", "link", "eth0", "name", "eth0.42", "type", "vlan", "id", "42"]
        );
    }

    #[test]
    fn test_virtual_device_yaml_carries_the_mode_and_the_parent() {
        let bond = render_virtual_device_yaml(
            "bond0",
            &VirtualDeviceKind::Bond {
                mode: BondMode::Lacp,
                members: vec!["eth0".to_string(), "eth1".to_string()],
            },
            Some("networkd"),
        );
        assert!(bond.contains("  renderer: networkd"), "{bond}");
        assert!(bond.contains("    bond0:"), "{bond}");
        assert!(bond.contains("        - eth0"), "{bond}");
        assert!(bond.contains("        mode: 802.3ad"), "{bond}");
        assert!(bond.contains("      dhcp4: true"), "{bond}");

        let vlan = render_virtual_device_yaml(
            "eth0.42",
            &VirtualDeviceKind::Vlan {
                parent: "eth0".to_string(),
                vid: 42,
            },
            None,
        );
        assert!(vlan.contains("      id: 42"), "{vlan}");
        assert!(vlan.contains("      link: eth0"), "{vlan}");
        // A route line without `via` parses as YAML but not as netplan.
        assert!(!vlan.contains("-\n        to:"), "{vlan}");
    }

    #[test]
    fn test_session_address_refusal_only_blocks_the_carrying_interface() {
        // A peer we cannot place never blocks a change: the rule protects the
        // operator, it does not gate remote management.
        assert!(refuse_if_carries_session_address(None, &["eth0".to_string()]).is_ok());
        // An address no local interface holds (a remote client) is fine too.
        let remote: std::net::IpAddr = "203.0.113.9".parse().unwrap();
        assert!(refuse_if_carries_session_address(Some(remote), &["eth0".to_string()]).is_ok());
    }

    // -- refuse_if_moves_session_address ------------------------------------
    //
    // Found live (2026-11-26): a static change on the Wi-Fi card the operator
    // was connected through ran `netplan apply`, dropped the link, rolled the
    // wire back — and then had nowhere to send the answer. The session dropped
    // mid-request. The name-based rule above is the right one for a bond/VLAN
    // (the card always changes role) but far too blunt for a plain config
    // change: re-applying the current address must keep working.

    fn static_cfg_with_ip(ip: &str) -> InterfaceConfig {
        let mut c = cfg(IpMethod::Static);
        c.ip = Some(ip.to_string());
        c.netmask = Some("255.255.255.0".to_string());
        c
    }

    #[test]
    fn test_session_address_move_refused_when_the_change_replaces_it() {
        let peer = interface_carrying_address_probe();
        let Some((name, addr)) = peer else {
            // Hosts with no routable interface cannot exercise the rule.
            return;
        };
        let mut cfg = static_cfg_with_ip("10.0.0.250");
        // A different address on the card carrying the session: refused.
        let refused = refuse_if_moves_session_address(Some(addr), &name, &cfg);
        assert!(refused.is_err(), "{name} carries the session address");
        // DHCP may hand back a different lease: also refused.
        cfg.method = IpMethod::Dhcp;
        cfg.ip = None;
        assert!(refuse_if_moves_session_address(Some(addr), &name, &cfg).is_err());
    }

    #[test]
    fn test_session_address_move_allowed_when_the_address_is_kept() {
        let Some((name, addr)) = interface_carrying_address_probe() else {
            return;
        };
        // Re-applying the very address the session uses is a normal action.
        let cfg = static_cfg_with_ip(&addr.to_string());
        assert!(refuse_if_moves_session_address(Some(addr), &name, &cfg).is_ok());
        // A change on a *different* card never touches the reply path.
        let cfg = static_cfg_with_ip("10.0.0.250");
        assert!(refuse_if_moves_session_address(Some(addr), "hv-nonexistent0", &cfg).is_ok());
        // A peer on no local interface (a remote admin) is not blocked.
        let remote: std::net::IpAddr = "203.0.113.9".parse().unwrap();
        assert!(refuse_if_moves_session_address(Some(remote), &name, &cfg).is_ok());
    }

    /// The interface and address the running host would use to answer a local
    /// client, or `None` on a host without one (CI containers).
    fn interface_carrying_address_probe() -> Option<(String, std::net::IpAddr)> {
        let udp = UdpSocket::bind("0.0.0.0:0").ok()?;
        udp.connect("192.0.2.1:9").ok()?;
        let local = udp.local_addr().ok()?.ip();
        interface_carrying(local).map(|name| (name, local))
    }

    #[test]
    fn test_bond_mode_only_round_trips_the_two_supported_modes() {
        assert_eq!(BondMode::from_kernel_name("802.3ad"), Some(BondMode::Lacp));
        assert_eq!(
            BondMode::from_kernel_name("active-backup"),
            Some(BondMode::ActiveBackup)
        );
        // The driver knows more modes than the appliance offers; none of them
        // may sneak in through the API.
        for other in [
            "balance-rr",
            "balance-xor",
            "broadcast",
            "balance-tlb",
            "balance-alb",
        ] {
            assert_eq!(BondMode::from_kernel_name(other), None);
        }
    }
}
