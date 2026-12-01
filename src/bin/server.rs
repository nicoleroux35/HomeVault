/* =============================================================================
 * File          : server.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 28/09/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Binary entry point: starts the Tokio runtime and launches the async
 *   server (web::run), exiting non-zero on failure.
 *
 * Dependencies:
 *   - tokio (>= 1.52)
 *
 * Usage:
 *   `cargo run --bin server` / the homevault systemd unit.
 * =============================================================================
 */

use std::error::Error;

/// Entry point — starts the Tokio runtime and launches the async server.
fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    // `--version` is the update chain's smoke test (P2-8): the installer runs
    // the staged binary before swapping it in, and the running server exposes
    // the same string in Settings. Keep the format stable — `homevault X.Y.Z`
    // — because `installer/install.sh` parses the last word.
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("--version") | Some("-V")
    ) {
        println!("homevault {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    // Installer hook for the optional non-root deployment (`HV_SERVICE_USER=
    // homevault`): the installer runs this as root *before* starting the
    // unprivileged unit, so the service account gets the scoped sudoers file
    // it needs without ever holding root itself. Idempotent and safe to run
    // again on upgrade.
    if std::env::args().nth(1).as_deref() == Some("--install-sudoers") {
        homevault::setup::SetupService::install_sudoers()?;
        println!("HomeVault sudoers file written to /etc/sudoers.d/homevault");
        return Ok(());
    }

    // Update engine (P2-8, UI half): the root-owned `homevault-update.service`
    // runs exactly this argv. It reads `data/updates/request.json`, runs the
    // installer engine with the signed manifest, and records the outcome. A
    // failure exits non-zero so `systemctl status` tells the truth.
    if std::env::args().nth(1).as_deref() == Some("--update-engine") {
        if let Err(e) = homevault::update_engine::run_engine() {
            eprintln!("Update engine: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    // Bare-metal restore drill (P2-9): a fresh install has no admin session
    // yet, so the Settings route cannot be used before the restore. Reads the
    // database read-only and prints the same report; exit 0 only when the
    // recovery chain is fully verified.
    //
    //   homevault --restore-drill [--data-dir /var/lib/homevault]
    //
    // The optional passphrase for an encrypted archive comes from
    // HV_BACKUP_PASSPHRASE, never from argv (shell history).
    if std::env::args().nth(1).as_deref() == Some("--restore-drill") {
        let mut base = homevault::config::paths::base_dir();
        let mut args = std::env::args().skip(2);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--data-dir" => {
                    base = args
                        .next()
                        .map(std::path::PathBuf::from)
                        .ok_or("--data-dir needs a path")?;
                }
                other => return Err(format!("unknown option for --restore-drill: {other}").into()),
            }
        }
        let passphrase = std::env::var("HV_BACKUP_PASSPHRASE").ok();
        let rt = tokio::runtime::Runtime::new()?;
        let report = rt.block_on(homevault::restore_drill::run_offline(
            &base,
            passphrase.as_deref().filter(|value| !value.is_empty()),
        ))?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        if !report.ready {
            std::process::exit(1);
        }
        return Ok(());
    }

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        // Propagate the failure instead of swallowing it: a refused start (for
        // example "the database was written by a newer HomeVault") must exit
        // non-zero, otherwise systemd's `Restart=on-failure` cannot tell the
        // difference and an operator sees a clean exit on a server that never
        // came up.
        if let Err(e) = homevault::web::run().await {
            eprintln!("Server error: {}", e);
            return Err(e);
        }
        Ok(())
    })
}
