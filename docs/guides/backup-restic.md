# Backup / Restic

**Purpose:** restic repositories, snapshots, manual backup/restore, scheduled
backups with retention policies — and snapshots of **HomeVault's own database**.

## HomeVault's own database (2026-10-17)

HomeVault's SQLite database (`{DATA_DIRECTORY}/data/homevault.db`) holds
accounts, settings, quotas, schedules and sessions. It runs in **WAL mode**, so
copying `homevault.db` on its own is **not a backup**: every committed
transaction may still sit in the `-wal` sidecar, and a copied `.db` file alone
can open with *no tables at all* (measured: a 4 KB `.db` next to a 1.8 MB
`-wal`).

Snapshots solve that. They are written with `VACUUM INTO`, which produces a
single **self-contained** file — restoring one needs neither `-wal` nor `-shm`.

| What | Where |
|---|---|
| Snapshots | `{DATA_DIRECTORY}/data/backups/homevault-YYYYMMDD-HHMMSS.db` |
| Service | `src/db_backup.rs` (`DbBackupService`) |
| Handlers | `src/handlers/db_backup.rs` |
| Settings | `data/db_backup.json` (`interval_hours`, `retain`) |
| Durability | `PRAGMA synchronous` is `NORMAL` by default; `HOMEVAULT_SQLITE_FULL_SYNC=1` selects `FULL` (slower writes, last commit survives a power cut). Settings → System → Database snapshots shows the active mode (FIAB-23) |

| Endpoint | Auth | Notes |
|----------|------|-------|
| `GET /settings/backup/db` | admin | settings + every snapshot on disk + total size + `last_error` |
| `PUT /settings/backup/db` | admin | update the interval / retention (applies the new retention immediately) |
| `POST /settings/backup/db/now` | admin | take a snapshot now |

### Off-machine export (FIAB-04)

Settings → System → **Off-machine backup** builds the full configuration archive
(database + settings + generated configs, without credentials) and pushes it to
a remote restic repository every N hours. The destination must be remote; a
local path is refused. The card reports the last export, the destination and a
warning while the only copy is local; the scheduler raises one notification per
day in that state. This is the copy that survives the system disk.


Behaviour:

- **At startup** — when the database existed and the newest snapshot is older
  than the interval, one is taken (best-effort; a failure never blocks boot).
- **Daily** — the scheduler loop snapshots when due and also folds the WAL back
  with `PRAGMA wal_checkpoint(TRUNCATE)`, so `-wal` cannot grow without bound.
- **Before any migration** — when pending migrations exist, a
  `homevault-…pre-migration.db` snapshot is written first, so an upgrade always
  has a point to come back to.
- **Retention** — only the newest `retain` *regular* snapshots are kept (default
  7, 1–100); pruning runs after every snapshot and immediately after a settings
  change. Settings persist in `data/db_backup.json` and survive restarts.
- **Serialised process-wide** — see below.
- **A failed attempt leaves its reason behind** — see below.

### Only one snapshot runs at a time (2026-10-24)

Every HTTP request builds its own `DbBackupService` (the schedule lives in
`data/db_backup.json`), so a per-instance lock serialises nothing: a manual click
landing while the scheduler was snapshotting used to produce **two concurrent
`VACUUM INTO`s**, which is exactly what this guide promised could not happen
(ROADMAP 22.1). The lock is now a module static in `src/db_backup.rs`
(`RUNNING`), shared by every handler, the scheduler loop, the startup snapshot
and the pre-migration primitive. A unit test holds the lock and proves a
snapshot waits for it.

The write still goes to a `.tmp` name and is renamed into place, so an
interrupted snapshot never looks restorable. Two snapshots can legitimately
share a second (a click right after a scheduled run); the second one is named
`homevault-…_2.db` rather than overwriting the first, and the `_` suffix keeps
the reverse-name sort reading as reverse-chronological.

### Retention never eats the pre-upgrade restore point (2026-10-24)

`retain` bounds the **regular** snapshots only. The old `prune` kept the newest
`retain` *files by name*, without a marker filter, so a
forced `homevault-<ts>.pre-migration.db` — the only copy of the pre-upgrade
state — could be deleted like any other snapshot, and it also consumed one of
the retention slots (ROADMAP 22.2).

Pruning now partitions the directory:

| Kind | Bounded by |
|---|---|
| regular snapshots (scheduled, manual) | `retain` (1–100, default 7) |
| `.pre-migration.db` restore points | `PRE_MIGRATION_RETAIN` = 3, newest first |

A restore point is never removed by the `retain` pass, so an upgrade always has a
point to come back to even when the operator keeps two snapshots. They are still
bounded: an appliance that upgrades every week cannot fill the data volume with
them. `DbBackupEntry.is_pre_migration` marks them in the API, and the Settings
card labels them *Before upgrade*.

### A failure is remembered

`DbBackupStatus.last_error` used to be hardcoded `None`, so an unwritable
directory, a full disk or a locked file looked identical to "no snapshot yet" —
the card could never show a failed attempt (ROADMAP 22.2). The reason of the
most recent failed attempt is now kept in a process-wide slot, served by
`GET /settings/backup/db`, cleared by the next success and by a restart, and
displayed on the card as a `role="alert"` line quoting the server's own message.
It is in-process on purpose: the status is built by a throw-away service per
request, and the card that offers the button is where the failure has to be
visible.

### Nothing blocks the async runtime (2026-10-24)

Every `std::fs` call of the service (`create_dir_all`, the stale `.tmp` removal,
the final `rename`, `metadata`, `read_dir`, `remove_file` in the retention pass,
and the `data/db_backup.json` read/save/delete) runs on `spawn_blocking`
(ROADMAP X.1), and `status()` / `list()` / `prune()` / `is_due()` are `async`
because they reach the filesystem. `DbBackupService::load(db).await` is the
constructor handlers use — `new()` keeps the shipped defaults in memory and does
no I/O, which is what the unit tests use.

### Restoring

1. `systemctl stop homevault`.
2. Copy the snapshot over the live database:
   `cp {DATA_DIRECTORY}/data/backups/homevault-YYYYMMDD-HHMMSS.db {DATA_DIRECTORY}/data/homevault.db`
   and delete any leftover `homevault.db-wal` / `homevault.db-shm`.
3. `systemctl start homevault`.

Point the `DATA_DIRECTORY` at a persistent volume and the snapshots — like the
database itself — survive a reinstall of the system disk.

## Backend

Handlers in `src/handlers/restic.rs`. Scheduler in `src/restic_scheduler.rs`
(`compute_next_run`, `run_scheduler_loop`). Repos in
`src/storage/restic_repo.rs`, schedules in `src/storage/restic_schedule_repo.rs`,
retention in `src/storage/backup_retention_repo.rs`. Wrapper in `src/restic.rs`.

| Endpoint | Auth | Notes |
|----------|------|-------|
| `GET /restic/available`, `/restic/version` | auth | |
| `GET /restic/repos` | auth | repository passwords are always redacted; the legacy `include_password` flag cannot enable disclosure |
| `POST /restic/repos` | admin | create + `restic init` |
| `GET/PUT/DELETE /restic/repos/{id}` | auth/admin | |
| `GET /restic/repos/{id}/snapshots\|stats\|jobs` | auth | |
| `POST /restic/repos/{id}/unlock\|prune` | admin | |
| `POST /restic/repos/{id}/mount` | admin | **browse mount** (`restic mount`): read-only FUSE at a path derived from the repo id; idempotent; `503` when `restic`/FUSE is absent |
| `GET /restic/mounts` | auth | browse mounts the kernel currently confirms, with the repo name and mount point |
| `DELETE /restic/mounts/{id}` | admin | unmount and stop the FUSE process; an already-gone mount is not an error |
| `POST /restic/backup` | admin | **starts** a backup, answers `{status:"running", job_id, backup_job_id}` |
| `POST /restic/restore` | admin | **starts** a restore, answers `{status:"running", job_id}` |
| `POST /restic/forget` | admin | at least one retention rule required |
| `POST /restic/check` | auth | metadata check for any session; `read_data: true` (re-reads every pack) is **admin** |
| `POST /restic/snapshots/delete` | admin | |
| `GET /restic/schedules` | auth | list schedules |
| `POST /restic/schedules` | admin | create |
| `PUT/DELETE /restic/schedules/{id}` | admin | update/delete |
| `PUT /restic/schedules/{id}/enabled` | admin | enable/disable |
| `GET /restic/retention-policies` | auth | list |
| `POST /restic/retention-policies` | admin | create (at least one limit, values > 0) |
| `PUT/DELETE /restic/retention-policies/{id}` | admin | update/delete |
| `GET /restic/reminders` | auth | **backup reminders** — for each repo, `last_backup_at` + `days_since` + a `stale` flag, so the UI can nag when a repository has not been backed up recently |
| `GET /restic/restore-plan` | admin | **pre-flight space check** — `?repo_id=&snapshot_id=&target=` → `{ required_bytes, available_bytes, fits }`, comparing the snapshot's total restore size (`restic::restore_size`) with the free space (`df`) on the destination. Debounced by the restore dialog before the user commits |

### Long-running runs are background jobs (2026-10-21)

`POST /restic/backup` and `POST /restic/restore` used to run restic **inline**:
the HTTP request stayed open for the whole run (hours on a multi-TB dataset),
`trackJob` was only called once the job had already finished (so the floating
island showed a completed job), a browser timeout looked like a failed backup,
and the Tokio worker was parked for the duration.

Both now return immediately:

```json
{ "status": "running", "job_id": "…", "backup_job_id": "…", "repository": "nas" }
```

- the run happens in a spawned task, with the blocking restic call on
  `spawn_blocking` (`ResticService::run_restic_op`);
- `restic backup --json` is read **line by line**
  (`ResticService::create_backup_streaming`), so `percent_done` / `bytes_done`
  become real SSE progress (`ResticProgress` → `ProgressEmitter::progress_extended`)
  instead of the old 5 % → 90 % jump;
- `DELETE /api/progress/{job_id}` really stops the process: the child is
  registered in `ResticService`'s run registry and the cancel hook sends
  **SIGINT** (restic then releases its repository lock), with SIGKILL after 10 s
  as a watchdog. Cancellation uses the published pid rather than the mutex held
  by `wait()`, and a cancellation received before spawn prevents the child from
  launching. The job ends `cancelled`, not `failed`; the floating island exposes
  the cancel action and settles from SSE or the status endpoint.
- **The child gets SIGINT back on entry (2026-11-28).** A process started from a
  non-interactive shell (`nohup`, a systemd unit, `cmd &`) inherits `SIGINT` as
  `SIG_IGN`, and children keep that disposition across `exec` — so restic never
  saw the cancel signal and only the 10 s SIGKILL watchdog ended the run, which
  also skipped restic's lock release. `Tracked::spawn` now resets the handler to
  `SIG_DFL` through `pre_exec`, so cancellation stays immediate however the
  service was started. Guard:
  `restic::tests::test_cancellation_reaches_a_child_while_wait_holds_the_mutex`
  (it fails when the suite runs in the background, i.e. with `SIGINT` ignored).
- **One run per repository.** `RepoRunLock` refuses a second backup/restore on
  the same repo with "A backup or restore is already running on this
  repository" instead of letting restic answer "repository is already locked"
  after a full source scan. Two different repositories may run in parallel.
- the `restic_backup_jobs` row is written **before** the run (status
  `running`), so `started_at` is the real start time and the run is visible
  while it happens. `snapshot_id` is filled in when restic reports it.
- the scheduler closes every leftover `running` job at startup
  (`fail_stale_running_jobs`): a crash or a `systemctl stop` mid-backup used to
  leave a phantom run in the history for ever.

`POST /restic/check` stays synchronous (the dialog shows the verdict inline),
but it also runs off the runtime and is cancellable. `--read-data` re-reads
every pack file — hours of disk I/O — so it requires admin.

### Arguments are validated before restic is spawned

Every value that would become an argv entry is checked in `src/restic.rs`:
`validate_snapshot_id`, `validate_backup_path`, `validate_restore_target`,
`validate_snapshot_name`, `validate_repository`, `validate_password`,
`validate_display_name`, `validate_keep_within`, `validate_tags`,
`validate_exclude_patterns`.

- `restic forget <snapshot_id>` with `snapshot_id = "--keep-last=0"` was a
  **full repository wipe**: the value was passed positionally and parsed as an
  option. Snapshot ids are now limited to `[A-Za-z0-9._-]`, no leading `-`.
- backup sources and restore targets must be **absolute** (which also makes a
  leading `-` impossible), free of control characters and of `..`.
- the pre-backup filesystem snapshot name builds `/tmp/restic-snap-<name>`, so
  a name of `../../etc` used to mount over an arbitrary directory.
- `forget` with no rule at all is refused here instead of coming back as
  restic's "Fatal: no policy was specified".
- repository create/update refuse an empty name, an empty location, an empty
  password, a relative source path and an unknown `retention_policy_id`.

### Browsing a repository (`restic mount`, P1-10, 2026-11-05)

`POST /restic/repos/{id}/mount` starts `restic mount <point>` as a background
FUSE daemon. The point is `{DATA_DIRECTORY}/restic-mounts/<slug>` where the slug
is derived from the repository id — a client-provided path is never used, and
`mount_point_for()` refuses an id whose derived point would leave the directory.
The call is idempotent: a live mount for the same repository is returned
unchanged.

- **Read-only is verified, not assumed.** `restic mount --no-lock` is read-only
  by design and does not prevent backups/restores while the browser is open;
  its `/proc/mounts` entry carries `ro,nosuid,nodev`; the service
  parses that entry and tears the mount down if any of the three is missing.
  A mount is only advertised by `GET /restic/mounts` when `/proc/mounts`
  confirms it **and** all three options are present.
- **Bounded.** `restic mount` must appear within
  `RESTIC_FUSE_MOUNT_TIMEOUT` (30 s); the process is killed and the directory
  removed on failure. Unmount is bounded by `RESTIC_FUSE_UNMOUNT_TIMEOUT`
  (20 s) using `fusermount3`/`fusermount`, with `umount` as the fallback.
- **Guaranteed cleanup.** An explicit unmount stops the child; a `restic mount`
  that exits on its own is reaped by a small watcher, so no zombie or stale
  registry entry survives. `list_mounts()` also drops registry entries whose
  kernel mount disappeared (an external `umount`).
- **Capability contract.** Missing `/dev/fuse` or the `restic` CLI answers
  `503` with the missing piece named (`json_unavailable`); the card shows the
  same sentence instead of offering a mount that cannot work.

### The check verdict

`restic check` prints **"no errors were found"** on success — a line that
contains the substring `error`. The old collector kept every line containing
`error`, so `healthy` was `false` on *every* healthy repository. The verdict now
comes from `ResticService::parse_check_output`: the success sentinel is
excluded, only `error:` / `fatal:` / `unable to` / `failed to` / `is damaged`
lines count, and a non-zero exit with no recognizable marker still reports one.

**Scheduled check.** Tasks → **Restic repository check** runs
`restic check --read-data-subset=<subset>` on a cron (default `10%`, also
`1/4` or `1G`). **FIAB-14 (2026-11-09)** persists the verdict on the repository
(`last_check_ok`, `last_check_at`, `last_check_error`) and the Backup screen
shows **Verified / Failed / Never checked** with the failure reason, so an
admin no longer has to open Tasks to see whether the last check found a broken
pack. A failure also raises the existing `backup.jobs` notification through the
scheduled-task failure path. The manual `POST /restic/check` remains available
for an immediate full or metadata check.

**Manual check.** The manual check records the same three columns when it
finishes, so the card's **Last check** badge and the **Verify integrity** tile
leave *Never checked* as soon as the admin clicks it, not only after the next
scheduled run. A run that is cancelled or fails to start records nothing and
keeps the previous verdict, because it produced none; the failure reason the
check reported travels in `last_check_error`.

**A busy repository is not a broken one.** Opening a repository lists its
snapshots, and that listing holds the restic lock for a moment; pressing
**Verify integrity** in the same breath used to answer *"Repository check found
issues: repository is already locked by PID …"* and, through FIAB-14, overwrite
the previous verdict with a failure. `restic check` now passes
`--retry-lock=30s`, so an appliance-side read releases the lock and the check
proceeds. If a long operation (a running backup) still holds it, the API answers
`The repository is busy: another restic operation is running. Try again in a
moment.` (`400`, localized by the frontend) and **neither** check records a
verdict; the scheduled task retries with backoff and leaves the columns alone
when every attempt was refused for the same reason.

### Reads never take the repository lock (2026-11-30)

A backup takes a **shared** lock, so a listing can run beside it. The lock that
actually breaks a read is the **exclusive** one taken by
`forget --prune`/`check`, and HomeVault starts a retention prune *itself* right
after every successful backup (`restic_scheduler::apply_retention`). While that
prune runs, a plain `restic snapshots`, `stats`, `diff` or `find` exits with:

```
unable to create lock in backend: repository is already locked exclusively by PID …
```

Measured on restic 0.19.1 against a repository with a retention policy: opening
it, sizing it or pressing **Verify integrity** during its own retention pass
answered `400`, and — because the snapshot pane cleared itself on a failed read —
rendered **"No Snapshots — run your first backup"**. A busy repository looked
like a repository whose backups had vanished.

Two changes, one on each side:

- `ResticService` passes `--no-lock` on every **pure read** (`snapshots`,
  `stats`, `stats --mode restore-size`, `diff`, `find`); the listing also passes
  `--retry-lock=20s` so a lock held for another reason is waited out.
  `--no-lock` is the same mechanism `restic mount` already relies on, and it is
  safe for these commands for the same reason: they only read the index and pack
  metadata, `prune` only deletes packs no remaining snapshot references, and a
  snapshot is written under a temporary name and renamed. The mutating commands
  keep their lock. Pinned by
  `restic::tests::test_every_read_only_command_skips_the_repository_lock`.
- The snapshot and job panes keep the previous rows on a failed read and render
  the server's reason with a **Retry** instead of an empty state
  (`restic.snapshots_failed`, `restic.jobs_failed`, `restic.retry`, ×4 locales;
  `alert` role, so a screen reader announces it). E2E:
  `backup.spec.ts` §16.1.

### Retention: count, age and size

The scheduler applies the repository's policy (or the default `apply_to_all`
policy) after each successful run:

1. `max_age_days` → `forget --keep-within <n>d` first;
2. `max_count` → a second `forget --keep-last` applies the count cap to the
   snapshots that remain. Restic combines keep rules in one command as a union,
   so sending both at once did not enforce the documented caps;
3. `max_size_gb` → measured with `restic stats`, then a `--keep-last` derived
   from the average snapshot size (`plan_keep_last_for_size`), followed by
   `forget --prune`.

Pruning runs once at the final data-moving step. Forget/prune no longer use the
120-second metadata timeout: a healthy large repository can take much longer,
and killing it mid-prune is not a successful retention pass.

`max_size_gb` used to be stored, returned by the API and **never applied**. The
size pass never keeps 0 snapshots and never deletes the newest one: a single
snapshot over the cap is left alone (with a log line) rather than wiped.

### Pre-backup filesystem snapshots

`snapshot_create_before_backup` mounts a ZFS/Btrfs snapshot at
`/tmp/restic-snap-<name>` and backs that up. ZFS dataset names such as
`tank/data` are accepted and must belong to the selected pool; Btrfs uses the
snapshot under `<mount>/.snapshots/<name>`, never a bind mount of the live
subvolume. A failed mount now **aborts the run**: it used to be ignored, so the
backup silently captured an empty mount point, reported success and deleted the
snapshot — the user believed their data was safe. `SnapshotMount` (RAII)
unmounts and removes the directory on every exit path.

## Frontend

- `frontend/src/routes/Restic.svelte` (full i18n coverage; date locale follows UI
  language, not hardcoded `en-US`). The repository detail view can edit stored
  sources, filters and connection details; leaving the password blank preserves
  it, and a changed location/password is verified before persistence.
- `frontend/src/lib/services/api.ts`: all `restic*` methods including schedules,
  retention policies, repository browse mounts
  (`resticMountRepo`/`resticMounts`/`resticUnmount`), `resticReminders` and
  `resticRestorePlan`.
- **Backup reminders banner** — the page opens with a warning when any repository
  is stale (`GET /restic/reminders`), naming the repository and how many days
  since its last successful backup.
- **Browse repository** — the repo detail toolbar offers "Browse repository"
  when the API reports `fuse_available`; the mounted path is shown with an
  "Unmount" button. Without FUSE the card says so (`restic-fuse-missing`)
  instead of showing a button that would answer `503`.
- **Split-view restore dialog** — choosing a snapshot opens a two-pane restore
  view (snapshot tree on one side, destination on the other). Restic's verbose
  restore messages provide live per-file feedback instead of a frozen 5 % bar.
  Before the user
  commits, a **debounced pre-flight** calls `GET /restic/restore-plan` and shows
  the required vs. available space, warning when the snapshot will not fit.
- **Floating progress island** — backups/restores are tracked by a module-level
  Svelte store (`frontend/src/lib/stores/backupJobs.svelte.ts`) rendered by
  `frontend/src/lib/components/backup/BackupProgressIsland.svelte`, mounted once
  in `Desktop.svelte`. Because it lives above the app windows, a running backup
  keeps its progress visible while the user switches apps; `Restic.svelte`
  registers each run with `trackJob(jobId, label, onSettle)` and `onSettle`
  reloads the snapshot/job lists when the run really ends (the start endpoint
  answers before the run, so reloading at that moment would show the previous
  state).

## Invariants

- **A refused mutation is never silent (ROADMAP X.3, 2026-10-24).** Schedule,
  retention-policy and repository create/delete/toggle, backup, restore, check,
  forget, prune, unlock and snapshot delete all report a failure through the
  shared `notifyError` (`frontend/src/lib/utils/notify.ts`), which shows the
  server's own `message`/`error`. The empty `else {}` branches this replaced made
  a refused click look like a click that did nothing.
- Every one of the 29 `restic.rs` handlers requires a session (a past bug accepted
  any non-empty token). Read = `require_auth`; mutations = `require_admin`;
  `check` is `require_auth` but `read_data: true` is admin. Repository passwords
  are AES-GCM sealed at rest with repository-scoped AAD, legacy plaintext rows
  are sealed on read, and no API response returns the plaintext password. The
  legacy `include_password` query flag is accepted but cannot enable disclosure.
- **No blocking restic call on a Tokio worker.** Every handler goes through
  `ResticService::run_restic_op` (`spawn_blocking`, optional timeout:
  `RESTIC_QUERY_TIMEOUT` for metadata, `RESTIC_INIT_TIMEOUT` for `init`, none for
  the data-moving operations, which rely on cancellation instead).
- **The backup job row exists before the run.** `create_backup_job` (status
  `running`) → run → `update_backup_job` (`completed` / `failed` / `cancelled`,
  plus the `snapshot_id` restic reported). The startup reaper
  (`fail_stale_running_jobs`) closes anything left `running`.
- **One backup/restore per repository** (`RepoRunLock`), shared by the manual
  handlers and the scheduler. It is released by `Drop`, so an early return or a
  panic cannot wedge a repository.
- **Nothing unvalidated reaches argv.** New operations must validate every
  positional argument and every path with the `validate_*` helpers in
  `src/restic.rs`; `snapshot_id` in particular is never passed through as-is.
- The scheduler computes `next_run_at` via the `cron` crate and reschedules (and
  marks `failed`) even when a run errors — a single failure must not wedge a
  schedule with a stale `next_run_at`. It also skips (and reschedules) a run
  when another run already owns the repository.
- Backup/restore/verify already emit `ProgressEmitter` progress, so they show in
  the desktop [activity taskbar](./activity.md) with no `restic.rs` change
  (`/api/activity` reads the same `PROGRESS_MANAGER` registry). The floating
  progress island reads the same store, so a run is visible both in the taskbar
  and over the desktop.
- **A pure read never takes the repository lock.** `snapshots`, `stats`,
  `stats --mode restore-size`, `diff` and `find` pass `--no-lock`, so the screen
  keeps working while the automatic retention prune holds the exclusive lock; a
  refused read is reported with a Retry and is never rendered as an empty
  repository. New read commands must follow the same rule
  (`read_only_lock_args()` in `src/restic.rs`), and a mutating command must never
  gain it.
- **The restore pre-flight never blocks the restore.** `GET /restic/restore-plan`
  is advisory: if `restic` or `df` cannot be read, the dialog shows "unknown"
  rather than refusing — the real restore still runs and reports its own error.
- **Reminders are derived, not stored.** `days_since` is computed from the last
  successful backup timestamp (`restic_repo::last_successful_backup_at`); there
  is no separate reminder table to drift out of sync.
- **Editable since 2026-09-12** — `CLAUDE.md`'s frozen-area registry is gone, so
  `Restic.svelte`, the `restic*` api.ts methods, `src/handlers/restic.rs`,
  `src/restic_scheduler.rs`, the schedule/retention repos and the `restic.*`
  i18n section are open to edits. The invariants above stay binding: a change
  keeps the Rust integration + Playwright E2E suites green.

## Related

- [Snapshots](./snapshots.md), [Storage](./storage.md), [API Contract](../API.md)
