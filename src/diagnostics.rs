/* =============================================================================
 * File          : diagnostics.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   Local diagnostic bundle (FIAB-21): version, health, scheduler health,
 *   host/storage state, the redacted settings document and a bounded journal
 *   excerpt, in one JSON file the administrator downloads. Nothing is sent
 *   anywhere, and no credential-shaped value is included.
 *
 * Dependencies:
 *   - serde_json, crate::health, crate::scheduler_supervisor,
 *     crate::settings_persistence, crate::utils::process
 *
 * Usage:
 *   `GET /api/settings/diagnostics` (admin); see docs/guides/health.md.
 * =============================================================================
 */

//! Local diagnostic bundle, never uploaded (FIAB-21).

use std::process::Command;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::handlers::AppState;
use crate::health::HealthService;
use crate::utils::process::run_timed;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const JOURNAL_LINES: &str = "300";

/// Build the bundle. Every command is bounded; a missing tool or a refusal is
/// reported as `null` for that section rather than failing the whole bundle.
pub async fn build(state: &std::sync::Arc<AppState>) -> Value {
    let health = match HealthService::run_all_checks(state.db.pool().as_ref()).await {
        Ok(health) => serde_json::to_value(health).unwrap_or(Value::Null),
        Err(error) => json!({ "error": error.to_string() }),
    };

    let settings = crate::settings_persistence::export_settings()
        .and_then(|json| serde_json::from_str::<Value>(&json).ok())
        .map(|value| strip_secrets(&value))
        .unwrap_or(Value::Null);

    let journal = run(Command::new("journalctl").args([
        "-u",
        "homevault",
        "-n",
        JOURNAL_LINES,
        "--no-pager",
        "--output=short-iso",
    ]))
    .map(|text| redact(&text));

    let hostname = run(&mut Command::new("hostname"));
    let kernel = run(Command::new("uname").arg("-a"));
    let lsblk = run(Command::new("lsblk").args([
        "-J",
        "-o",
        "NAME,SIZE,TYPE,FSTYPE,MOUNTPOINTS,MODEL,SERIAL",
    ]));
    let zpool_status = run(Command::new("zpool").args(["status", "-x"]));
    let mdadm_scan = run(Command::new("mdadm").args(["--detail", "--scan"]));
    let df = run(Command::new("df").args(["-h", "-x", "tmpfs", "-x", "devtmpfs"]));

    json!({
        "format": "homevault-diagnostics-1",
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "host": {
            "hostname": hostname,
            "kernel": kernel,
            "uptime": uptime(),
            "os_release": os_release(),
            "isolation": crate::isolation::read(),
        },
        "health": health,
        "schedulers": crate::scheduler_supervisor::snapshot(),
        "storage": {
            "lsblk": lsblk,
            "zpool_status": zpool_status,
            "mdadm_scan": mdadm_scan,
            "df": df,
        },
        "settings": settings,
        "journal": journal,
        "notices": {
            "local_only": true,
            "secrets_removed": true,
        },
    })
}

fn run(cmd: &mut Command) -> Option<String> {
    match run_timed(cmd, COMMAND_TIMEOUT) {
        Ok(output) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            (!stderr.is_empty()).then(|| redact(&stderr))
        }
        Err(_) => None,
    }
}

fn uptime() -> Option<f64> {
    std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn os_release() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    text.lines()
        .find(|line| line.starts_with("PRETTY_NAME="))
        .map(|line| {
            line.trim_start_matches("PRETTY_NAME=")
                .trim_matches('"')
                .to_string()
        })
}

/// Remove credential-shaped keys from the settings document, recursively.
fn strip_secrets(value: &Value) -> Value {
    const FORBIDDEN: &[&str] = &[
        "password",
        "passphrase",
        "token",
        "secret",
        "key",
        "credential",
        "webhook_url",
        "dns_api_token",
        "api_key",
    ];
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, child) in map {
                let lower = key.to_ascii_lowercase();
                if FORBIDDEN.iter().any(|needle| lower.contains(needle)) {
                    out.insert(key.clone(), json!("[redacted]"));
                } else {
                    out.insert(key.clone(), strip_secrets(child));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(strip_secrets).collect()),
        other => other.clone(),
    }
}

/// Redact whole lines that mention a credential. Conservative on purpose: a
/// diagnostic bundle may not contain a secret even when the line is harmless.
fn redact(text: &str) -> String {
    const NEEDLES: &[&str] = &[
        "password",
        "passphrase",
        "token",
        "secret",
        "authorization",
        "csrf",
        "api_key",
        "api-key",
        "private key",
    ];
    text.lines()
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            if NEEDLES.iter().any(|needle| lower.contains(needle)) {
                "[redacted: credential-shaped line]".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
