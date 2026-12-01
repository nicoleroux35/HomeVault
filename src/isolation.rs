/* =============================================================================
 * File          : isolation.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   Reports the process-isolation posture (P2-7): the effective UID of the
 *   running service, its AppArmor profile mode, and the systemd hardening
 *   directives that are actually active. Read-only and bounded; used by the
 *   Security Advisor and the diagnostic bundle so the field validation has a
 *   machine-readable answer instead of a manual checklist.
 *
 * Dependencies:
 *   - crate::utils::process (bounded systemctl probe)
 *
 * Usage:
 *   `crate::isolation::read()`; see docs/guides/security.md.
 * =============================================================================
 */

//! Process-isolation posture (P2-7).

use serde::Serialize;
use std::process::Command;
use std::time::Duration;

use crate::utils::process::run_timed;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const APPARMOR_PROFILES: &str = "/sys/kernel/security/apparmor/profiles";

/// The AppArmor mode of the `homevault` profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AppArmorMode {
    Enforce,
    Complain,
    Absent,
    Unknown,
}

impl AppArmorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Complain => "complain",
            Self::Absent => "absent",
            Self::Unknown => "unknown",
        }
    }
}

/// What the host reports about the running service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcessIsolation {
    /// Effective UID (`0` = root).
    pub uid: u32,
    pub apparmor: AppArmorMode,
    /// `systemctl show -p NoNewPrivileges`, when the unit is readable.
    pub no_new_privs: Option<bool>,
    /// `systemctl show -p ProtectSystem`, when the unit is readable.
    pub protect_system: Option<String>,
}

/// Read the posture. Every probe degrades to `None`/`Unknown` instead of
/// failing the caller.
pub fn read() -> ProcessIsolation {
    let uid = effective_uid();
    ProcessIsolation {
        uid,
        apparmor: apparmor_mode(),
        no_new_privs: systemd_bool("NoNewPrivileges"),
        protect_system: systemd_value("ProtectSystem"),
    }
}

fn effective_uid() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().nth(1)?.parse().ok()
            })
        })
        .unwrap_or(0)
}

fn apparmor_mode() -> AppArmorMode {
    let Ok(profiles) = std::fs::read_to_string(APPARMOR_PROFILES) else {
        return AppArmorMode::Absent;
    };
    let Some(line) = profiles.lines().find(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|name| name == "homevault")
    }) else {
        return AppArmorMode::Absent;
    };
    if line.contains("(enforce)") {
        AppArmorMode::Enforce
    } else if line.contains("(complain)") {
        AppArmorMode::Complain
    } else {
        AppArmorMode::Unknown
    }
}

fn systemd_value(property: &str) -> Option<String> {
    let output = run_timed(
        Command::new("systemctl").args(["show", "homevault", "-p", property]),
        PROBE_TIMEOUT,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{property}=")))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn systemd_bool(property: &str) -> Option<bool> {
    match systemd_value(property)?.as_str() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}
