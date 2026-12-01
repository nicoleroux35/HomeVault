# Architecture Overview

HomeVault is a single Axum HTTP server that serves both a JSON API (under `/api`)
and the compiled Svelte SPA (static files + SPA fallback to `index.html`).
There is no separate API process.

## Components

- **Backend**: Rust, Axum web framework, SQLx with an embedded SQLite database.
  Source in `src/`.
- **Frontend**: Svelte 5 (runes) + TypeScript, Vite build, output to `static/dist`.
  Source in `frontend/src/`.
- **Database**: SQLite file at `data/homevault.db` (path from
  `config::paths::database_path()`). Migrations in `sqlx/migrations/` are applied
  automatically at startup (`Database::run_migrations` in
  `src/storage/database.rs`, `pub async fn run_migrations`).

## Request flow

```
Browser (Svelte SPA)
  → fetch('/api/...', { headers: { 'X-Session-Token', 'X-CSRF-Token' } })
  → Axum Router (src/web/mod.rs create_app)
       → handler (src/handlers/*)
       → storage/repo layer (src/storage/*) or service (src/*.rs)
       → SQLite (sqlx pool in AppState)
  ← JSON { success, data | error }
```

## Build & run

### Backend

```bash
# from project root
cargo build                 # debug build
cargo run --bin homevault   # binary defined in Cargo.toml [[bin]], src/bin/server.rs
cargo build --release
```

The server reads configuration from `config::Settings::load()` (see
[Backend Structure](./BACKEND.md) → configuration). The listening port comes from
`settings.port` and defaults to `0.0.0.0:<port>` (`src/web/mod.rs`, `run()` —
grep for `0.0.0.0:`).

Required OS tooling (used by various handlers, not needed to boot):
`restic`, `mdadm`, `rclone`, `aria2c`, `docker`, `syncthing`, `ddrescue`,
`testdisk`, `photorec`, `smartctl`/`lsblk`.

### Frontend

```bash
cd frontend
npm install
npm run dev        # Vite dev server (HMR), proxies /api to backend
npm run build      # production build into static/dist
npm run check      # svelte-check (type checking)
```

**Build gotcha — the frontend and i18n are baked into the binary.**
`src/handlers/spa.rs` does `include_dir!("static")` and `src/i18n.rs` does
`include_str!("i18n/*.toml")`. Neither macro emits a `cargo:rerun-if-changed`,
so after a frontend-only rebuild (`npm run build`) or a `.toml` edit, a plain
`cargo build` is a no-op and the stale bundle stays embedded. Force it:
`touch src/handlers/spa.rs` (frontend) / `touch src/i18n.rs` (i18n) before
`cargo build --release`. This covers the pre-compressed `.br` / `.gz` siblings
too — they are written by `npm run build` (npm `postbuild`) *after* the last
`cargo build` may have embedded `static/`, so a non-clean release build can
silently ship uncompressed assets. `installer/install.sh --package` builds
from clean, so releases are unaffected.

### First run

1. Start the backend (`cargo run --bin homevault`).
2. Open the app in a browser. On first run the **Setup Wizard** is shown
   (backend reports `is_first_run` from `GET /api/auth/setup-status`).
3. Create the administrator account; subsequent logins use the Login page.

## Background tasks

Loops spawned in `run()` (`src/web/mod.rs`; line numbers drift, grep for
`tokio::spawn`):

- **Ransomware watcher** (`ransomware_watcher::run_watcher_loop`) — honeypot/
  mass-file-op detection, debounced per protected path; reconfigured live via
  `ransomware_watch_tx`.
- **Restic scheduler** (`restic_scheduler::run_scheduler_loop`) — picks up due
  backup schedules, computes next run via `compute_next_run`; a failed run still
  reschedules and marks the job `failed`.
- **Cache mover scheduler** (`cache_scheduler::run_scheduler_loop`).
- **Antivirus scheduler** (`antivirus_scheduler::run_scheduler_loop`).
- **Journal cleanup scheduler** (`journal_cleanup_scheduler`) — day-interval
  event-log retention; default **on / 90 days** (privacy by default). The first
  tick fires immediately: it must only *persist a baseline*, never clean, when
  there is no prior `last_cleanup_at` row.
- **Scheduled tasks engine** (`scheduled_tasks_scheduler::run_scheduler_loop`)
  — the generic cron loop (30 s poll): executes validated tasks by type
  (`command` no-shell, `snapshot`, `smart_test`, `power`) and records runs;
  see [guides/scheduled-tasks.md](./guides/scheduled-tasks.md).
- **Snapshot scheduler** (`snapshot_scheduler::run_scheduler_loop`) — creates
  due pool snapshots and GFS-prunes only its own `{prefix}-…` names; see
  [guides/snapshots.md](./guides/snapshots.md).
- **Metrics collector** (`metrics::run_collector_loop`) — one sample per
  minute (CPU deltas from /proc/stat, meminfo, loadavg, /proc/net/dev,
  thermal zones) into `metric_samples`, 8-day retention pruned per tick.
  Every series is nullable: a read that fails is a gap (`NULL`), never a
  `0.0`, and throughput divides by the real elapsed time between two reads;
  see [guides/metrics.md](./guides/metrics.md).
- **Notification engine** (`notification_engine::run_notification_loop`) —
  polls every 60s, turns health-check transitions and restic job results into
  `notifications` rows (in-memory dedup), optionally emailed/webhooked; also runs
  the every-6h Docker-app-update check (`check_app_updates`).
- **Database backup scheduler** (`db_backup::DbBackupService::run_scheduler_loop`)
  — every 15 min: takes a `VACUUM INTO` snapshot when the newest one is older
  than the configured interval, then folds the WAL back
  (`PRAGMA wal_checkpoint(TRUNCATE)`) so `-wal` cannot grow unbounded. See
  [guides/backup-restic.md](./guides/backup-restic.md) → *HomeVault's own
  database*.

**Quota activation on boot** (`quota::QuotaService::activate_all`, one
`tokio::spawn` in `run()`): runs `sudo -n quotaon -aug` once so a reboot cannot
silently turn per-user home-directory enforcement off while the stored limits
still say otherwise. Failure is logged at debug level (a host with no
quota-enabled mount is the normal case). See [guides/quotas.md](./guides/quotas.md).

**Terminal PTY cleanup**: on graceful shutdown the `shutdown_signal` handler
calls `pty_manager.cleanup_all()` so shells never outlive the server
(`src/web/mod.rs`, `shutdown_signal` at the bottom of the file).

## Database lifecycle

Startup order in `run()` (`src/web/mod.rs`), and why each step is there:

1. **Open** the pool (`Database::new` — WAL, `busy_timeout`, foreign keys).
2. **Schema guard** — `run_migrations` compares `app_meta.schema_version` with
   the highest migration embedded in the binary and **refuses to start** when
   the file is newer (`DbError::SchemaTooNew`). Migrations are append-only and
   never reverted, so an older binary would otherwise run happily and then fail
   on the first query expecting a column it does not know about.
   `src/bin/server.rs` propagates that error, so the process exits **non-zero**
   and systemd's `Restart=on-failure` sees it.
   An **unreadable** `app_meta` (corruption) is deliberately *not* an error:
   the guard treats it as "version unknown" and lets the appliance start, so an
   operator can reach it and restore a snapshot. The damage is reported by the
   integrity check on the next line. Without this, a single damaged page in
   `app_meta` refused the whole startup — the opposite of the intent.
3. **Pre-migration snapshot** — when pending migrations exist, a
   `homevault-…pre-migration.db` snapshot is written before anything is applied,
   so an upgrade always has a rollback point.
4. **Apply + record** — migrations run, then `record_schema_version` stores the
   new version and the release that brought it there.
5. **Integrity check** — `PRAGMA quick_check(1)`; a damaged file is logged and
   surfaced through `GET /api/health/ready` (503), but the appliance still
   starts — a degraded server that can export its data beats one that refuses
   to boot.
6. **Startup snapshot** — when due, before the HTTP listener comes up.

## Middleware / cross-cutting

- CORS: permissive `Any` (dev convenience) in `src/web/mod.rs` (grep for
  `CorsLayer::new`).
- `RequestBodyLimitLayer`: 10 GiB (`src/web/mod.rs`, grep for
  `RequestBodyLimitLayer::new`).
- CSRF protection: `middleware::csrf` — the SPA sends `X-CSRF-Token`.
- Versioned client/server contract: `middleware::contract` rejects an
  explicit `X-HomeVault-Contract` mismatch on `/api/*` with **426 Upgrade
  Required** (`/api/meta` exempt); the SPA sends the header on every request
  and shows a reload banner on a 426. See "Versioned client/server contract"
  below.
- Rate limiting: admin rate limiter 10 ops/min.
- `security_headers` middleware in `src/middleware/`. HSTS is
  emitted only when the built-in HTTPS listener is active
  (`crate::tls::tls_active()`).
- `middleware::https_redirect` — added to the **HTTP** router only when the
  admin has enabled TLS + the redirect toggle; 301s non-loopback plain-HTTP
  requests to HTTPS.

## TLS / HTTPS

The server is plain HTTP on `PORT` (8080) by default. Built-in HTTPS is
**opt-in and additive** (`TLS_ENABLED` / Settings > Security): `web::run()`
also binds an `axum_server` TLS listener on `HTTPS_PORT` (8443) serving the
same router, with a HomeVault-generated self-signed certificate or an
admin-supplied PEM pair. Applies at startup (restart to change). TLS failure is
logged, never fatal. Fronting HomeVault with an external reverse proxy that
terminates TLS is still supported. Full detail: [guides/tls.md](./guides/tls.md).

## SPA serving

`create_app` merges a `spa` router that serves `/manifest.json`, favicon,
`/sw.js`, the bundles/fonts/wallpapers, and a `fallback` to `serve_spa`. Static assets come from the
`include_dir!`-embedded `static/` tree (`spa::STATIC_DIR`). Wallpapers are
**bundled** — `frontend/public/wallpapers/hv-NN.webp` are copied into
`static/dist/` by `vite build` and served by `spa::serve_wallpapers_file` on
`GET /wallpapers/{*path}`, which **must stay registered before** the `serve_spa`
fallback or images resolve to `index.html`. The old upload-your-own-wallpaper
feature (`handlers/wallpapers.rs`, `/api/wallpapers*`, `config::paths::wallpapers_dir()`,
the `user_wallpapers` table) was removed 2026-09-04 — see
[guides/wallpapers.md](./guides/wallpapers.md).

### Asset caching, validators and pre-compression (`spa.rs`)

`spa::build_assets()` walks the embedded tree once (lazily) into a
`path → Asset` table, so a request costs one hash lookup. Two things are
derived per file and matter for correctness:

- **`ETag`** — a truncated SHA-256 of the *identity* bytes, with a `-br` /
  `-gz` suffix per content coding. Without a validator a browser can never
  issue `If-None-Match`, so before this change `/wallpapers/*.webp` (several
  MB) were re-downloaded on every visit. `spa` now answers
  a matching `If-None-Match` with `304` and no body. Keep the per-coding ETags
  distinct: a cache holding the identity body must not validate a `br`
  request.
- **`Cache-Control`**, chosen per route (there is deliberately **no** blanket
  layer in `create_app` — one applied after the merges would also pin API
  responses and `index.html` for a year):
  - `CACHE_IMMUTABLE` (`public, max-age=31536000, immutable`) for
    `/assets/*`, `/fonts/*` (content-hashed by Vite), `/wallpapers/*` and
    `/static/*` (release-scoped, hand-authored).
  - none for `serve_dist_file` (`/manifest.json`, `/favicon.svg`, `/sw.js`) and
    none for `serve_spa` (`index.html`): a stale `index.html` or `sw.js` would
    strand an upgraded client on the previous release.
  - **The service worker honours the same rule** (2026-11-22):
    `frontend/public/sw.js` answers a navigation (`request.mode ===
    'navigate'`, or an `Accept: text/html` request) **network-first**, and only
    falls back to the cache when the network fails. It used to serve every
    same-origin GET cache-first, so the cached document kept pinning an open
    tab to the build that wrote it: after an upgrade the old shell asked for
    content-hashed chunks the new binary no longer embeds, every app window
    that was not already open failed with "this window could not be loaded",
    and a reload returned the same cached shell. The cache names carry
    `SW_VERSION` (`homevault-*-v2`), so `activate` drops every previous cache
    and a client that hit this recovers instead of keeping the poisoned
    entries. Guards: `handlers::spa::tests::the_service_worker_never_serves_the_document_cache_first`
    and `…_cache_names_carry_a_version` read the shipped source, because no
    browser test drives a worker's cache policy.

**Pre-compressed variants.** `frontend/scripts/precompress-dist.mjs` (npm
`postbuild`, so it runs after every `vite build`) writes a `.br` and a `.gz`
sibling next to each compressible file under `static/dist`. The same
`include_dir!` embeds them, and `spa` serves them when the client's
`Accept-Encoding` allows, setting `Content-Encoding` + `Vary: accept-encoding`.
The `Content-Encoding` header is also what makes
`tower_http::compression::CompressionLayer` skip the response — it never
re-compresses an already-encoded body — so the compressor is now only a
fallback for files that were too small to bother with. Compressed siblings are
never addressable directly (a `.br` path 404s).

## Data directory layout

`{DATA_DIRECTORY}` (default `/var/lib/homevault`):

```
data/            homevault.db (+ -wal, -shm), *.json settings
data/backups/    homevault-YYYYMMDD-HHMMSS.db  (VACUUM INTO snapshots)
compose/         Docker Compose projects (one dir per app)
apps/            persistent data of installed Docker apps
rescue/          file-recovery working data
syncthing/       Syncthing configuration
logs/            HomeVault's own rotating application log
quarantine/      antivirus quarantine
vm/isos/         Virtual Machines install media
```

`data/` and `data/backups/` are what an operator must keep: pointing
`DATA_DIRECTORY` at a persistent volume makes the whole identity — accounts,
setup fingerprint, sessions, snapshots — survive a reinstall of the system disk.

## Deployment model (root by default, optional non-root)

`installer/install.sh` supports two modes, selected with
`HV_SERVICE_USER` (default `root`):

| Mode | Unit | Sudoers | Use |
|------|------|---------|-----|
| `root` (default) | `User=root`, `Group=root` | none | Proven on real appliances: the service manages RAID/ZFS/Samba/Docker and reads every user's files. |
| `homevault` | `User=homevault`, `Group=homevault`, `SupplementaryGroups=docker` | `/etc/sudoers.d/homevault` | The privilege split: the long-running process never holds uid 0. |

Both modes run the same code; every host mutation already goes through
`sudo`, which is a no-op for `root`.

### `HV_SERVICE_USER=homevault`

The installer creates the `homevault` system account (nologin, home
`$DATA_DIR`), adds it to `docker`/`plugdev`/`storage`/`cdrom`, hands it the
state it writes directly (`/etc/homevault*`, `$DATA_DIR` except the
container-owned `apps/*` children, `/home/homevault`), and runs the freshly
extracted binary with `--install-sudoers`. That flag calls
`SetupService::configure_sudoers()`, so the grants have **one source of
truth** (the same renderer the unit tests assert on) and are written while
the installer still has root. The unit then starts unprivileged with
`AmbientCapabilities=CAP_NET_BIND_SERVICE` (a custom privileged `PORT` still
binds) and `HOME=$DATA_DIR`.

The policy is scoped per subcommand, per flag shape and per path (ROADMAP 7.1
and 7.4), so it never grants more than the code actually runs: the
Storage/LUKS block is rendered from `StorageBins`, the VPN,
interface-control, firewall, `mdadm` and read-only diagnostics lines from
`HostBins`, and the home/ACL/removable-media/restic-mount grants from the
`chown`/`chmod`/`setfacl`/`udisksctl`/`mount` lines in the same file. Both
tables are covered by unit tests, so a grant cannot quietly become a bare
binary again. Two residuals are documented rather than fixed, because sudoers
cannot express them: `chpasswd` (it reads stdin) and `kill -TERM <pid>` (the
pid cannot be constrained; the signal is pinned and the pid is validated
numeric by the caller).

**Known limitation:** an unprivileged service cannot read files whose mode
excludes it (a user's `0600` file, a root-only log). Explorer, antivirus and
backup coverage are therefore narrower than in root mode; the root deployment
stays the default for that reason. The non-root mode is the supported way to
make `homevault_admin` (application admin) and `homevault_hostadmin` (host
root) a real boundary.

On a dev box the binary is typically run directly as an unprivileged user
(e.g. `nicolas`), so `sudo`-needing features WARN at startup and degrade
gracefully; that is expected in development.

### Identity & first-run state (2026-10-13)

The administrator accounts and the first-run setup state both live in the
SQLite database at `{DATA_DIRECTORY}/data/homevault.db` (default
`/var/lib/homevault/data`): `users` answers "does an admin exist?" and the
singleton `setup_state` row (migration 037) holds the hardware fingerprint
recorded at setup. There are **no** `.setup_complete`/`.system_hash` marker
files any more. Pointing `DATA_DIRECTORY` at a persistent volume therefore
makes the whole identity survive a reinstall of the system disk. See
[Setup Wizard](./guides/setup-wizard.md).

## Installer — `installer/install.sh`

A **single self-contained file** — the only installer in the repo. Packages,
the systemd unit, the udiskie automount config, the download and the final
verification all live in it; nothing is read from a sibling file (the retired
`homevault.service`, `setup-automount.sh`, `optional-packages.conf` and
packaging `Makefile` were folded in). Meant to be piped onto a fresh machine:

```bash
curl -fsSL https://raw.githubusercontent.com/nicoleroux35/HomeVault/main/installer/install.sh | sudo bash
```

### Entry bootstrap — CLI or double-click (2026-10-19)

The file is the entry point for three invocation styles, normalised before
anything else runs:

| Invocation | stdin | Root | Terminal |
|---|---|---|---|
| `sudo ./install.sh` | terminal | already | yes |
| `curl … \| sudo bash` | **the script itself** | already | yes |
| double-click in a file manager | none | **no** | **no** |

The bootstrap handles the two awkward cases:

1. **No terminal** → re-exec inside a terminal emulator (`x-terminal-emulator`,
   `gnome-terminal`, `konsole`, `xfce4-terminal`, …; `--` for gnome-terminal,
   `-e` otherwise), but only when a graphical session exists — on a headless
   box the plain-text path is used instead.
2. **Not root** → `exec sudo … bash "$HV_SELF" "$@"`. `sudo` resets the
   environment, so the documented `HV_RELEASE_*` knobs are forwarded as
   command-scoped assignments; `sudo -E` is never used (the default sudoers
   policy rejects it).

`HV_INSTALLER_STAGE` (`terminal` → `reexec`) breaks the loop between the two
re-execs, and a second elevation attempt fails loudly rather than looping.
`--package`, `--dry-run` and `--help` are excluded from the whole bootstrap:
none needs root and none may pop a window.

### Kernel stability and host monitoring (P1-28, 2026-11-09)

The installer makes the "survive a fault, then come back" behaviour explicit
instead of relying on distro defaults:

| Piece | Value / rule |
|---|---|
| Unit | `LimitNOFILE=65536`, `TimeoutStopSec=30`, `StartLimitIntervalSec=60`, `StartLimitBurst=5`, `OOMPolicy=stop` |
| `/etc/sysctl.d/99-homevault.conf` | `kernel.panic=10`, `kernel.panic_on_oops=1`, `vm.dirty_background_ratio=5`, `vm.dirty_ratio=10`; applied with `sysctl -q -p` (failure warns, never aborts) |
| `HV_SKIP_SYSCTL=1` | write the file but do not apply it (containers, read-only `/proc/sys`) |
| `smartd` / `mdmonitor` | **off by default**: HomeVault samples SMART and RAID itself, so running both would duplicate every alert. `HV_SMARTD=1` / `HV_MDMONITOR=1` opts in; an already-enabled daemon is reported, never silently disabled. `monitor_decision` is pure and unit-tested |

The write-cache/UPS warning card stays out of the UI by the 2026-11-06 value
review; the installer warning plus the Health screen's own SMART/RAID data
cover the same ground without a new surface.


Prompts read **fd 3**, bound to `/dev/tty` (probed by *opening* it — `[[ -r
/dev/tty ]]` succeeds on a process with no controlling terminal, the open then
fails with `ENXIO`). This is a bug fix, not a nicety: with `curl | sudo bash`
a bare `read -r -p` consumes the **next line of the script**. The HTTPS prompt
did exactly that, swallowing its own `if …; then` line and aborting the install
with `syntax error near unexpected token 'fi'` after the binary was extracted
but before the unit was enabled.

### Interface — whiptail TUI, plain-text fallback

`whiptail` (Debian priority `important`, so present on every supported base)
drives the interactive UI: a progress bar per step, the HTTPS question, the
"open the browser now?" question, the success/error dialog. The engine's own
output would paint over those screens, so in TUI mode stdout/stderr are
redirected **to the log file only** and whiptail draws on its own channel:

- `exec 4>/dev/tty` — fd 4 is whiptail's screen, bypassing the log;
- `--output-fd 1` — its *answer* goes to stdout so `$(…)` can capture it
  without escape sequences mixed in;
- `--yes` / `--cli` / no terminal → the plain-text path, unchanged.

`ask()` is the single prompt primitive: `--yes` and a missing terminal both take
the documented default, so an unattended run never blocks.

### Package probes — `pkg_installed` / `pkg_available` (2026-11-22)

Both probes live **above** the `HV_LIB_ONLY` early return so
`installer/tests/*.test.sh` can source and exercise them.

- `pkg_installed` reads `dpkg-query -f='${db:Status-Status}'` and requires
  exactly `installed`: a package left in the `config-files` state (removed,
  configuration kept) answers positively to `dpkg -s` but is **not** usable, and
  treating it as installed skipped the real install and shipped the feature
  dead.
- `pkg_available` reads the whole `apt-cache policy` and rejects a
  `Candidate: (none)` line. It used to be `… | grep -q "Candidate: [^(]"`,
  which is **false for every package** under the script's own
  `set -euo pipefail`: `grep -q` exits on its first match, `apt-cache` dies of
  SIGPIPE, and `pipefail` reports the pipeline as failed. Every alternate-name
  decision then took its fallback branch on exactly the releases where that
  fallback has been removed — `p7zip-full` instead of `7zip` (Debian 12+ /
  Ubuntu 23.04+), `exfat-utils` instead of `exfatprogs` (Ubuntu 24.04), Docker
  Compose skipping the distro's `docker-compose-v2` and adding Docker's
  third-party repository every time, and `ensure_incus_repo` adding
  bookworm-backports / Zabbly even when Incus was in the base repositories. The
  same hazard applied to `sudo_is_classic` (`sudo -V | grep -qi 'sudo-rs'`),
  where a SIGPIPE-read failure looks like "classic sudo" and skips the switch
  that every sudoers grant depends on.

The rule for anything added later: **never** `… | grep -q` under `pipefail`
when the producer can write more than a line — capture into a variable and test
it. `installer/tests/dependency-probes.test.sh` (CI: `installer.yml`) exercises
both helpers under `set -euo pipefail` against real dpkg/apt and pins the shape
of the alternate-name guards; `src/dependencies.rs` keeps the same assertion in
`cargo test`, together with `test_every_dependency_package_is_in_install_sh`
and `test_every_commanded_binary_has_an_install_source`.

On any given host the outcome is one of three, per package: already installed,
`apt-get install` from the configured repositories, or a **guarded fallback**
skipped in favour of an available primary (7zip→p7zip-full,
exfatprogs→exfat-utils, docker-compose-v2→docker-compose-plugin,
base-repo incus→Zabbly/backports, virtiofsd only where packaged).

Five steps, in order (`STEP_TOTAL` in the script):

1. **Pre-flight** — root, supported distro (Debian 10+ / Ubuntu 20.04+), CPU
   architecture (`x86_64` / `aarch64` / `armv7l`), free disk space.
2. **System packages** — creates the directory tree, then installs the required
   and optional package groups (inventory cross-checked against
   `src/dependencies.rs`); optional groups degrade per package instead of
   failing as a whole. Ollama (the AI assistant's runtime) is not an apt
   package: it is installed best-effort through its own official script, with
   no model downloaded.
3. **Application** — downloads the pre-built binary from the project's GitHub
   Releases, as the per-architecture asset `homevault-<arch>.tar.gz`
   (`HV_RELEASE_URL` overrides the URL, `HV_RELEASE_SHA256` optionally pins the
   checksum, `HV_RELEASE_TOKEN` authenticates a private-repository release,
   `$1` uses an already-downloaded file), extracts it to
   `/opt/homevault`, writes the systemd unit and the udiskie automount,
   optionally enables HTTPS, and arms per-user home-directory quotas on `/home`
   (`setup_home_quota`: `usrquota` added to the `fstab` line in place, verified
   with `findmnt --verify --fstab`, rolled back on failure, remounted live, then
   `quotacheck -cugm -f` + `quotaon -ug`; ZFS is left to its native backend and
   Btrfs/other filesystems are reported unsupported — never claimed enforced).
4. **Verification** — re-checks the packages, the service, the HTTP endpoint on
   `PORT` and that the binary really landed in `/opt/homevault`, plus the four
   quota tools (`setquota`, `repquota`, `quotaon`, `quotacheck`). For Ollama it
   goes further than presence: the `ollama` unit must be active and
   `http://127.0.0.1:11434/` must answer, since the Chat app needs the
   daemon's API, not just the binary.
5. **Done** — English summary plus the LAN address and the public address
   (the latter only works with port forwarding).

### Lifecycle modes (2026-10-17)

Besides installing, the same script handles the rest of an appliance's life:

| Mode | Effect |
|---|---|
| *(default)* | install, or upgrade in place — data kept |
| `--rollback` | swap back to `/opt/homevault/homevault.previous` |
| `--uninstall` | remove the unit + `/opt/homevault`, **keep** the data |
| `--uninstall --purge` | also delete `/var/lib/homevault` and `/etc/homevault.env`, behind a typed `PURGE` confirmation |
| `--dry-run` | print every action and change nothing (works without root) |

Two design points are load-bearing:

- **Every upgrade copies the running binary to `homevault.previous` first.**
  Without it `--rollback` has nothing to swap in, and a bad release has no way
  back.
- **`--rollback` rolls back the binary, not the database.** Migrations are
  append-only and `run_migrations` refuses a newer schema (see *Database
  lifecycle* → schema guard), so the older binary exits with a clear message
  instead of corrupting data. The mode prints the exact commands to restore the
  `data/backups/homevault-*pre-migration.db` snapshot that the upgrade wrote.
- **`--uninstall` keeps the data by default.** An uninstall that silently
  deleted accounts, settings and snapshots would be a trap; deletion requires
  `--purge` *and* typing `PURGE`.

All destructive actions go through one `run()` helper that honours `--dry-run`,
so the preview is faithful rather than approximate.

Maintainers produce the release assets with the same file, from a checkout
(needs Rust + Node ≥ 20):

```bash
./installer/install.sh --package   # installer/release/homevault-<arch>.tar.gz (+ .sha256)
```

The archive is a single `homevault` binary that already contains the built UI,
so both frontend build steps run before `cargo build` and are part of the
release: `npm run build` writes the pre-compressed `.br` / `.gz` siblings
(`postbuild`, see the SPA-serving section above). Skipping or reordering that
would ship an on-the-fly-compressed binary.

`src/dependencies.rs`'s tests keep the two sides honest: every package in the
runtime inventory must appear in `install.sh`, the inline systemd unit and
udiskie config must keep their load-bearing directives, and `install.sh` is
asserted to stay free of any reference to a sibling installer file.

## Versioned client/server contract

The backend and the Svelte SPA are built and released together, but a browser
can hold a cached bundle from the previous build after an update (service
worker, aggressive proxy cache, a long-lived tab). A versioned contract makes
that fail loudly instead of silently misparsing.

- `src/api_contract.rs` — `CONTRACT_VERSION` is bumped **only** on a breaking
  API change (renamed field, removed endpoint, changed shape); additive
  changes do not bump it. `client_is_compatible` treats a missing or
  non-numeric header as legacy (allowed) and a present, different value as
  incompatible.
- `GET /api/meta` (`src/handlers/meta.rs`, unauthenticated) reports
  `{ contract_version, server_version }` — the discovery endpoint the SPA can
  call before it has a session.
- `src/middleware/contract.rs` rejects an incompatible request on `/api/*`
  with `426 Upgrade Required`.
- `frontend/src/lib/services/api.ts` defines the matching
  `CONTRACT_VERSION`, sends `X-HomeVault-Contract` on every request, and flags
  a 426 into `stores/contract.ts`; `Desktop.svelte` renders the reload banner
  (`[data-testid="contract-mismatch-banner"]`).
- `src/openapi.rs` generates an OpenAPI 3.0.3 document from the Axum route
  table (main router + nested sub-routers) and `handlers/openapi.rs` serves it
  at `GET /api/openapi.json` to administrators. Public operations override the
  global security requirement; non-JSON transports (WebSocket, SSE, tickets,
  binary streams) are excluded and named in `x-homevault-excluded`. There is
  no hand-maintained route table to drift.

**Rule:** bump `CONTRACT_VERSION` in **both** `src/api_contract.rs` and
`frontend/src/lib/services/api.ts` in the same change, and only for a breaking
change.

## Auth model (summary)

Two guard helpers in `src/handlers/admin_guard.rs`:

- `require_auth(state, headers)` → any valid session (user or admin).
- `require_admin(state, headers)` → session must belong to an admin.

Both read `X-Session-Token`, look up the username via
`auth.get_username_from_token`, and verify admin via `auth.is_admin`. Most
dashboard/network/storage endpoints that previously had no guard now use
`require_auth`; mutations use `require_admin`. See
[API Contract](./API.md) for the per-endpoint level.

### Per-app proxy auth (second entry)

A browser navigating to a proxied app's port sends no `X-Session-Token`, only
cookies. Login/2FA also set an `hv_session` cookie for that flow, but the app
proxy does **not** trust it: it accepts only an app-proxy-scoped
`hv_app_session` token minted by `GET /app-auth?app=<ns_id>` on the main
origin (`src/handlers/app_auth.rs`, `src/app_proxy/app_auth.rs`). `/app-auth`
validates the real session, mints the scoped token and redirects to the app
origin; the proxy then strips both HomeVault cookies before forwarding
upstream. The scoped token grants proxy access only, is **bound to the app it
was minted for** (a token for app A is refused on app B) and is revoked on
logout or when **that** proxy stops (2026-10-23 — it used to be a store-wide
revoke, so stopping one app signed every other app out). Both redirects of the
round-trip resolve their host through `src/app_proxy/origin.rs`, which accepts
only the appliance's own names and otherwise falls back to the canonical host,
so a forged `Host` cannot turn a cookie-carrying redirect into an open
redirect. The gate's redirect to `/app-auth` is TLS-aware
(2026-10-21): under an active HTTPS listener it targets the TLS main entry,
because the `hv_session` cookie is `Secure` there and would never be re-sent
over plain HTTP. See [guides/docker.md](./guides/docker.md).

## Related docs

- [Backend Structure](./BACKEND.md)
- [Frontend Structure](./FRONTEND.md)
- [API Contract](./API.md)
