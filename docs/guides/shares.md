# Shares (SMB / NFS / FTP / SFTP / WebDAV + ACLs)

**Purpose:** Network file-share management for five protocols plus per-user/group
POSIX-ACL permissions.

## Two authorization layers, on purpose

HomeVault has **two** rights systems and they answer different questions:

| Layer | Stored in | Enforced by | Governs |
|---|---|---|---|
| `resource_shares` grants | `resource_shares` / `resource_group_shares` | every Explorer/WebDAV handler (`deny` < `read` < `write` < `full`, deny wins) | the web Explorer, WebDAV, per-app access, and the `app:explorer` gate |
| POSIX ACL | the filesystem (`setfacl`), mirrored in `share_permissions` | the kernel (Samba, NFS, FTP, SFTP, vsftpd) and the Share permissions card | filesystem access over the network protocols |

A `folder` grant is an Explorer path grant; it is **not** copied to the
filesystem and does not open SMB. A `share` grant is the web counterpart of the
share-level ACL; it does not replace the per-user ACL entry the Shares card
writes. The admin-facing permission card (`/api/permissions`) remains the ACL
editor, with recursive grants, `getfacl` read-back, a CSV report and the
effective-permissions inspector. The Explorer's `chmod` is gated behind a
`full` grant because it rewrites the ACL mask.

This split is deliberate: the network protocols need real kernel ACLs, while
the web Explorer needs a path-prefix model that can express "this folder inside
a share". The two must be kept in sync by the admin when a member needs the
same access over SMB and in the browser. The Explorer never silently widens
the ACL, and the Shares card never silently widens a web grant.

## Backend

Handlers in `src/handlers/shares.rs` and `src/handlers/permissions.rs`. ACL logic
in `src/permissions.rs` (`PermissionService`). Share resolution
`SharesService::get_share(...).path` (must not be a hardcoded `/srv/{name}` guess).

SFTP is architecturally distinct from the other four: it's the SSH file-transfer
protocol, not an FTP variant, so it's served by a second, dedicated `sshd`
process (`homevault-sftp.service`, own port, own config under
`/etc/homevault-sftp/`) rather than by any of the SMB/NFS/FTP/WebDAV daemons —
never the host's real system sshd. Logic lives in `src/sftp.rs`
(`SftpJailService`): per-user chroot jails under `/var/lib/homevault-sftp/jails/`
built from bind mounts of exactly the shares a user has been granted (resolved
from the *same* ACL grants as every other share type — no separate
access-control list), key-only auth (`AuthorizedKeysFile` under
`/var/lib/homevault-sftp/keys/`, `PasswordAuthentication no`), and
`ensure_linux_user` provisioning a real, shell-less (`nologin`) Linux account
on first grant, since regular HomeVault users are DB-only otherwise.

### WebDAV — in-process Rust server (2026-10-14)

WebDAV is **not** a system daemon: it is an axum listener owned by HomeVault
(`src/webdav/`), built on the `dav-server` crate (hyper 1.x, same stack as the
app proxy). The previous implementation generated a Python
`/usr/local/bin/homevault-webdav.py` + a root-owned `homevault-webdav.service`
via `systemctl`; that is gone. `WEBDAV` is a process-wide manager
(`src/webdav/mod.rs`, mirrors `APP_PROXY`) with `start`/`stop`/`reload`;
`reload_if_running` rebuilds the listener after a share change.

- **Filesystem** — `src/webdav/vfs.rs` (`WebdavFs`) implements
  `GuardedFileSystem<WebdavCreds>`. The first URL segment is a share **name**
  (never a path); each request is delegated to a `LocalFs` rooted at that
  share's root, so `..` / symlinks can never leave the share. A cross-share
  `COPY`/`MOVE` is refused. Path mapping is in `src/webdav/fs.rs` (pure,
  unit-tested).
- **Auth** — `src/webdav/serve.rs` reads `Authorization: Basic`, verifies the
  credentials through `AuthService::authenticate` (real HomeVault accounts,
  lockout included) and answers 401 with the standard challenge otherwise.
  `require_auth: false` is the only open mode, and it is opt-in.
- **Per-member grants** — the `share` kind of `resource_shares` is enforced:
  a non-admin caller only reaches the shares named in its grants
  (`ResourceShareRepository::list_for_member`). This is the first consumer of
  the `can_access` layer for shares.
- **Config honored** — `port`, `path_prefix` (mount point), `require_auth`,
  `require_ssl` (reuses the HomeVault TLS certificate; refuses to start when
  TLS is required but not enabled), `locking` (`MemLs` vs `FakeLs`),
  `allowed_methods` (`DavMethodSet`). The default config is closed:
  `WebdavConfig::default()` is port 8082 + `require_auth: true` (the old
  derived default was port 0 + auth off).
- **Lifecycle** — the server runs iff at least one enabled WebDAV share
  exists; `POST /shares/webdav/start|stop|restart` drives `WEBDAV`. Startup
  also calls `cleanup_legacy_service()` to disable and remove the old
  systemd unit + Python script on an upgraded host. mDNS uses
  `crate::webdav::running_port()`, not `unit_active`.

### Config-file injection hardening (2026-10-21)

Every share value that reaches a root-owned config file is now validated
**before** it is formatted into that file, by pure validators in
`src/shares.rs` (`validate_share_name`, `validate_share_comment`,
`validate_share_path`, `validate_nfs_options`, `validate_smb_config`,
`validate_ftp_config`). They run in `SharesService::create_share` /
`update_share` / `delete_share` and in `save_smb_config` / `save_ftp_config`,
i.e. before any `sudo tee`, `systemctl`, `exportfs` or `useradd`, and the
handlers surface them as a `400` naming the offending field.

| Field | Accepted | Why |
|-------|----------|-----|
| `name` | ASCII letters, digits, `-`, `_`, `.`; ≤ 64 chars; no leading `.`, no `..`, not `global`/`homes`/`printers`/`admin$` | becomes an `smb.conf` `[section]` header, an `/etc/homevault/*.json` key and a jail directory (`jail/<name>`) |
| `comment` | one line (no control chars except tab), ≤ 200 chars | `comment = …` is one `smb.conf` line — a newline forged extra directives |
| `welcome_message` (FTP) | one line, ≤ 120 chars | `ftpd_banner=…` is one `vsftpd.conf` line |
| `allowed_users` (FTP) | each non-empty, ≤ 32 chars, no whitespace/control `/ \ :` | one line in `/etc/vsftpd.user_list`, read through `userlist_file` |
| `path` | absolute, no whitespace/control/`( ) , # ;`, no `..` | first column of `/etc/exports` and of the SFTP `/etc/fstab` bind entry — a space shifts columns, `)`/`#` rewrite the option list |
| `options` (NFS, per share) | one token each: no whitespace/control/`( ) , # " '`, ≤ 16 entries | merged with the service defaults by class, then written as `path client(opt1,opt2)` |
| NFS global `networks` | non-empty; `*` or a CIDR/IP/hostname; no whitespace/control/`( ) , # " ' [ ] ; \`, ≤ 64 chars | each entry becomes a client clause; a space or `)` forged another clause |
| NFS global `default_access` / `root_squash` / `version` | `rw`\|`ro` · `root_squash`\|`no_root_squash`\|`all_squash` · `auto`\|`3`\|`4`\|`4.1`\|`4.2` | access/squash are written to `/etc/exports`; the version is applied to `[nfsd]` in `/etc/nfs.conf`, never as a `vers=` export option |
| NFS global `security_flavor` | `sys`\|`krb5`\|`krb5i`\|`krb5p` | written as `sec=…`; Kerberos requires an explicit v4/4.1/4.2 and a configured keytab |
| SMB global | `workgroup` one line ≤ 15, `security_mode` ∈ {user, share, ads} (`server` refused), `ads` requires a DNS `realm` + valid `idmap_range`, `protocol_version` ∈ {SMB2, SMB3} (**NT1 refused**), masks 3-4 octal digits, `additional_params` = allowlisted `key = value` | `[global]` directives are one line each; ADS renders realm/idmap/winbind/ACL mapping, SMB1 is deprecated |
| FTP ports | `port`/passive bounds non-zero u16, `passive_ports` = `min` or `min-max` with min < max, `max_clients` ≥ 1 | parsed then formatted into `vsftpd.conf` |

`PathGuard` still applies downstream (it guards the *filesystem* operations of
the share's own content); these validators guard the *config files* — a share
whose path is outside the allowed roots is rejected later, not here.

### NFS exports are rewritten, not appended around (2026-10-21)

`/etc/exports` is now handled through one pure parser/generator pair
(`parse_nfs_export_line`, `nfs_export_line`), so every mutation rewrites
exactly one line:

- **disable** prefixes the line with `# homevault-nfs-disabled:<name>` and
  **enable** strips it again, followed by a best-effort `exportfs -ra`. The
  old toggle ran `exportfs -o rw /<name>` / `exportfs -u /<name>` — a
  no-op/wrong-shape call that changed only the in-memory export table, so a
  disabled share silently came back on the next reload or reboot. Tagged lines
  are parsed back as *disabled* shares, so the UI keeps listing them.
- **delete** and **update** resolve the single matching line by parsed share
  name and rewrite only that line — the old code removed/replaced *every* line
  whose path basename matched, so two exports `/data/media` and `/backup/media`
  silently deleted each other. A name that matches several exports is now an
  explicit `400` listing the colliding paths instead of a wrong-line edit.
- Every generated line ends with `# homevault-nfs-share:<name>`. `exportfs`
  accepts the inline comment, and the parser uses it instead of the path
  basename. Without it, creating `hvnfs` at `/mnt/pool/share` came back as
  `share`, so later update/delete calls targeted a name that did not exist.
  Untagged legacy lines keep the basename fallback and gain the tag on their
  next rewrite.

### NFS Kerberos (P2-2, 2026-11-05)

`security_flavor` selects `sec=sys` (default), `krb5`, `krb5i` or `krb5p`.
Kerberos is written as a `sec=` option on every export and is refused unless
the version is explicitly 4, 4.1 or 4.2 — `auto` cannot guarantee the kernel
negotiates v4. Saving a Kerberos flavor also requires
`/etc/krb5.keytab` and either `rpc.svcgssd` or `gssproxy`; a missing stack is
an `Unavailable` refusal, not an export that silently mounts as AUTH_SYS.
`idmapd`/`rpc.idmapd` must be configured by the operator for UID/GID mapping;
HomeVault does not write `/etc/idmapd.conf`.

### Global SMB/NFS config is applied, not just persisted (2026-11-05)

Two “config fields that went nowhere” were closed. The rule now is: **a field
that is persisted must be rendered, or it must not exist in the API.**

**NFS.** `NfsConfig` (`src/shares.rs`) advertised `networks`,
`default_access`, `version`, `root_squash` and `custom_options`, and
`save_nfs_config` only wrote `/etc/homevault/nfs.json`; `nfs_export_line`
always emitted `path *(rw,sync,no_subtree_check)`. The fields are now part of
the generated line:

- `networks` becomes one client clause per entry
  (`path 192.168.1.0/24(opts) 10.0.0.0/8(opts)`);
- `default_access` and `root_squash` seed the option list
  (`rw`/`ro`, `root_squash`/`no_root_squash`/`all_squash`);
- `version` is applied through `nfsconf --set nfsd vers3|vers4|vers4.0|vers4.1|vers4.2`.
  nfs-utils 2.6 removed `vers=` from `/etc/exports`; writing it there made
  `exportfs -ra` reject the entire file. An active `nfs-server` is restarted so
  `rpc.nfsd` reads the new versions immediately; a stopped service stays stopped;
- `custom_options` are appended after `validate_nfs_options`;
- per-share options **override by class** (access, sync, subtree, squash,
  `sec=`) without reordering the line. Per-share `vers=`/`nfsvers=` is refused
  because protocol versions are service-wide; legacy tokens are stripped on
  the next rewrite;
- `save_nfs_config` re-renders every export line in `/etc/exports` (the file
  is HomeVault-owned) and runs `exportfs -ra`, so saving the service form now
  changes the real exports.

`version` defaults to **`auto`** (all versions supported by the host); an
explicit 3/4/4.1/4.2 enables only that generation. `validate_nfs_config`
rejects an empty network list, an unknown version/squash value, and any
network token that could open a second client clause.

**SMB.** `security_mode` accepts **user**, **share** and **ads**. ADS is a
real join path now: it requires a `realm` and an `idmap_range`, renders
`security = ads`, `realm`, `idmap config * : backend = tdb`, the idmap range,
`winbind use default domain = yes` and the Windows-ACL trio
(`vfs objects = acl_xattr`, `map acl inherit = yes`,
`store dos attributes = yes`). `server` (trusted-domain member) is still
refused. A config with ADS but no realm, or with an invalid realm/idmap range,
is refused before the file is written; a legacy config whose realm disappeared
is normalized to `user` with a log warning.
`POST /api/shares/smb/domain/join` runs `net ads join -U <account>` and
`POST /api/shares/smb/domain/leave` runs `net ads leave`; the password is
written on **stdin**, never in argv or the audit log, and a host without
winbind gets a named refusal instead of a half-configured `security = ads`.
`protocol_version` accepts **SMB2/SMB3** only (NT1 is gone), and `smb.conf`
now receives both `server min protocol` and `server max protocol = SMB3`.
`additional_params` are real `[global]` directives behind a short allowlist
(`SMB_EXTRA_KEYS`), so `include`, section headers and unknown keys are refused.
`multichannel` adds the `server multi channel support = yes|no` toggle (off by
default; the UI explains that it needs a switch and two links). **Windows
network discovery** (`ws_discovery`, on by default) is applied by
`src/ws_discovery` — a sandboxed `wsdd2` unit, not a `smb.conf` directive; the
card reports when the package is missing. The reliability
switches are first-class too: **durable handles** (`durable handles`),
**transport encryption** (`server smb encrypt = off|desired|required`),
**server signing** (`server signing = off|desired|mandatory`), **strict sync**,
**AIO read/write size**, `use sendfile`, and the three oplock levels. Enabling
durable handles disables cross-protocol file locking, and `strict sync` trades
throughput for durability; both hints are in the UI. A config file written by
an older build with `server` or `NT1` is normalized to `user`/`SMB3` when it is
read (`normalize_smb_config`), with a warning in the log, so the form never
renders an empty select. Invalid `smb_encrypt`, `server_signing` or AIO sizes
are normalized the same way.

**Config writes are atomic and validated.** `write_config_file` now writes a
temporary file in the same directory, `fsync`s it, renames it over the target
(never `remove` then `rename`), and `fsync`s the parent directory. A `.bak` of
the previous content is kept next to `smb.conf`/`/etc/exports`. A candidate
`smb.conf` is checked with `testparm -s` **before** it replaces the working
file, so a malformed save is refused instead of taking SMB down. At startup
`SharesService::self_heal_smb_config` restores an empty/invalid `smb.conf`
from its `.bak` (or the HomeVault defaults) when one exists, and leaves a valid
file untouched.

**FTP.** `allowed_users` was the same kind of ghost: persisted in `ftp.json`
and never read. It is now written to `/etc/vsftpd.user_list` and wired through
`userlist_enable` / `userlist_deny=NO` / `userlist_file`; an empty list keeps
the historical “every local account” behaviour (`userlist_enable=NO`). The
whole `vsftpd.conf` is rendered by one pure `ftp_config_text`.

All three renderers destructure their config struct exhaustively
(`smb_global_params`, `nfs_export_line`, `ftp_config_text`): **adding a field
without rendering it is a compile error**, and the tests
`test_smb_global_params_renders_every_field`,
`test_nfs_export_line_applies_networks_and_share_overrides` and
`test_ftp_config_text_renders_every_field` pin the output.
`test_smb_config_deserializes_without_multichannel` keeps old `smb.json` files
loadable (`#[serde(default)]`), and
`test_write_config_file_replaces_atomically_and_keeps_a_backup` /
`test_self_heal_restores_an_empty_smb_conf_from_its_backup` pin the durability
contract.

### Windows network discovery (WS-Discovery, 2026-11-08)

`ws_discovery` is a boolean in `SmbConfig` (default **on**, like DSM's Windows
network discovery) but it is **not** a `smb.conf` directive: `smb_global_params`
deliberately ignores it. The setting is applied by `src/ws_discovery.rs` through
`wsdd2` (`/usr/sbin/wsdd2`), which only advertises the appliance's NetBIOS name
and workgroup — no share or file is exposed.

- `apply(enabled, workgroup)` writes `/etc/systemd/system/homevault-wsdd.service`
  (sanitized host/workgroup, `DynamicUser=yes`, `NoNewPrivileges`,
  `ProtectSystem=strict`, a narrow `RestrictAddressFamilies`), then
  `daemon-reload`, `enable` and `restart`. Turning it off disables the unit and
  removes it.
- The SMB save path calls it **best-effort**: a host without `wsdd2` still saves
  SMB, and the card reports the reason (`GET /shares/ws-discovery`).
- The unit is reconciled once at startup when the saved config has it on.
- `wsdd2` is installed by the installer as an optional package and listed in
  `dependencies.rs`; the card says "wsdd2 is not installed" rather than showing
  a switch that cannot work.
- Tests: `src/ws_discovery.rs` unit tests (NetBIOS sanitization/truncation, unit
  body, injection), `tests/shares_integration.rs`
  (`test_ws_discovery_status_requires_admin`), E2E Shares 4.9b.

### Blocking work is off the async runtime (2026-10-21)

`SharesService` is entirely synchronous (file IO + `sudo`
`tee`/`systemctl`/`exportfs`) and `SftpJailService::rebuild_jails` shells out
per grant. Handlers no longer call either directly:

- `run_share_op(op, closure)` in `src/handlers/shares.rs` runs every service
  call on `spawn_blocking` under a 30 s `tokio::time::timeout`.
- `rebuild_jails` is split in two phases — resolve the desired state from the
  DB (async), then reconcile accounts/mounts/fstab on `spawn_blocking` — under
  a 120 s timeout. `list_grantees` and `set_authorized_key` are wrapped the
  same way.
- A hung `mount --bind`/`systemctl` now returns a clean error naming the
  operation and its timeout instead of pinning a runtime worker forever.

| Endpoint | Auth | Notes |
|----------|------|-------|
| `GET /shares` | admin | list shares |
| POST | `/shares` | admin | create (`share_type` incl. `sftp`) |
| `GET /shares/{name}/{share_type}` | admin | get |
| `PUT /shares/{name}/{share_type}` | admin | update |
| `PUT /shares/{name}/{share_type}/toggle/{enabled}` | admin | enable/disable |
| `DELETE /shares/{name}/{share_type}` | admin | delete |
| `GET/PUT /shares/smb\|nfs\|ftp\|webdav\|sftp/config` | admin | service config |
| `POST /shares/{share_type}/start\|stop\|restart` | admin | service control |
| `GET /shares/sftp/users` | admin | list users with SFTP access + key status |
| `PUT /shares/sftp/users/key` | admin | set a user's SFTP public key (`{ username, public_key }`) |
| `POST /shares/sftp/rebuild` | admin | reconcile SFTP jails against current ACL grants |
| `GET/POST /shares/{name}/{share_type}/permissions` | admin | list/grant ACL |
| `DELETE /shares/{name}/{share_type}/permissions` | admin | revoke ACL (`{ grantee_type, grantee_name }`) |
| `POST /shares/{name}/{share_type}/permissions/sync` | admin | re-apply ACLs |
| `GET /users/{username}/permissions` | admin | user's permissions |

`share_type` ∈ {`smb`, `nfs`, `ftp`, `webdav`, `sftp`}.

### Per-share size quota (2026-10-31, QW-07)

One folder may not grow past a ceiling. The **intent** is stored per
`(share name, protocol)` in `share_quotas` (migration 066); the **enforcement**
is the filesystem's — ZFS `refquota`, a Btrfs qgroup, or an XFS project quota —
so the limit also binds clients writing over SMB/NFS and not just the web UI.
A share on a filesystem that cannot cap one directory says so and the card hides
the field. Endpoints and the detection matrix:
[Quotas → Per-share quotas](./quotas.md#per-share-quotas-2026-10-31-qw-07).

The Shares card shows a **Size quota** action per share
(`data-testid="shares-quota-btn"`), the `used of quota` bar when a ceiling is
set, and the reason when it cannot be enforced.

### Per-share recycle bin (unified with the Explorer Trash)

An SMB share can keep a copy of everything a network client deletes, so a file
deleted over the network is recoverable from the **same Trash screen** the web
Explorer uses instead of vanishing silently.

- **One folder, two deletion paths.** The recycle repository is
  `RECYCLE_DIR_NAME` (`= crate::browser::TRASH_DIR_NAME`, `.homevault-trash`),
  a folder at the top of the share's own root. That is exactly the folder the
  Explorer's Trash view already reads, so a network delete and a web delete
  converge on one list — restore a network-deleted file from the web UI and it
  goes back to its original path via the usual `.trashinfo` sidecar.
- **State lives in `smb.conf`, not in a new column.** A share recycles when its
  `[section]` carries a marked block:
  ```ini
  # homevault-recycle:begin
    vfs objects = recycle
    recycle:repository = .homevault-trash
    recycle:keeptree = yes
    recycle:versions = yes
    recycle:touch = yes
    recycle:maxsize = 0
    recycle:exclude = *.tmp, *.temp, *.swp, .DS_Store, Thumbs.db
    recycle:directory_mode = 0700
  # homevault-recycle:end
  ```
  `smb_recycle_block()` / `apply_recycle_to_section()` / `section_has_recycle()`
  in `src/shares.rs`. Enabling inserts the block if absent, disabling removes
  exactly those lines and nothing else, and enabling twice is a no-op — a
  hand-added `veto files` or any other directive in the section survives the
  round-trip. `parse_smb_config` skips `#` lines so the markers never leak into a
  share's displayed `options`.
- **No second source of truth.** `SharesService::get_smb_recycle_map()` derives
  the per-share on/off state by scanning the live `smb.conf` for the markers, so
  the UI never disagrees with the file the daemon actually reads. A
  mutation validates the share name first (`validate_share_name`, so a name with
  `..` cannot forge an extra section) and reloads `smbd` best-effort.
- **The share roots feed the Trash roots.** `SharesService::smb_share_paths()`
  returns every configured share path; `crate::trash::roots_from` adds
  `<share>/​.homevault-trash` to the trash roots the Explorer lists, for every
  user (a non-admin still recovers what they deleted over the network).

| Endpoint | Auth | Notes |
|----------|------|-------|
| `GET /shares/smb/recycle` | admin | `{ shareName: bool }` map derived from `smb.conf` |
| `PUT /shares/{name}/smb/recycle` | admin | body `{ enabled: bool }`; rewrites that share's section, reloads `smbd` |

The Trash **retention policy** (how long deleted files are kept, and the size
ceiling) is a separate, appliance-wide setting owned by the Explorer — see
[Explorer → Trash retention](./explorer.md#trash-retention--auto-purge-2026-10-29).

**SFTP grant order matters:** a share-permission grant applies a real `setfacl`
entry for the grantee, which requires that user to already exist as a real
Linux account — so a user's SFTP key must be set (`PUT /shares/sftp/users/key`,
which provisions the account) *before* granting them a share, not after.
Granting first fails with a `setfacl` error.

## Deadlines on every host tool (2026-10-24, ROADMAP X.2)

The handlers already wrap a share operation in `run_share_op`
(`spawn_blocking` + `tokio::time::timeout`), but that outer timeout only stops
**waiting** for the `spawn_blocking` future — it does not kill the `sudo
systemctl`/`exportfs`/`tee` child, which keeps the blocking thread pinned. Every
host command of this module now carries its own deadline, so the child is killed
at the ceiling:

| Call | Deadline | Why |
|---|---|---|
| `sudo tee`/`sudo tee -a`, `sudo mkdir -p` | `SHARES_WRITE_TIMEOUT` 30 s | a config write; `run_timed_with_stdin` feeds the body and closes stdin |
| `systemctl start/stop/restart/reload`, `exportfs -ra`, `nfsconf --set nfsd …` | `SHARES_SERVICE_TIMEOUT` 60 s | a real service start can wait on its dependencies |

`run_command` keeps a non-zero exit as *data* (the callers either surface the
stderr or only care that the reload ran). A source guard
(`test_no_subprocess_of_this_module_runs_without_a_deadline`) fails if a bare
`.output()`/`.spawn()`/`.status()`/`wait_with_output()` comes back.

## Frontend

- **A refused mutation is never silent (ROADMAP X.3, 2026-10-24).** Service
  start/stop/restart, the five protocol config saves, SFTP key add/save and
  rebuild, share create/delete/toggle and ACL grant/revoke/sync all report a
  failure through the shared `notifyError` (`frontend/src/lib/utils/notify.ts`),
  which shows the server's own `message`/`error` under a translated fallback;
  the config saves also confirm with `notifySuccess`. The empty `else {}`
  branches this replaced made a refused click look like a click that did
  nothing — never reintroduce one.
- `frontend/src/routes/Shares.svelte` (uses `$state(...)` for all reactive
  fields — plain `let` would not trigger UI updates). The SFTP tab includes an
  "Add SFTP user" free-text form (not restricted to existing grantees) so a
  user's key can be set before any share grant exists — see grant-order note
  above.
- `frontend/src/lib/services/api.ts`: `getSharePermissions`,
  `grantSharePermission`, `revokeSharePermission`, `syncSharePermissions`, and
  the generic `delete(..., body)` used by revoke. SFTP config/user endpoints go
  through the generic `get`/`put`/`post`, no dedicated methods.
- The SMB tab shows a **Recycle bin** card (`data-testid="shares-recycle"`) with
  one optimistic toggle per SMB share; a rejected change reverts the switch and
  reports through `notifyError`. The SMB recycle endpoints use the generic
  `get`/`put`, no dedicated api.ts method.
- WebDAV access URL is assigned in a live code path (a past bug had it inside an
  `{#if false}` block).
- The create dialog keeps missing name/path/protocol errors next to its fields
  and sends no request. Quota capability reasons are data rather than API error
  envelopes, so the card passes them through `localizeServerMessage`; the
  ext4, plain-Btrfs-folder and missing-`prjquota` sentences are translated in
  all four locales.

## Invariants

- **Every value written into a root-owned config file is validated first.**
  `validate_share_name` / `validate_share_comment` / `validate_share_path` /
  `validate_nfs_options` / `validate_smb_config` / `validate_ftp_config` run
  inside `SharesService` before any `sudo tee`, so *any* caller (handlers,
  cache-share sync, ransomware auto-disable) is covered — never format an
  unvalidated share field into `smb.conf`, `/etc/exports`, `vsftpd.conf` or
  `/etc/fstab`. The SFTP jail code reuses `validate_share_path` /
  `validate_share_name` for its fstab line and for grantees' usernames.
- **`/etc/exports` is parsed and re-serialised through one pure pair**
  (`parse_nfs_export_line` / `nfs_export_line`); a mutation rewrites exactly
  one line and a name matching several exports is a `400`, never a
  multiple-line rewrite. Disabled exports stay in the file behind the
  `# homevault-nfs-disabled:<name>` tag so the state survives reboots.
- **The SMB recycle bin is one marked block in one share section, and its
  folder is the Explorer Trash folder.** Enable/disable rewrites only the
  `# homevault-recycle:begin … # homevault-recycle:end` block via
  `apply_recycle_to_section`; never append a bare `vfs objects = recycle` line
  (that would fight a hand-added `vfs objects`, and disabling could not remove
  it cleanly). The repository is `crate::browser::TRASH_DIR_NAME`, so a network
  delete lands where the web Explorer already looks — do not introduce a second
  recycle folder name or a persisted per-share flag that could drift from
  `smb.conf`.
- **No `SharesService`/`SftpJailService` call runs inline in an async
  handler.** They go through `run_share_op`/`run_jail_rebuild`
  (`spawn_blocking` + timeout). `SftpJailService::rebuild_jails` keeps its
  async DB resolution phase separate from its blocking reconciliation phase —
  keep that split when touching it.
- **Every host command carries a deadline** (see above): `run_command` /
  `run_timed_with_stdin` are the only allowed shapes. The handler's outer
  `tokio::time::timeout` stops waiting but does **not** kill the child, so a
  bare `.output()` in this module is a regression the source guard test catches.
- **A refused mutation is never silent** (ROADMAP X.3, 2026-10-24): every
  action reports its failure through `notifyError` (server `message`/`error`).
- **WebDAV has no systemd unit.** Never reintroduce `systemctl` calls for the
  `webdav` protocol, a generated `homevault-webdav.py`, or a root-owned DAV
  process. `SharesService::start/stop/restart_service(Webdav)` returns an
  error on purpose; the routes go through `crate::webdav::WEBDAV`. The share
  table and per-member grants are the boundary — a URL's first segment is a
  share *name*, and `WebdavFs` re-checks the caller's grant on every
  operation, including both sides of `COPY`/`MOVE`.
- **All** Shares endpoints require `require_admin` (a past bug accepted any
  non-empty token on `handle_shares_list`/`handle_share_get`; they now use
  `require_admin`, like every other handler in `src/handlers/shares.rs`).
- `grantSharePermission` applies the real POSIX ACL **before** writing the DB row,
  so a failed ACL application does not leave a phantom "granted" permission.
- `revokeSharePermission` deletes the DB row even if the filesystem ACL removal
  fails (so a stale permission can still be cleaned from the UI).
- ~~**Known bugs in the ACL layer (not SFTP-specific, reported not fixed):** a
  grant with `recursive: true` fails outright (`setfacl` error from
  `set_default_acl`) and is never persisted; the "rw" permission option grants
  no execute/traverse bit, which makes it unusable on a directory (every share
  is one) — use "rwx" for real read-write directory access.~~
  **Both are already fixed in the code** (stale note, re-read on 2026-10-12;
  the ACL half still needs a live-host confirmation before it can be called
  verified — see `TESTING.md` → "Remaining to test as a priority"):
  `AclService::set_default_acl` (`src/acl.rs`) now passes `-d -m` in that
  order — `setfacl`'s parser takes the element after `-m` as its value
  regardless of a leading dash, so the old `-m -d spec` fed it the literal
  `-d` as the ACL spec; and `PermissionService::apply_permission_to_path`
  (`src/permissions.rs`) forces the execute bit on when the share path is a
  directory, in the ACL actually written to disk only — the persisted
  `permission` string (what the UI shows) is untouched.
  **Since 2026-11-08 the recursive grant really walks the tree**:
  `set_acl_recursive` / `set_default_acl_recursive` / `remove_acl_recursive`
  replace the old root-only behaviour, still bounded by
  `MAX_RECURSIVE_ENTRIES` and never following symlinks. The private root
  `.homevault-trash` repository is excluded: Samba creates it for the deleting
  user with mode `0700`, so an unprivileged service cannot traverse it, and
  copying another member's deleted files into a new ACL scope would be a
  privacy leak. A user-created folder with that name below the root remains
  ordinary share content.
- `handle_user_delete` (`src/handlers/users.rs`) calls
  `SftpJailService::purge_user` directly rather than via `rebuild_jails`,
  because `rebuild_jails` only reconciles jails for users that still exist.
  (The companion half of the old note — that a deleted user's direct share
  permissions were "logged as revoked but never actually are" — is **fixed as
  of 2026-10-12**: `handle_user_delete` now calls
  `PermissionService::revoke_all_user_permissions`, which removes the real
  ACLs and the `share_permissions` rows. See [Users](./users.md) →
  Invariants.)
- `SftpJailService::ensure_linux_user` clears the locked-password flag
  `useradd` leaves on a fresh account (OpenSSH rejects a locked account even
  for pubkey-only auth) — with a random, discarded password, never for an
  account that already existed.
- `authorized_keys` files are `0644`, not `0600` — OpenSSH's unprivileged
  pre-auth worker reads them directly and can't open a `0600` file it doesn't
  own; a public key isn't a secret, so this is safe.
- **Editable since 2026-09-12** — `CLAUDE.md`'s frozen-area registry is gone, so
  `Shares.svelte`, the permission api.ts methods, `src/handlers/shares.rs`,
  `src/handlers/permissions.rs`, `src/permissions.rs`, `src/sftp.rs` and the
  SFTP line in `handle_user_delete` are open to edits. The invariants above stay
  binding: a change keeps the Rust integration + Playwright E2E suites green.

## Time Machine over SMB (2026-10-31, ROADMAP P2.1)

macOS backs up over SMB today; AFP is not used and not shipped. Turning Time
Machine on for a share therefore means three things, and nothing else:

1. **One managed block in `smb.conf` per share** (`src/shares.rs`). Both
   per-share VFS features — the recycle bin and Time Machine — render into a
   **single** `# homevault-smb-vfs:begin … end` block, because `vfs objects`
   may only be set once per share section. The Time Machine block carries the
   recipe `vfs_fruit` documents:

   ```ini
   vfs objects = fruit streams_xattr            # 'recycle' appended when enabled
   fruit:time machine = yes
   fruit:time machine max size = 500G           # 0 = no ceiling
   fruit:metadata = stream
   fruit:model = MacSamba
   fruit:posix_rename = yes
   fruit:veto_appledouble = no
   fruit:wipe_intentionally_left_blank_rfork = yes
   fruit:delete_empty_adfiles = yes
   ```

   `fruit` is listed **before** `streams_xattr` (the order the module
   documents), and the recycle module is appended last so a network delete is
   offered the fruit-handled stream before the recycle module captures it.
   Lines an admin added by hand are preserved verbatim; toggling either
   feature rewrites only this block. A legacy `# homevault-recycle:begin`
   block is still recognised, so an existing install upgrades in place
   instead of stacking a second block.

2. **A maximum size, in GiB** (`fruit:time machine max size`). Empty means
   `0`, i.e. macOS grows until the share is full. The ceiling is validated
   (1 PiB) so a typo cannot become a Samba value it reads differently.

3. **A Bonjour advertisement** so the share appears in *System Settings →
   Time Machine* without typing an address — see
   [mDNS](./mdns.md#time-machine-_adisk_tcp-2026-10-31-roadmap-p21).

Screen: Shares → **SMB** tab → *Time Machine* card, one row per SMB share
(`GET /api/shares/smb/time-machine`, `PUT /api/shares/{name}/smb/time-machine`).
The toggle is optimistic and **rolls back** when the server refuses, so the
switch never shows a state the generated config does not have.

**What is deliberately not claimed:** a real macOS first/incremental backup
cannot run in CI. The generator is unit-tested against the documented recipe,
and the mDNS advertisement is unit-tested for its shape, but "a Mac backs up
successfully" is an acceptance test to run on hardware, not a claim this guide
makes.

## Per-share snapshots

A share can be snapshotted on its own, with its own GFS retention, from
Storage → Snapshots → New schedule → **Snapshot target**. The schedule stores
the share name and protocol (not its path), resolves the current path on every
run, and lists/restores only the snapshots that cover that share. See
[Snapshots](./snapshots.md#per-share-snapshots-p1-12-2026-11-05).

## Related

- [Explorer](./explorer.md), [Storage](./storage.md),
  [Snapshots](./snapshots.md), [API Contract](../API.md)

## Drop-in hardening — P0/P1/P2 (2026-11-08)

This pass closes the gaps found by comparing the code with DSM 7.4's shared
folder model. The persisted model is still one record per protocol; the new
**logical share** layer groups records by `(name, path)` for the UI and the
grant API.

### P0 — identity, SMB access and real enforcement

| Change | Where | Behaviour |
|---|---|---|
| Samba credential provisioning | `src/host_accounts.rs`, `src/auth/service.rs` | User creation provisions a bare Linux account, sets its Linux password and creates/updates the Samba passdb entry (`smbpasswd -a -s`). Password change, lock/unlock and delete keep the Samba side in step. Failures are logged, never silently treated as success. |
| Per-share SMB access | `src/shares.rs` (`SmbShareAccess`, `smb_valid_users`) | Every `[share]` gets `valid users = @homevault_admin <users/groups>` generated from `share_permissions`, plus `read only` and an optional per-share `guest ok`. Grant/revoke rewrites just that section and reloads `smbd`. A share with no grants is admin-only, never open. The global `allow_guest` no longer silently opens every share: guest access is opt-in per share (and adds the Samba `nobody` guest account to `valid users`). |
| `resource_shares` enforcement | `src/webdav/serve.rs`, `src/webdav/vfs.rs`, `src/handlers/explorer.rs` | WebDAV uses the effective level (direct ∪ group, `deny` wins) and distinguishes `Read` from `Write`; `deny`, `read`, `write` and `full` now mean what they say. A non-admin Explorer session is limited to its own home plus effective `folder`/`share` grants — `PathGuard` alone is no longer the boundary — and list/download require `read` while upload/mkdir/rename/copy/move require `write`/`full`. A legacy `share_permissions` row (the ACL mirror) is still honoured as a fallback when no `resource_shares` row exists, so an upgrade does not silently revoke an ACL-only user. |
| FTP jails | `src/ftp.rs`, `src/config/paths.rs` | Each FTP grantee gets `{DATA_DIRECTORY}/ftp/jails/<user>/<share>` bind mounts of exactly the granted FTP shares and a vsftpd `user_config_dir` entry (`local_root`, `chroot_local_user=YES`, `write_enable`, `dirlist_enable`, `download_enable`). The old `ftp_shares.json` entries are no longer decorative. `chroot` is forced on: a `local_root` without it would expose the whole host. Because vsftpd has one boolean per user, a grantee with several shares gets the strictest value (`write_enable`/`dirlist_enable`/`download_enable` are enabled only when every mounted share allows it). Shell-less HomeVault accounts authenticate through `/etc/pam.d/homevault-ftp` (normal password/account/session checks plus `/etc/ftpusers`, without `pam_shells`), and reconciliation creates their missing private passwd home because vsftpd enters it before applying `local_root`. |
| Guardrails | `src/setup.rs` | Sudoers grants for `smbpasswd`, `net ads join/leave`, the FTP jail/user-conf globs and the ACL paths; no unscoped binary. |

### P1 — logical shares, NFS rules, POSIX ACL editor, matrix

| Endpoint | Auth | Notes |
|---|---|---|
| `GET /api/shares/definitions` | admin | one row per `(name, path)` with `protocols[]`, `enabled`, `conflicts[]` |
| `POST /api/shares/definitions` | admin | `{name,path,comment?,protocols:[…],read_only?,guest_ok?,restrictions?}` — creates every binding, rolls back on failure, refuses a second path for an existing name. The Shares page uses it for the create form, which now shows one checkbox per protocol instead of a single select. |
| `POST /api/shares/{name}/bind` | admin | adds one protocol to an existing logical share (same path) |
| `DELETE /api/shares/{name}/bind/{type}` | admin | removes one binding, leaves the folder and other bindings |
| `GET/POST/DELETE /api/shares/{name}/permissions` | admin | one grant applied to **every** binding of that logical share |
| `POST /api/shares/{name}/permissions/sync` | admin | re-applies the stored ACLs on every binding |
| `GET /api/shares/permissions` | admin | flat matrix of every grant |
| `GET /api/shares/permissions/report` | admin | CSV export (`text/csv`, quoted fields) |
| `GET/PUT /api/shares/{name}/{type}/acl` | admin | live POSIX access + default ACL editor; `recursive` walks the tree |
| `GET/PUT /api/shares/{name}/nfs/rules` | admin | per-client NFS rules `{client, access, options}`; `[]` restores the global networks |
| `GET /api/users/{username}/permissions/effective` | admin/self | direct + group grants (Permission Inspector equivalent) |

**Recursive means recursive.** `PermissionService::apply_permission_to_path`
now calls `set_acl_recursive` and `set_default_acl_recursive`; revoke and sync
use the same scope. `AclService::MAX_RECURSIVE_ENTRIES` (100,000) refuses a
pathological tree with a clear error instead of running past the deadline.
The editor is POSIX-only by design: Windows ACLs are not simulated. A future
Windows ACL layer must not be presented as a POSIX ACL with a different label.

**NFS rules.** `nfs_export_line` emits one client clause per rule when a
share has rules, and falls back to the global `networks` list otherwise.
Per-client `ro`/`rw` overrides the default; extra options are validated by
`validate_nfs_options`. `security_flavor` (`sys|krb5|krb5i|krb5p`) is rendered
as `sec=…` and refused with `version=auto`/`3`.

### P2 — advanced restrictions, Previous Versions, AD/Kerberos

- **Advanced restrictions** (`ShareRestrictions`, `disable_browsing`,
  `disable_modification`, `disable_download`) are stored with the share and
  enforced by WebDAV (every guarded operation), FTP (`dirlist_enable`,
  `write_enable`, `download_enable`) and the Explorer's list/download/upload/
  delete routes. SMB has no portable equivalent; POSIX/ACL remains the SMB
  result. Administrators are exempt, matching DSM.
- **Previous Versions** adds a managed `shadow_copy2` block per SMB share
  (`GET /api/shares/smb/previous-versions`,
  `PUT /api/shares/{name}/smb/previous-versions`). The defaults target ZFS
  (`.zfs/snapshot`, `%Y-%m-%d_%H:%M:%S`); a Btrfs host can edit those two
  lines in the managed block and the next toggle preserves them.
- **AD/Kerberos SMB** accepts `security_mode=ads` only with a DNS realm and a
  valid idmap range, renders `realm`, `idmap config *`, winbind and ACL mapping
  directives, and exposes `POST /api/shares/smb/domain/join|leave` (password on
  stdin, never argv). A real DC/keytab validation remains an acceptance test
  for hardware, not a claim of this guide.
- **NFSv4 Kerberos** adds the `security_flavor` field and `sec=` rendering; it
  refuses Kerberos with `auto`/v3 and documents the keytab requirement.

### Invariants added by this pass

- A grant/revoke always updates Samba's `valid users` for SMB and rebuilds the
  FTP jails for FTP; the database row alone is not the feature.
- The WebDAV `deny` level is never treated as "no row": a present `deny` is a
  refusal, a missing row is a refusal, and only `read`/`write`/`full` allow.
- The Explorer's non-admin roots are `home ∪ folder grants ∪ share grants`.
  Never fall back to `PathGuard.allowed_roots()` for a member. The Trash
  list/restore/purge/empty handlers use the same filtered set
  (`trash_roots_for_session`), so a member cannot list another share's
  `.homevault-trash`.
- A logical share has exactly one path. `POST /shares/definitions` refuses a
  name already used at a different path; use `bind` to add protocols.
- NFS protocol versions live in `/etc/nfs.conf`, never in `/etc/exports`; the
  inline `# homevault-nfs-share:<name>` comment is the durable identity that
  lets update/delete address a share whose folder basename differs.
- Disabling SMB writes both `available = no` and `browseable = no`.
  `browseable` alone only hides the share from discovery and does not revoke
  direct access.
- FTP's dedicated PAM service is the only supported authentication path for
  shell-less share users. Do not add `nologin` to `/etc/shells` or weaken the
  host SSH policy to make FTP work.
- `setfacl -R` is never used as a blanket; recursive walks are bounded,
  never follow symlinks out of the share, and skip the private root recycle
  repository.
- `shadow_copy2` is a per-share managed block; enabling it never deletes a
  hand-added `vfs objects` line.
