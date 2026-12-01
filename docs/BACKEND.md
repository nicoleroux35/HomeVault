# Backend Structure

Rust + Axum. Entrypoint: `src/bin/server.rs` → `src/web/mod.rs::run()`.
Source layout (`src/`):

```
src/
  web/mod.rs            Router assembly + server startup (create_app, run)
  handlers/mod.rs       AppState definition (shared services)
  handlers/             One module per domain (auth, users, user_homes, groups,
                        dashboard, storage, encryption, shares,
                        permissions, network, chat, rag, restic, docker, compose,
                        docker_catalog, rclone, syncthing, downloader, journal,
                        transfer_quotas, security, settings, avatars,
                        ups, snmp, monitor_layout, weather_location, terminal_pty,
                        rescue, antivirus, firewall, ransomware, cache,
                        notifications, progress, system, share_links,
                        users_models, widgets, …) — `handlers/quotas.rs` and
                        `handlers/snapshots.rs` were removed (see
                        [transfer-quotas](./guides/transfer-quotas.md) and
                        [Snapshots](./guides/snapshots.md)).
  storage/              SQLx repositories (user_repo, group_repo, user_home_repo,
                        restic_repo, transfer_quota_repo, sync_job_repo,
                        share_link_repo,
                        journal_cleanup_repo, favorite_repo, app_store_repo, …)
  auth/                 AuthService, session creation, 2FA/TOTP, middleware
  config/               Settings, paths, PathGuard
  app_catalog/          Manifest-driven Docker app catalog + registry digest
                        update detection (replaces the deleted docker_catalog.rs)
  app_proxy/            Per-installed-app reverse proxy (47000-47999); gate
                        accepts only the app-scoped hv_app_session minted by
                        GET /app-auth, and strips both HomeVault cookies before
                        forwarding upstream (app_auth.rs, cookie.rs, serve.rs);
                        origin.rs resolves redirect hosts from server state
                        (a forged Host can never aim a redirect elsewhere)
  reverse_proxy/        Generic host → upstream proxy (phase C2): one
                        host-routed listener, SQLite rules, private-address-only
                        upstreams, cross-host ticket gate (mod.rs, rules.rs,
                        proxy.rs, ticket.rs)
  upnp.rs               Router port forwarding (phase C3): upnpc argv/listing
                        validation, private-client policy, bounded calls
  web_push/             Web Push (phase D2): VAPID keys sealed at rest, RFC
                        8291 encryption on ring, subscription policy, sender
                        (mod.rs, crypto.rs, repo.rs)
  content_index/        Full-text index (phase D1): opt-in roots, bounded
                        walker, FTS5 search, ACL filter, retention (mod.rs,
                        repo.rs)
  rescue/               ddrescue / TestDisk / PhotoRec / mdadm-repair service +
                        SecurityValidator (protected-device blocklist)
  groups.rs             GroupService (incl. is_admin_group)
  disk.rs               DiskService (disks, partitions, virtual-disk
                        creation via tracked jobs, mdadm grow, smart status)
  pools.rs              PoolService (ZFS / Btrfs pools, scrub, scan_pools)
  cache.rs              Disk cache tier (mode, mover, cached shares)
  encryption.rs         LUKS2 encrypt/unlock/lock for standalone devices
  acl.rs                setfacl/getfacl wrappers (sudo)
  sftp.rs               SftpJailService — real second sshd, per-user chroot jails
  quota.rs              Per-user home-directory disk limit: backend detection
                        (VFS setquota/repquota, ZFS userquota@, unsupported),
                        enforcement + read-back, sudo -n + deadlines.
                        The per-group setquota -g feature was removed 2026-09-09.
  transfer_quota.rs     Per-user/group upload/download caps (Explorer only)
  autostart.rs          Start-on-boot (systemd) state for `homevault.service`
  avatars.rs            Offline avatar generation (local PRNG, no API calls)
  compose.rs            Docker Compose project management
  docker.rs             Docker daemon wrapper
  logging.rs            Rotating file log appender
  media_ticket.rs       Short-lived media access tickets
  setup.rs              First-run setup-wizard state machine
  notification_engine.rs  Background loop: health/backup/app-update -> notifications
  restic.rs / restic_scheduler.rs   Restic wrapper + cron backup scheduler loop
  antivirus.rs / antivirus_scheduler.rs   ClamAV scan + scheduled scans
  ransomware.rs / ransomware_watcher.rs    Honeypot + rate-based detection
  firewall.rs           ufw wrapper (locale-independent via ufw_command())
  events.rs             log_event / log_event_warn — the application audit trail
                        (feeds the System Journal "app" source via tracing)
  dependencies.rs       Startup external-tool inventory (cross-checked vs install.sh)
  email.rs              EmailService (mutt/sendmail/msmtp)
  email_oauth.rs        SMTP OAuth2 (Gmail/Microsoft 365): authorization-code
                        flow, sealed refresh token, access-token cache
  permissions.rs        PermissionService (POSIX ACLs for shares)
  shares.rs             Share model/service (SMB/NFS/FTP/WebDAV/SFTP)
  rsync_server.rs       Opt-in rsyncd: module validation, config/secrets/unit
                        rendering, dedicated homevault-rsync service
  dhcp_server.rs        dnsmasq driver: DHCP/TFTP settings, the *one* drop-in
                        (/etc/dnsmasq.d/homevault.conf) composed from both halves
                        (render_conf), the single daemon gate (reconcile_daemon)
  local_dns.rs          The appliance's resolver: local A/alias records, answered
                        domains, upstream forwarders, name/domain grammar, the
                        rendered DNS section (`render_section`)
  backup_target.rs      Backup destination role: tenants, quotas, htpasswd and
                        rest-server unit rendering, integrity checks
  backup_target_scheduler.rs  Quota watchdog (revoke/restore) + daily restic check
  replication.rs        Snapshot replication: naming, retention ownership,
                        zfs send/btrfs send pipelines (local or SSH)
  replication_scheduler.rs    Schedule loop + single-flight run_job
  webdav/               Built-in WebDAV server (in-process, dav-server):
                        per-member share grants, Basic auth, TLS
  browser.rs            FileBrowser (Explorer: list/copy/move/trash, collisions)
  browser/reflink.rs    Instant copy: FICLONE -> copy_file_range -> verified stream,
                        CopyMethod/CopyStats reporting, instant_copy_policy mode
  snapshots.rs          ZFS/Btrfs snapshot create/list/rollback
  snapshot_locks.rs     Immutable snapshots: retention locks as a row + a
                        filesystem hold (zfs hold / btrfs ro), break-glass
  snapshot_lock_scheduler.rs  Hourly release of lapsed locks (fails closed)
  network.rs vpn.rs …   Domain services
  static_routes.rs      HomeVault-managed IPv4/IPv6 routes: validation, argv,
                        apply/verify/rollback, JSON store, boot re-apply
  incus.rs              Incus REST client over its Unix socket (VMs + system
                        containers): list/create/lifecycle/snapshots, operation
                        waiting, OS catalogue, cloud-init builder, console WS
  mdns.rs               Avahi publishing — homevault.local + share discovery
                        (auto reconciler, spawned from web/mod.rs)
  settings_persistence.rs  SettingsPersistence (export/import; redacts smtp_password)
  proxy.rs              Outbound HTTP(S) proxy settings + reqwest builder helper
                        (loopback always exempt; data/proxy.json)
  i18n.rs               Translation engine, embeds src/i18n/*.toml at compile time
  middleware/           api_auth (global session gate), csrf, rate_limit,
                        setup_guard, peer_addr, security_headers, logging
  sse/                  Server-sent-event progress stream (ProgressManager: last
                        event retained + owner, feeds GET /api/activity)
  health.rs             HealthService
  rag.rs                RAG core: chunking, Ollama embeddings, cosine similarity, search
  rag_indexers.rs       Document indexers (catalog, features, i18n) for RAG knowledge base
```

## AppState (`src/handlers/mod.rs`)

Shared state (`AppStateArc = Arc<AppState>`) passed to every handler:

- `auth: AuthService` — sessions, users, 2FA.
- `widgets: WidgetRepository`.
- `db: Database` (wraps `SqlitePool`).
- `path_guard: PathGuard` — restricts file operations to allowed directories.
- `admin_rate_limiter: Arc<RateLimitState>` — 10 ops/min per admin.
- `pty_manager: Arc<PtyManager>` — native terminal sessions.
- `downloader: handlers::downloader::Aria2State` — aria2 daemon handle.
- `ransomware_watch_tx: mpsc::UnboundedSender<ransomware_watcher::WatchCommand>`
  — reconfigures the running ransomware watcher (protected-path add/remove)
  without a restart.

## Handlers

Each `handlers/<domain>.rs` exposes `async fn handle_*(State(state),
...)` functions wired to routes in `web/mod.rs`. Handlers return
`Json<serde_json::Value>` (or `ApiResponse`). Auth is enforced inline by calling
`require_auth` / `require_admin` (`src/handlers/admin_guard.rs`) at the top of
mutating/reading handlers.

Notable handlers (see `API.md` for the full map):

- `handlers/auth.rs` — login, 2FA verify/setup, password reset, setup, current user.
- `handlers/users.rs`, `handlers/groups.rs` — account & group management.
- `handlers/dashboard.rs` — system metrics + widget CRUD.
- `handlers/storage.rs` — disks/partitions/virtual-disks/SMART, the async
  RAID-create job (`handle_raid_create`, `crate::disk::CREATE_LOCK`) and the
  mdadm grow endpoint (also serves RAID handlers).
- `handlers/shares.rs`, `handlers/permissions.rs` — file shares + ACLs.
- `handlers/network.rs` (`create_network_router`), `handlers/vpn.rs`
  (`create_vpn_router`), `handlers/rescue.rs` (`create_rescue_router`),
  `handlers/terminal_pty.rs` (`create_terminal_router`),
  `handlers/vm.rs` (`create_vm_router` — just the console WebSocket; the REST
  routes are registered directly) — nested sub-routers.
- `handlers/vm.rs` — Virtual Machines app (Incus). Admin-only. Curated OS
  wizard, size presets, cloud-init-seeded login, tracked `vm_create` job,
  operation-waiting lifecycle, and an xterm shell console relayed over
  `tokio-tungstenite`. See [guides/vm.md](./guides/vm.md).
- `handlers/restic.rs` — backup repos, snapshots, schedules, retention.
- `handlers/rsync.rs` — Shares → Rsync (modules, daemon settings, per-user
  rsync passwords; every mutation admin-only). See
  [guides/rsync.md](./guides/rsync.md).
- `handlers/backup_target.rs` — the receive role: settings, tenants, quota
  changes, token rotation (secrets returned once), on-demand integrity check.
  See [guides/backup-target.md](./guides/backup-target.md).
- `handlers/replication.rs` — replication jobs, the verified dry-run preview
  and run-now. See [guides/replication.md](./guides/replication.md).
- `handlers/snapshot_locks.rs` — immutable snapshots: list, place a lock,
  release it (typed phrase before its horizon). See
  [guides/snapshots.md](./guides/snapshots.md).
- `handlers/chat.rs` — Ollama-backed AI assistant.
- `handlers/activity.rs` — `GET /api/activity`, the unified background-job feed
  for the desktop taskbar (merges `PROGRESS_MANAGER` jobs + aria2 downloads).
  See [guides/activity.md](./guides/activity.md).
- `handlers/rag.rs` — RAG knowledge base (status, index, search, documents).
- `rag.rs` — core RAG module: chunking, Ollama embeddings, cosine similarity, SQLite storage.
- `rag_indexers.rs` — document indexers for catalog, features, and i18n sources.
- `handlers/docker.rs`, `handlers/compose.rs`, `handlers/docker_catalog.rs`
  (manifest-driven; the app packages live in `catalog/`, the logic in
  `src/app_catalog/*`, the per-app proxy in `src/app_proxy/*`),
   `handlers/rclone.rs`, `handlers/syncthing.rs`, `handlers/downloader.rs`,
   `handlers/security.rs`,
  `handlers/settings.rs`, `handlers/avatars.rs`, `handlers/ups.rs`,
  `handlers/snmp.rs`. (`handlers/wallpapers.rs` was removed 2026-09-04 — the
  44 bundled wallpapers are static assets, not an API.)
- `handlers/user_homes.rs` — per-user home folder: create/enable/disable/delete,
  disk choice, and the **home-directory size limit** (applied by
  `quota.rs::QuotaService::apply` and verified by a `repquota`/`zfs get`
  read-back, exposed by `GET /users/{u}/home`, see
  [guides/users.md](./guides/users.md) and [guides/quotas.md](./guides/quotas.md)).
- `handlers/encryption.rs` — standalone LUKS2 volumes (list/create/unlock/lock/delete).
- `handlers/notifications.rs` — list/unread-count/mark-read/mark-all-read/delete,
  plus the SSE ticket/stream pair (`handlers/notifications.rs`'s
  `handle_notifications_events_ticket`/`handle_notifications_events`).
- `handlers/antivirus.rs`, `handlers/firewall.rs`, `handlers/ransomware.rs` —
  the security suite (ClamAV, ufw, honeypot/rate-based ransomware detection).
- `handlers/tls.rs` + `tls.rs` — built-in HTTPS: `GET/PUT /api/settings/tls`,
  `POST /api/settings/tls/regenerate`. `tls.rs` owns self-signed generation
  (`rcgen`) + renewal, cert introspection (`x509-parser`), and the optional
  second `axum_server` listener wired in `web/mod.rs::run()`. Opt-in, no DB.
  See [guides/tls.md](./guides/tls.md).
- `handlers/cache.rs` — disk cache tier (pools, cache shares, mover runs).
- `handlers/journal.rs` — centralized log viewer (app log, journald, text logs)
  plus its auto-cleanup schedule.
- `handlers/transfer_quotas.rs` — per-user/group upload/download caps,
  enforced only against File Explorer transfers (distinct from the per-user
  home-directory quota in `quota.rs`).
- `handlers/monitor_layout.rs`, `handlers/weather_location.rs` — per-user
  desktop-monitor position/visibility and the Weather monitor's saved city.

## Storage / repository layer

`src/storage/` holds SQLx repositories. Each repo wraps a pool and provides typed
async CRUD. Migrations are in `sqlx/migrations/` (**001–088**), embedded in the
binary via `include_dir!` and applied at startup. `storage/database.rs::Database::run_migrations`
runs each pending file once (tracked in `_hv_migrations`); the hand-rolled SQL
statement splitter tracks `--` line comments explicitly, so a semicolon inside a
comment doesn't get treated as a statement terminator; `migrate_roles_005` seeds
default roles. `086_audit_log.sql` adds the queryable audit trail (P1-18,
`src/audit.rs`). Recent migrations: `027_app_stores.sql`,
`028_password_recovery_codes.sql`, `029_drop_password_reset_tokens.sql`
(the old email reset flow was deleted), (2026-10-20 group rename/description adds **no** migration: it reuses
`hv_groups` from `008_permissions_schema.sql`),
**`051_resource_group_shares.sql`**
(group-level resource grants, resolved as a union with the per-member rows at
read time from live OS group membership), **`050_users_expires_at.sql`**
(users.expires_at: an admin-set horizon after which sign-in is refused and
the live sessions are swept), **`049_must_change_password.sql`**
(users.must_change_password: a password an admin chose or generated must be
replaced by its owner at first sign-in, limited server-side by
`middleware::password_change_guard`), `030_drop_user_wallpapers.sql`,
`031_explorer_favorites.sql`, `032_user_home_size.sql` (`user_homes.size_limit_bytes`),
`033_rag_knowledge_base.sql` (RAG documents, chunks, index status),
`034_explorer_share_links.sql` (Explorer "share by link"),
`035_login_attempts_success_user_agent.sql` (user-agent on successful logins),
`036_sync_jobs.sql` (background sync job tracking),
`037_setup_state.sql` (durable first-run setup state — see below).
Recent additions: `038_mcp_server.sql` (external AI-agent access, MCP),
`039_explorer_recents.sql` (recently opened paths, bounded to 50 per user),
`040_setup_progress.sql` (reboot-safe Setup Wizard progress),
`041_resource_shares.sql` (fine-grained per-member access to apps,
folders and SMB/NFS shares), `042_whats_new.sql` (per-user "What's New"
acknowledgement), `043_scheduled_tasks.sql` (generic scheduled-task engine),
`044_metrics_history.sql` (historical performance metrics),
`045_disk_power.sql` (per-disk hdparm APM/spindown timers),
`046_snapshot_schedules.sql` (pool snapshots with GFS retention),
`047_user_lockout_expiry.sql` (temporary vs. permanent account locks),
`048_app_meta.sql` (schema/bookkeeping metadata),
`075_file_tags.sql` (per-user private Explorer file/folder labels).

All repositories share a common `Repository` trait (`src/storage/repository.rs`)
exposing standard CRUD (`find_by_id`, `find_all`, `create`, `update`, `delete`,
`exists`, …). The `impl_repository!` macro (`repository.rs`) generates the boilerplate
`Clone` + `Repository` impl for a struct that holds an `Arc<SqlitePool>`:

```rust
#[derive(Clone)]
pub struct UserRepository { pool: Arc<SqlitePool> }
impl_repository!(UserRepository);
```

This keeps every repo on a standardized interface and avoids code duplication. Some
repos add pagination (`find_all_paginated(limit, offset)`, `count`), bulk deletes
(`delete_many(ids)`), and domain lookups (e.g. `UserRepository::find_by_email`,
`SessionRepository::find_all_by_username`, `User2faRepository::is_enabled`).

Multi-table operations that must be atomic live in `TransactionalService`
(`src/storage/transactions.rs`), which opens a single `sqlx` transaction per call:

- `create_user_with_history` — insert user + first password-history row.
- `update_password_with_history` — archive old hash, set new one.
- `delete_user_cascade` / `delete_users_cascade_batch` — delete user and all
  related rows (sessions, widgets, password history, login attempts, 2FA).
- `update_user_role_with_sessions` — change role and refresh the cached admin flag
  on active sessions.
- `lock_user_and_clear_sessions` — lock account and force-logout.
- `create_group_with_quota` / `delete_group_cascade` — group + disk quota (system
  groups protected).
- `cleanup_old_data(days_sessions, days_attempts)` — purge expired sessions and old
  login attempts.

SQLite runs in WAL mode with a tuned cache/MMAP and foreign keys enforced; indexes
for common queries are created by the migrations.

### First-run setup state (`storage/setup_state_repo.rs`)

The database — not a marker file — is the source of truth for whether the
appliance is configured. `SetupStateRepository::has_admin()` (a `users` row with
`role_id = 2`) is the canonical check used by the setup handlers, and the
singleton `setup_state` row (migration 037) carries the `system_hash` /
`machine_id` fingerprint recorded at setup time for hardware-change detection.
See [Setup Wizard](./guides/setup-wizard.md).

## Configuration (`src/config/`)

- `Settings::load()` reads `Settings` (server name, port, timezone, data dir,
  email, etc.).
- `paths.rs` — `data_dir()`, `database_path()`, `logs_dir()`, `quarantine_dir()`,
  `sftp_jails_dir()`/`sftp_keys_dir()`, `apps_dir()`, etc. (`wallpapers_dir()`
  was removed with the upload-wallpaper feature.)
- `PathGuard` — validates that file paths used by Explorer/shares stay inside
  allowed roots.

See **Deployment model** in [Architecture](./ARCHITECTURE.md): `install.sh`
runs the unit as root by default (`HV_SERVICE_USER=root`) and supports an
optional `HV_SERVICE_USER=homevault` mode that creates the service account and
installs a scoped `/etc/sudoers.d/homevault` via the binary's
`--install-sudoers` flag (one renderer, `SetupService::configure_sudoers`).
Privileged shell-outs stay `sudo`-wrapped, so both modes use the same code.
The binary exposes four non-server modes: `--version` (update smoke test),
`--install-sudoers` (writes the scoped sudoers file), `--update-engine` (runs
under the fixed root unit) and `--restore-drill [--data-dir PATH]` (offline,
read-only P2-9 drill for a fresh install with no admin session).
`quota.rs` runs `setquota`/`repquota`/`quotaon`/`quotacheck` as `sudo -n` with
a deadline, so a lost privilege or a stuck `quotacheck` fails fast instead of
hanging the request; the non-root sudoers file grants exactly those four
tools.

## Auth & sessions (`src/auth/`)

- `AuthService` creates sessions (`create_session`), validates tokens
  (`validate_session_token`), maps token→username (`get_username_from_token`),
  and checks admin (`is_admin`).
- 2FA/TOTP: `generate_totp`, `encode_base32`/`decode_base32` (base32 secrets must
  round-trip correctly).
- **Account recovery**: the email/token "forgot password" flow was **deleted**
  (2026-09-03). It is replaced by a single 32-digit **offline recovery code**
  shown once at the end of the Setup Wizard; only its Argon2 hash is stored
  (`password_recovery_codes`, `src/storage/password_recovery_repo.rs`).
  `generate_recovery_code` / `verify_recovery_code` (rate-limited under a
  `recovery:` key, separate from the login lockout) / `reset_password_with_recovery_code`
  (does **not** consume the code). See [guides/auth.md](./guides/auth.md).
- `middleware::api_auth` is the **global** session gate for every JSON API
  route: it answers `401` before the request extractors, so a malformed
  query/body cannot mask an unauthenticated call. Public flows come from
  `openapi::PUBLIC_ROUTES`, and capability transports (tickets, SSE with a
  query token, WebSockets, binary previews) are exempt and validate their own
  credential. Handlers keep their `require_auth`/`require_admin` guards for the
  role decision (defence in depth).
- Login / 2FA / setup / logout also set a `hv_session` **cookie** — read only
  by `GET /app-auth` (`src/handlers/app_auth.rs`), which mints the
  app-proxy-scoped `hv_app_session` the proxy actually trusts; the JSON API
  still reads only the `x-session-token` header. See
  [guides/docker.md](./guides/docker.md).
- `api_contract.rs` + `handlers/meta.rs` + `middleware/contract.rs` implement
  the versioned client/server contract (`GET /api/meta`, `X-HomeVault-Contract`,
  426 on mismatch). `openapi.rs` parses the same router sources and
  `handlers/openapi.rs` serves the generated OpenAPI 3 document at
  `GET /api/openapi.json` (admin only). `release_notes.rs` holds the curated
  What's New highlights.

## i18n (`src/i18n.rs`)

Loads the embedded `src/i18n/{en,fr,es,de}.toml` content (compiled in with
`include_str!` — no data files needed at runtime). `init_i18n(None)` is called
in `run()` (`src/web/mod.rs`, grep for `init_i18n`). Frontend fetches the active map via
`GET /translations` (mounted at `/api/translations` in
`src/web/mod.rs`, **not** `/api/settings/translations`). See [i18n](./I18N.md).

## Background tasks

Background loops spawned in `run()` (see [Architecture](./ARCHITECTURE.md) for
the full list; line numbers drift, grep for `tokio::spawn`):
`ransomware_watcher::run_watcher_loop`,
`restic_scheduler::run_scheduler_loop` (computes next run via
`compute_next_run`, marks jobs `completed`/`failed`), `cache_scheduler`,
`antivirus_scheduler`, `journal_cleanup_scheduler`,
`scheduled_tasks_scheduler` (generic cron engine),
`snapshot_scheduler` (GFS-pruned pool snapshots),
`replication_scheduler` (snapshot replication jobs),
`backup_target_scheduler` (destination quotas + daily restic check),
`snapshot_lock_scheduler` (release of lapsed snapshot locks),
`metrics::run_collector_loop` (60 s samples), and
`notification_engine::run_notification_loop` (polls every 60s, turning
health-check status transitions — `HealthService::run_all_checks`, in-memory
dedup so the same problem doesn't re-notify every tick — and new restic
backup job results into `notifications` rows, optionally dispatched via
email/webhook). Plus terminal cleanup on shutdown (`shutdown_signal` →
`pty_manager.cleanup_all`).

## Query strings — a numeric field on a flattened struct needs one annotation

`src/utils/query.rs` exists for one trap. axum's `Query` extractor deserializes
with `serde_urlencoded`, which hands every parameter over as a **string** and —
when the struct carries a `#[serde(flatten)]` child — buffers the whole map into
`serde::__private::de::Content::String` values *before* the child sees it. A
plain `Option<u32>` field on that child therefore cannot be read: extraction
fails and the framework answers `400 The request is not valid.`, naming no field.

So a numeric query parameter that lives on a flattened struct (or on a struct
that gets flattened) carries

```rust
#[serde(default, deserialize_with = "crate::utils::deserialize_opt_number")]
```

`deserialize_opt_number` accepts a real JSON number *and* a numeric string,
treats an empty value (`priority=`) as "not set", and still refuses a genuine
typo. Live regression: `GET /journal/export` and `GET /audit/export` answered
`400` for their documented `limit`/`offset`/`priority` (2026-11-28). Guards:
`src/utils/query.rs`'s 6 unit tests, plus the two integration tests named in
[System Journal](./guides/journal.md#numeric-query-fields-must-survive-serdeflatten-2026-11-28).

## Subprocesses — every one is bounded (ROADMAP X.2 / X.9)

No handler, scheduler or startup task may run a host command without a
deadline. `src/utils/process.rs` is the one implementation:

| Helper | Use |
|---|---|
| `run_timed(cmd, deadline)` | blocking call (from `spawn_blocking` code) |
| `run_timed_with_stdin(cmd, deadline, bytes)` | `sudo tee`, `sudo chpasswd` |
| `run_timed_to_file(cmd, deadline, sink)` | extraction whose stdout is a file |
| `run_timed_detached(cmd, deadline)` | both streams `/dev/null` (a daemon parent) |
| `run_timed_async(cmd, deadline)` / `run_timed_async_result(…)` | `tokio::process`, `kill_on_drop` |

Every one of them **kills** the child on expiry — an outer
`tokio::time::timeout` only stops *waiting* and would leave the process running.
Modules with their own shape wrap it once and use the wrapper everywhere
(`acl::acl_run`, `groups::grp_run`, `sftp::sftp_run`, `auth::service::pam_run`,
`firewall::run_probe`, `email::spawn_under_deadline`, `rescue::service::
spawn_child`).

**Enforcement.** `utils::process::tests::every_subprocess_of_the_tree_is_bounded`
walks `src/` and fails on any `Command::new` whose invocation
(`.output()`/`.status()`/`.spawn()`/`wait_with_output()`) is not wrapped. This
is the guard X.2 lacked: it had per-module guards only, so 98 sites across 26
files survived its "every subprocess is bounded" claim (X.9).

**Named exceptions**, listed in the guard with a reason each:

- *Long-running children* — `clamscan` (a full-drive scan), `ddrescue`,
  `photorec`, the TestDisk scan. Their lifetime **is** the work; they are
  cancelled through their process group (`process_group(0)` + a bounded
  `sudo kill`) and carry `kill_on_drop`, not a deadline.
- *Command builders* — `smart::std_command` / `tokio_command`,
  `encryption::run`. They hand a `Command` to a caller whose own call site the
  guard also scans.

Adding an exception means editing `LONG_RUNNING_CHILDREN` in `process.rs`, so it
is a reviewed decision, not an accident.

## Running & checking

```bash
cargo check                 # type-check (run after any change)
cargo build --release
cargo run --bin homevault
```

## Related docs

- [Architecture](./ARCHITECTURE.md)
- [API Contract](./API.md)
- [Frontend Structure](./FRONTEND.md)
