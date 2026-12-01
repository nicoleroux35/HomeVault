# Docker

**Purpose:** Manage containers, images, networks, and Docker Compose projects via
the local Docker daemon. Most mutations require admin. **Editable since
2026-09-12** — `CLAUDE.md`'s frozen-area registry is gone, so `Docker.svelte`
(and `src/docker.rs`, `src/compose.rs`, `src/app_catalog/*`, `src/app_proxy/*`,
`catalog/`) is open to edits; the invariants below still bind. `Docker.svelte`
is a two-pane split workspace since 2026-09-03.

## Backend

Handlers in `src/handlers/docker.rs` and `src/handlers/compose.rs`. Docker
availability checked by `handle_docker_available`.

Almost the entire surface is `admin`-gated, including plain reads — Docker
exposes real host details (images, container config, logs), so it isn't
merely session-gated the way most other "read" endpoints in this app are.
There are exactly two exceptions: `handle_docker_available` (`GET
/docker/available`, gates whether the app is even shown to a logged-in user)
and `handle_catalog_list` (`GET /docker/catalog`) use `require_auth`;
everything else below is `admin`.

| Group | Endpoints | Auth |
|-------|-----------|------|
| Info/availability | `GET /docker/info` | admin |
| | `GET /docker/available` | **auth** |
| Containers | `GET /docker/containers`, `/containers/running`; `PUT /containers/{name}/start\|stop\|restart\|pause\|unpause\|rename`; `POST /containers/{name}/kill\|update\|recreate\|exec`; `GET /containers/{name}/inspect`; `GET /containers/{name}/logs`; `POST /containers/{name}/logs/ticket`; `GET /containers/{name}/logs/stream`; `POST /docker/containers`; `DELETE /docker/containers/{name}` | admin |
| Images | `GET /docker/images`; `POST /docker/images/pull`; `POST /docker/images/build`; `DELETE /docker/images/{image_id}` | admin |
| Hub | `GET /docker/hub/search` | admin |
| Volumes | `GET/POST /docker/volumes`; `DELETE /docker/volumes/{name}` | admin |
| Disk usage | `GET /docker/system/df`; `POST /docker/prune` | admin |
| Registries | `GET /docker/registries`; `POST /docker/registries/login\|logout` | admin |
| Daemon | `GET/PUT /docker/daemon/config`; `POST /docker/daemon/start`; `GET /docker/daemon/logs` | admin |
| Networks | `GET /docker/networks`; `POST/DELETE /docker/networks`; `GET/DELETE /docker/networks/{name}`; `POST /docker/networks/prune\|connect\|disconnect` | admin |
| Compose | `GET/POST /docker/compose/projects`; `GET/PUT/DELETE /docker/compose/projects/{name}`; `GET /{name}/config`; `POST /{name}/start\|stop\|restart\|update`; `GET /{name}/services`; `GET /docker/compose/available` | admin |
| App catalog | `GET /docker/catalog`; `GET /docker/catalog/{id}/icon\|gallery/{n}` | **auth** |
| | `POST /docker/catalog/{id}/install\|update\|proxy`; `DELETE /docker/catalog/{id}`; `GET /docker/catalog/updates` | admin |
| Community stores | `GET/POST/DELETE /docker/stores`; `POST /docker/stores/{id}/sync` | admin |
| Port check | `GET /docker/port-check` | admin |

`GET /docker/compose/projects/{name}/config` returns the raw
`docker-compose.yml` text as `{ "config": "<yaml>" }`. It backs the
containers tab's **Edit** button: a container that carries a
`com.docker.compose.project` label gets an Edit action that fetches this,
shows the file in a modal editor, and writes it back with the existing
`PUT /docker/compose/projects/{name}` — optionally followed by
`POST /{name}/restart` ("Save & redeploy"). If the label points at a project
HomeVault does not manage (dir absent under `compose_dir()`), the read fails
cleanly and the modal explains it can't be edited there.

Every Compose handler that takes a project `name` path segment (`get`,
`update`, `delete`, `start`, `stop`, `restart`, `services`, `config`, plus
`create`) runs it through `ComposeManager::validate_name` (alphanumeric + `_-.`,
must start alphanumeric) before joining it onto a real filesystem path — this
closes a real path-traversal bug (a `..%2F..%2Fetc`-style name could escape
`get_compose_dir()`, and `delete_project`'s `remove_dir_all` made this a
traversal-reachable recursive delete) found in a 2026-07-16 audit. The
one-click catalog handlers were never vulnerable to this — they only ever
pass the matched, catalog-defined `app.id`, never the raw request `id`.

### App catalog (manifest-driven — 2026-09-03 overhaul)

`src/docker_catalog.rs::CATALOG` was **deleted**. Apps are now *packages*: a
`homevault-app.toml` manifest + a sibling `docker-compose.yml` template
(`{{DATA_DIR}}`/`{{PORT}}`/`{{APP_ID}}`), from the embedded `catalog/` dir
(16 built-in packages) **plus community stores** — git repos an admin adds by
URL (`GET/POST/DELETE /api/docker/stores`, cloned into `apps_dir()/stores/<id>/`).
Logic lives in `src/app_catalog/{mod,manifest,store,updates}.rs`.

- **Namespaced ids on the wire**: `<store>:<app>` (`encodeURIComponent` in URLs).
  The built-in store id is `homevault` and its apps keep **bare** install keys
  (compose project + data dir); other stores prefix `<store>-<app>`. Never use
  the namespaced id as the install key.
- Manifests carry `description` + `description_fr/_de/_es` (replaces the old
  `catalog_desc_*` i18n keys).
- Install writes a `.install.toml` marker (store id, app id, package version,
  host port, `proxy_port`, `proxy_auth_required`) next to the app data; uninstall
  keeps `apps_dir()` data so a reinstall doesn't lose it. **The marker is
  written before anything runs and its write failure aborts the install
  (fixed 2026-10-23)** — the result used to be discarded, so a read-only/full
  apps directory produced an install that looked successful and disappeared
  after a restart (no marker → no row, no reverse proxy to restore). The same
  run moved `docker compose up -d`/`stop`, `create_project` and the dependency
  gate's per-app `get_project` probes onto the blocking pool: a first install
  pulls images for minutes and pinned a runtime worker for its whole duration.

### Signed community stores (P1-27, 2026-11-09)

A community store is third-party content, so a keyed build verifies it before a
single manifest reaches the catalog. The check runs at **sync** time (a refused
store is not registered) and again at **load** time (a checkout edited on disk
after the clone stops being offered).

| Piece | Value |
|---|---|
| Signed files | `homevault-store.toml` and every app's `homevault-app.toml` |
| Signature | detached, exact file bytes, `<file>.sig`, hex or standard base64, 64-byte Ed25519 |
| Public key | 32 raw bytes, hex/base64: `HV_CATALOG_PUBKEY` (inline or absolute path), else the compile-time `HOMEVAULT_CATALOG_PUBKEY`, else `/usr/local/lib/homevault/catalog-key.ed25519` |
| Hard mode | `HV_REQUIRE_SIGNED_STORES=1` makes a **missing key** itself refuse every store |
| Status | `verified`, `unconfigured` (no key: historical behaviour) or `invalid` (missing/malformed/mismatched); `GET /api/docker/stores` returns it with the bounded reason |

The Docker screen shows a **Signed / Unsigned / Signature refused** badge on
each store row; a refused store keeps its installed containers but its apps
disappear from the catalog (never loaded, never offered for install).

Signing a store (release tooling):

```bash
# One release key. Keep the private key offline; ship only the 32-byte public key.
openssl genpkey -algorithm ED25519 -out catalog-signing-key.pem
openssl pkey -in catalog-signing-key.pem -pubout -outform DER | tail -c 32 | xxd -p -c 64 \
  > catalog-key.ed25519

# Each manifest, after every edit (hex signature next to it).
for f in homevault-store.toml */homevault-app.toml; do
  openssl pkeyutl -sign -inkey catalog-signing-key.pem -rawin -in "$f" -out "$f.sig.bin"
  xxd -p -c 64 "$f.sig.bin" > "$f.sig"
  rm "$f.sig.bin"
done
```

The installer copies `HV_CATALOG_PUBKEY` (a path or the inline key) to
`/usr/local/lib/homevault/catalog-key.ed25519`, so a deployment does not depend
on the service environment carrying it.

### Image references and opt-in pinning (P1-27, 2026-11-09)

Every reference is validated before it becomes an argv entry for `docker pull`
(`src/docker.rs::validate_image_reference`):

- a digest must be `@sha256:` + exactly 64 lowercase hex characters; another
  algorithm, a short digest or uppercase hex is refused with a message naming
  the rule;
- a tag must match Docker's grammar (`[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`);
- a digest reference is never given a `:tag` suffix (`repo@sha256:…:latest` is
  not a reference);
- an empty tag means `latest`, explicitly.

`HOMEVAULT_REQUIRE_PINNED_IMAGES=1` makes a catalog install refuse a rendered
compose file whose `image:` values are not all `@sha256:`-pinned, naming every
unpinned service and stopping **before** any directory is created. It is
opt-in: mandatory pinning would freeze catalog updates behind a digest the
release has not published yet (2026-11-06 decision).

### App catalog phase B — dependencies, settings, compatibility (2026-10-13)

Catalog phase-B additions on the same package shape (no new manifest file):

- **Dependencies with alternatives**: `dependencies = ["postgres"]` is
  satisfied by an installed app whose bare id matches **or** whose
  `implements = ["postgres"]` declares it. `providers_of()` lists every
  provider (canonical first); `resolve_install_plan()` maps each dependency
  to its installed satisfiers and its selected provider (explicit
  `alternatives[dep]`, else same-store-first). `GET
  /docker/catalog/{id}/install-review` (session) returns the plan plus the
  declared environment and the compatibility verdict, so the install dialog
  offers choices *before* the pull; `POST
  /docker/catalog/{id}/install` accepts `{port?, alternatives?, environment?}`
  and hard-gates missing providers (400 naming what to install first —
  dependency installs stay explicit, never implicit pulls).
- **Advanced environment settings**: `[[environment]]` declarations (`name`
  in `UPPER_SNAKE_CASE`, `services`, `default`, `options`, `required`,
  `note`) validated at parse (bad names/duplicates/default-outside-options
  rejected) and at install (`validate_env_values`); values render into the
  compose template as `{{NAME}}` placeholders (`render_with_env`, now a thin
  wrapper over `render_with_options`).
- **Per-app Docker security policy**: a `[security]` table in the manifest is
  rendered into **every service** of the compose file — HomeVault's
  equivalent of DSM7's `conf/privilege`. `no_new_privileges` defaults to
  `true` (`security_opt: ["no-new-privileges:true"]`); an app can also declare
  `cap_add` (uppercase names, `ALL` refused), `cap_drop` (`ALL` allowed),
  `user` (`uid[:gid]`) and `read_only`. Capability names and the user value
  are validated at manifest parse. A key the template already declares is left
  untouched, so an app author can override the default deliberately.
  Every built-in manifest declares an explicit `[security]` block and a unit
  test enforces it; the block stays additive, so an app that needs extra
  capabilities opts in rather than receiving them silently.
- **Per-app data ownership**: when `[security] user` is numeric (`uid` or
  `uid:gid`), install creates the data directory *and every host path the
  rendered compose bind-mounts from it* before `docker compose up`, then
  `chown`s them to that account (best effort, logged). Docker would otherwise
  create a missing mount source as `root:root` and lock the non-root container
  out of its own data. A name-only `user` leaves ownership untouched —
  HomeVault does not resolve container account names to host uids.

  | App | Declared policy |
  |---|---|
  | all built-ins | `no_new_privileges = true` |
  | `vikunja` | commented example of `cap_drop`/`cap_add`/`user`/`read_only` |
  | `pihole`, `home-assistant` | default policy only (host networking is a compose-level choice, not a privilege) |

- **Raw container creation is hardened by default.** `POST /docker/containers`
  adds `--security-opt no-new-privileges:true` unless the request explicitly
  sets `no_new_privileges: false`; the create form exposes that opt-out next
  to the `privileged` switch. `--privileged` remains available but is a
  deliberate, admin-only choice (and is journaled like every other privileged
  action). Compose projects keep the author's YAML, so a project can still
  opt out explicitly — the default only applies to the simple create form.

  `cap_drop = ["ALL"]` is **not** applied globally: images that need
  `NET_BIND_SERVICE` or `CHOWN` would break, so it stays an explicit,
  per-app decision.
- **Member visibility**: `GET /docker/catalog` filters the list through
  `resource_shares` (`kind = app`) — a member sees only the apps an admin
  granted, directly or through a group; an admin sees everything. Install,
  update and uninstall stay admin-only. The dependency check is computed over
  the *full* catalog so a hidden provider does not look missing.
- **Compatibility**: `arch` (existing) plus `min_homevault_version`
  (`major.minor.patch`, checked against `CARGO_PKG_VERSION`) surface as
  `incompatibility_reason` in the list view and are enforced by install.
- **Per-app logs**: `GET /docker/catalog/{id}/logs?tail=N` (session, 1–2000,
  default 200) tails `docker compose logs` for the install key.
- **Update queue**: `POST /docker/catalog/update-all` (admin) runs the same
  `apply_update` path sequentially over every pending update and reports
  `{updated[], failed[]}` — one failure never aborts the queue. Surfaced as
  a `docker_update_all` progress job.
- Install/uninstall share their core with the MCP `apps.install/uninstall`
  tools (`install_catalog_app` / `uninstall_catalog_app`, actor-labelled
  event log) — fix one path and both move.

### Media integration — share binding and hardware transcoding (P1, 2026-11-09)

Media apps are not reimplemented natively: the catalog apps (Jellyfin,
Immich, Navidrome) get the two things DSM's Video/Audio/Photo Station give a
home user, using what HomeVault already has.

- **The manifest declares the library**, not the request. A package adds
  `share_mount = "/media"` and writes `{{SHARE_DIR}}:<share_mount>:ro` in its
  compose template. `share_mount` is validated at manifest parse: absolute,
  no `..`, no `:`, no whitespace, no trailing slash — it is spliced into a
  `host:container` string, so a malformed value would be a mount escape.
  Only apps that declare it accept a share choice; any other app refuses one
  with `400 … does not use a media share`.
- **The admin picks a configured share.** `POST /docker/catalog/{id}/install`
  accepts `media_share: {name, share_type}`; the server resolves it through
  `SharesService::get_share` and mounts **the share's own path** — a request
  can never name an arbitrary host directory. A share that does not exist,
  is relative or is not a directory is a `400`. The mount is read-only: a
  media server indexes the user's files, it never edits them, and the path is
  deliberately *not* in `data_volume_paths`, so the installer never
  pre-creates or `chown`s a user's share.
- **No choice still works.** Without `media_share` the app gets its own
  library folder inside its data directory (`apps/<key>/<mount-name>`, e.g.
  `/mnt/media` → `apps/immich/mnt-media`), created and owned by the installer
  — the app starts, scans an empty folder, and the admin can add files there
  or re-install against a share.
- **Hardware transcoding is an opt-in with three conditions**: the manifest
  sets `gpu = true`, the admin sends `gpu: true`, and the host exposes
  `/dev/dri`. Ask for it on an app that does not support it → `400`; ask on a
  host without the device → `400` naming `/dev/dri`. The rendered block is
  `devices:\n  - /dev/dri:/dev/dri` at the service level; when any condition
  fails the placeholder line disappears entirely (no blank line, no orphan
  comment). A host that loses its GPU between two updates logs a warning and
  renders software-only instead of failing the update.
- **Updates keep the choices.** `.install.toml` now records `environment`,
  `share_name`/`share_type`/`share_path` and `gpu`, and `apply_update` renders
  from them (`RenderOptions`) instead of from defaults. This also fixes a
  pre-existing bug: an update used to re-render with **no** environment
  values, silently dropping the settings the admin had entered. A renamed
  share is re-resolved by name; if it is gone, the recorded path is reused so
  the update still produces a valid stack.
- The install dialog shows a **Library** selector (default: the app's own
  folder) and a **GPU** checkbox (disabled, with the reason, when the host has
  no render device). The installed card shows the bound share. Both are
  optional: a home user who clicks Install without touching anything gets the
  safe path.
- `install-review` and `GET /docker/catalog` expose `share_mount`, `gpu`,
  `gpu_available`, the enabled `shares` and (once installed)
  `installed_share`.

### Per-app reverse proxy + app-scoped auth (`src/app_proxy/*`)

Each installed app gets its own hyper HTTP/1 listener on a dedicated port
(47000–47999, `AppProxyManager` / `APP_PROXY` global) forwarding to the
container's published port on `127.0.0.1`, WebSocket `Upgrade` passed through.

**Hardened 2026-10-17 — the proxy no longer trusts the API session.**
Previously the gate read the full API session cookie (`hv_session`) directly,
which meant a proxied app could be handed a credential valid against the whole
dashboard. Now:

- The gate accepts only an **app-proxy-scoped** session (`hv_app_session`,
  `src/app_proxy/app_auth.rs`), minted by `GET /app-auth?app=<ns_id>` on the
  **main origin** — the server-chosen, restricted entry. `/app-auth` validates
  the real `hv_session` (browser navigation), confirms the app has a running
  proxy, sets `hv_app_session` and redirects to the app origin. The token is
  meaningless against the API, **bound to that app** (a session minted for app
  A is refused on app B) and is revoked when *that* proxy stops or the user
  logs out.
- A request with no valid app session gets a 302 to `/app-auth?app=<ns_id>`,
  never a bare `/login`. **TLS-aware (2026-10-21):** under an active HTTPS
  listener the redirect targets `https://{host}:{https_port}` — `hv_session`
  is `Secure` there and would never be re-sent over plain HTTP, which would
  loop the round-trip forever. The `hv_app_session` cookie itself stays
  *without* `Secure` on purpose: the proxy listener is plain HTTP even under
  an HTTPS dashboard, and a `Secure` cookie would never travel to an
  `http://` origin. Both redirects mint auth cookies, so they carry
  `Cache-Control: no-store`. **The `{host}` is never taken from the request's
  `Host` header as-is (fixed 2026-10-23):** `app_proxy::origin` accepts it only
  when it names this appliance (`HOMEVAULT_HOST`, `<host>.local`, `localhost`,
  loopback, the primary LAN address, or a `HOMEVAULT_TRUSTED_HOSTS` entry) and
  falls back to the canonical host otherwise, so a forged header cannot aim a
  cookie-carrying redirect at another host.
- **Stopping one app revokes only that app's sessions (fixed 2026-10-23).**
  `stop()` used to call a store-wide revoke, so restarting or uninstalling app
  A logged every user out of apps B..Z and they all had to re-authenticate.
- **Both** HomeVault cookies (`hv_session`, `hv_app_session`) are stripped from
  the request before it is forwarded upstream, so an installed app never sees
  either credential while its own cookies survive
  (`cookie::strip_homevault_cookies`).
- `POST /docker/catalog/{id}/proxy` toggles the gate (on by default) and
  answers `{ auth_required, applied }` — `applied: false` means the app's proxy
  is not running, so the value was saved and applies when it starts (a marker
  write failure is an error, never a silent success).

**Deliberate:** the app's own published port stays bound to `0.0.0.0` — the
proxy is an extra consistent entry point, not a lockdown; do not "harden" by
binding containers to `127.0.0.1` without an explicit request.

### Update detection (`src/app_catalog/updates.rs`)

Compares each installed app's running image digest (`docker inspect`
`RepoDigests`) to the digest the registry serves for that tag (anonymous v2
bearer flow — Docker Hub + GHCR + generic; **read-only, no pull**), plus a
package-version check. `GET /docker/catalog/updates` + `POST
/docker/catalog/{id}/update` (`compose pull` + re-render + `up -d`). The
notification engine runs `check_app_updates` every 6h. "Unknown" digest ⇒ "no
update", never an error.

### Scheduled updates (P1, 2026-11-09)

`src/docker_update_scheduler.rs` is an **opt-in** scheduler for the catalog
apps, never for arbitrary containers. Settings live in
`data/docker_updates.json` (`enabled` off by default, `interval_hours` 6–168,
last run/result/error) and are exposed by `GET/PUT /docker/updates/schedule`
plus `POST /docker/updates/run-now` (admin).

- The scheduler polls every five minutes. The **first tick after enabling
  records a baseline** and waits one full interval, so flipping the switch
  never restarts containers immediately (`plan_tick`, unit-tested).
- A due run calls the same `update_all_pending` function as the admin "Update
  all" action: it checks installed apps for a pending image/package update and
  only then pulls and recreates that app. No update → no restart.
- A failed run still advances `last_run_at`: a broken Docker daemon is reported
  in `last_error` and the audit event, not retried every five minutes.
- `run-now` is the explicit path; it uses the same updater and records the same
  outcome.
- The catalog tab shows a collapsed **Scheduled updates** disclosure (toggle,
  interval, last result/error, Run now). Docker unavailable → the card says so
  and the controls are disabled.

### Production hardening (2026-10-20)

The module went from "manage containers" to a complete engine console. The
rules below are invariants, not implementation notes.

**Every CLI call is time-bounded.** No `Command::output()` on the bare
`docker` binary anywhere in `src/docker.rs` / `src/compose.rs`. Everything
goes through `run_docker(args, timeout)`, `run_command(cmd, timeout)` or
`run_command_with_stdin(cmd, payload, timeout)`, all of which funnel into
`wait_with_timeout` and kill the child on expiry, returning
`DockerError::Timeout(secs)`. `SHORT_TIMEOUT` = 30 s, `LONG_TIMEOUT` = 900 s
(builds, pulls, recreates). A wedged daemon now produces an error instead of
parking a Tokio worker forever.

**Every mutation runs on the blocking pool.** `src/handlers/docker.rs` has a
local `blocking()` helper wrapping `tokio::task::spawn_blocking`; every
handler that shells out uses it. A synchronous `docker` call on the async
runtime stalls *all* concurrent requests, not just its own.

**Live logs use a single-use ticket.** `EventSource` cannot send the
`X-Session-Token` header, so `POST /containers/{name}/logs/ticket` mints a
30 s, single-use ticket (`issue_log_ticket` / `consume_log_ticket`,
`LOG_TICKETS` static) that `GET /containers/{name}/logs/stream?ticket=`
redeems. The ticket stores container + tail + follow + timestamps, so the
query string carries no authority, and a ticket minted for `alpha` is
rejected on `beta`'s stream (401). The stream merges **stdout and stderr**
(previously stderr was dropped), honours `?tail=` (clamped 1–5000) and
`?timestamps=`, and tears the reader threads down through a `KillOnDrop`
guard when the client disconnects.

**Destructive actions validate before acting.** `PruneTarget::parse` accepts
only `images|volumes|containers|networks|builders|system`; an unknown target
is rejected *before* the daemon is contacted — never defaulted to a
destructive action. `ALLOWED_SIGNALS` whitelists the kill endpoint
(SIGKILL, SIGTERM, SIGINT, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2, SIGSTOP);
anything else falls back to SIGKILL rather than being passed through.

**Container updates are reversible.** `recreate_container` pulls first, then
renames the live container to `<name>-hv-old-<epoch>`, runs the rebuilt
`docker run` argument list, and **rolls the rename back** if the new
container fails to start. The parked container is removed only on success, so
a bad image never leaves the user with nothing. `run_args_from_inspect`
reconstructs the arguments from `docker inspect`: it drops
`com.docker.compose.*` labels (the recreated container is no longer compose's
— otherwise the Compose tab would offer to edit a project that no longer owns
it), skips the default `bridge` network, and replays `--entrypoint` only when
it is a single argument (Docker's flag takes one string).

**Build context is path-guarded.** `POST /docker/images/build` validates the
context with `state.path_guard.validate()` — the same guard as the file
explorer — so the builder is not a way to read the whole host.

**Secrets never hit a command line or a log.** Registry login uses
`--password-stdin` (the password is never visible in `/proc/<pid>/cmdline`),
and `GET /docker/registries` reads only the `auths` **keys** of
`~/.docker/config.json` — never a credential. `daemon.json` is validated as a
JSON object *before* it is written, then written via `sudo tee` with the
payload on stdin (no `echo` of the config into a shell), then
`sudo systemctl restart docker`.

**Compose "update" re-pulls.** `ComposeManager::pull_project` runs
`compose pull` then `up -d`; `up -d` alone never re-pulls, so the button
would have been a no-op.

### Other Docker fixes

- `DockerService::parse_ports` (`src/docker.rs`): Docker's `{{.Ports}}` is
  `IP:HOSTPORT->CONTAINERPORT/proto` — **the colon is LEFT of `->`**.
- **Host-port conflict check**: `GET /api/docker/port-check` (admin) +
  re-checked server-side in `handle_docker_container_create` and
  `handle_catalog_install` — must stay server-side, not UI-only.
- Per-container I/O: `get_container_stats` also parses `{{.NetIO}}`/`{{.BlockIO}}`
  (`net_rx_bytes`/`net_tx_bytes`/`blk_read_bytes`/`blk_write_bytes`).

### Prerequisites — Docker engine and Compose (installer, 2026-10-19)

`installer/install.sh` provisions the engine and the Compose v2 plugin, and
Step 4 verifies all of it:

| Piece | Package | Why it matters |
|---|---|---|
| Engine | `docker.io` (Debian/Ubuntu) | `dockerd` + CLI; the unit is `enable --now`'d, and Step 4 checks `docker info` — a CLI with no daemon would look installed and fail every page |
| Compose v2 | `docker-compose-v2` (Ubuntu 24.04+/Debian 13+), else `docker-compose-plugin` (Docker's repo) | `docker compose up -d` backs the Compose tab **and every catalog app** |
| Buildx | `docker-buildx-plugin` / `docker-buildx` | `docker compose build` delegates to it; the bundled catalog pulls prebuilt images, a community store may not |

The Compose plugin installs `/usr/libexec/docker/cli-plugins/docker-compose`,
which the `docker.io` CLI (>= 20.10) finds on its own — Docker's own engine
packages are **not** required, and `docker-compose-plugin` has no `Depends:`
that would displace `docker.io`.

Docker's apt repository is only added when no distribution package provides
the plugin, and the whole step is best-effort: a failed key fetch or
`apt-get update` warns, removes the list file again (a broken `docker.list`
would break every later `apt-get update` on the host) and lets the install
continue — Docker itself keeps working.

## Frontend

Seven tabs since 2026-10-20: **Containers, Images, Volumes, Networks,
Discover, App Catalog, Compose**. The Volumes tab also carries the
`docker system df` table and the four prune buttons, because the number and
the fix belong in the same place. Container secondary actions (details,
pause/resume, kill, rename, limits, exec, update image) live behind one
"more actions" menu so the card keeps start/stop/restart/logs as its visible
path. The logs modal is a live SSE tail with tail-size, timestamps and follow
controls, a status pill (live / connecting / ended / disconnected), download
and restart-stream. Everything still renders on `theme/Modal` (bits-ui
Dialog: focus trap, Escape, focus restore).

**Compose actions mean what their labels say (2026-11-20).** `stop_project`
used to run `docker compose down`, so the "Arrêter" button **removed** the
containers, their anonymous volumes and the project network, and "Redémarrer"
recreated the whole stack every time. Now:

| Action | Command | Effect |
|--------|---------|--------|
| Deploy (`POST /compose/projects` + `/start`) | `compose up -d` | the stack is created **and started** (the form only wrote the files before, then reported success over an empty project) |
| Stop | `compose stop` | services stop, containers stay (`Exited`), a start is instant |
| Start | `compose up -d` | starts (or creates) the services |
| Restart | `compose restart` | restarts in place; a config change is "Update to newest images" (`pull` + `up -d`) |
| Delete | `down` then `remove_dir_all` | containers removed **and** files dropped (deleting only the directory left the containers running with nothing to manage them) |
| Update / uninstall (catalog) | `down` | the catalog's teardown, unchanged in effect |

A compose stop legitimately takes up to 10 s (Docker's SIGTERM grace period), so
the row shows a `data-testid="docker-stack-busy"` spinner while an action runs.

**Container limits, and the swap that goes with them (2026-11-20).** `docker
update --memory 128m` alone is refused by the daemon ("Memory limit should be
smaller than already set memoryswap limit") on any container whose swap limit is
already finite — the Limits dialog therefore failed on every container created
without limits. `update_container` now sends `--memory-swap` with the same value
(the user's figure is the container's total, no swap on top), and
`run_args_from_inspect` replays the inspected `MemorySwap` too: `-m` alone made
Docker derive 2 × memory, so "update to newest image" silently doubled a 128 MiB
cap. Unit-pinned by `update_container_args_*` and the `INSPECT_FIXTURE`
assertions.

**The catalog description follows the interface language (2026-11-20).**
`GET /api/docker/catalog?lang=fr` — the server has no request-scoped locale
(`I18n::get_locale()` is the process default), so every card printed the
manifest's English `description` even though the packages ship
`description_fr/_de/_es`. The screen sends its language; an unknown code falls
back to English. Guard: `app_catalog_integration.rs` →
`test_catalog_list_localizes_the_description_from_the_request` + E2E 15.7.

**An install shows that it is working (2026-11-20).** `POST /docker/catalog/{id}/install`
pulls the image and starts the stack, which takes tens of seconds on a cold
host; the dialog only greyed its Install button out, so it read as frozen. It
now swaps the footer for a `data-testid="catalog-installing"` spinner and
"Installation de %name% — récupération de l'image et démarrage…", then closes
on success. Verified live end to end: install → `uptime-kuma:Running`, marker
written, proxy on 47000 (`/` → 302 `/app-auth` → the app), `GET /catalog`
reporting `installed/running/proxy_port`, then uninstall → container and
compose project gone, ports closed, `apps/<id>/data` kept.

**Copy that names what happens (2026-11-20).** The prune confirmations read
"Nettoyer Nettoyer les images…" (the message repeated the button's verb); the
image deletion asked about `« 16cdb484b020 »` (the sha256 prefix) instead of the
tag; the registry login printed the daemon's English (`… no such host … exit
status 1`); the details dialog printed `running` / `unless-stopped` / `healthy`
verbatim and `bridge· 172.17.0.3`; the compose list printed `running` /
`stopped` as the pill; the byte chips printed English units in every language;
the network dialog labelled its name field "Nom du conteneur" and the read-only
switch rendered the raw key `ro`. All fixed; `serverMessages.ts` carries the
Docker refusal rules and `serverMessages.test.ts` pins them.

**Container card actions wrap (2026-11-20).** `[data-testid="docker-ctr-actions"]`
is `flex flex-wrap`: the row carries up to six controls (stop/start, restart,
logs, Edit for a compose-managed container, the "more actions" menu, delete) and
the card is `overflow-hidden`, so without wrapping the last two were clipped out
of the card at the two-column width and could not be seen or clicked. The card
also exposes the daemon's own state as `data-ctr-state` (`Running`, `Exited`, …)
— the E2E uses it to pick a running container instead of guessing from order.

**First-fetch states (2026-11-20).** The Containers, Images, Networks and
Compose tabs show a `data-testid="docker-loading"` skeleton until the daemon
answers (`containersLoading` / `imagesLoading` / `networksLoading` /
`projectsLoading`). Before, the empty list state was rendered as if it were the
truth: an appliance running a dozen containers briefly displayed "Aucun
conteneur — créez-en un" over them, and the Compose tab showed the deploy form
with a blank area where the stack list belongs. The Compose tab now also has an
explicit empty state ("Aucune pile Compose pour l'instant") instead of nothing.

**The pull dialog has its own guard (2026-11-20).** `<Modal open={pullModalOpen}>`
sat *inside* `{#if netModalOpen}`, so the Images tab's primary action set its
flag and rendered nothing — pulling an image was dead on every host, while the
create-network modal accidentally shipped the same markup. It is now its own
`{#if pullModalOpen}` block, pinned by E2E 11b.1.

**Predefined networks cannot be deleted.** Docker always refuses to remove
`bridge`/`host`/`none`; the screen therefore hides the Delete control on those
three cards and prints "Fourni par Docker" instead (the old button only ever
produced `Error response from daemon: … pre-defined network … exit status 1`).
The `none` network's driver, which the daemon reports as the literal `null`, is
rendered `—`.

Two popover menus live in the container card ("Open app" and "More
actions"). They are `position: fixed` with a viewport-anchored `top`/`left`
computed from the trigger's `getBoundingClientRect()` — **not** `absolute`.
The card is `overflow-hidden` (it rounds its own corners), so an absolutely
positioned menu is clipped away and becomes invisible and unclickable as soon
as the menu is taller than the remaining card height. Escape closes them
through a `window` keydown listener, because focus is still on the trigger
button when the menu opens.

### One HTTP path: the screen runs on `api.ts` (2026-10-24, ROADMAP 31.1)

`Docker.svelte` used to carry its **own** `authedFetch` helper — a hand-rolled
`fetch('/api' + endpoint)` that read `session-token`/`csrf-token` straight out
of `localStorage`, next to the six Docker methods `api.ts` exposed for the
desktop monitor. The two were behaviourally identical (same headers, checked
2026-10-12), so it was debt rather than a bug — but it was debt with teeth:
the local helper silently skipped everything the shared client adds.

**What changed.** Every Docker/Compose/catalog/stores/port-check call of the
screen now goes through `frontend/src/lib/services/api.ts`, which gained one
wrapper per endpoint (59, grouped the way the screen is: containers, images,
networks, volumes/disk-usage/prune, registries, daemon, compose, stores,
catalog). The local `authedFetch` is **gone** — it is not kept "just for the
catalog".

What the screen gained by moving, in one line each:

| Shared-client behaviour | What the local helper did |
|---|---|
| `X-HomeVault-Contract` on every request → a stale bundle gets the 426 reload prompt instead of a silently wrong-shaped payload | nothing (the contract middleware only gates a header that is *present*) |
| One `invalidateForMutation` eviction rule for the whole app | nothing — no cache at all |
| The 5 s GET cache with TTL + LRU eviction | nothing |
| A single place that knows how tokens are hydrated | a second copy of the token read |

**The caching contract** (`docs/FRONTEND.md` → *API client*):

- Every new Docker wrapper passes `cache: false`. The screen must show the
  daemon's live state after every action, and its ~20 mutations rely on the
  read that follows them, so nothing is served from a TTL. The Docker app
  still issues the same number of requests as before the migration: zero of
  them are shared with the desktop dashboard through the cache.
- Three read methods keep the TTLs the desktop monitor already depends on and
  keep their exact signature: `getDockerContainers()` (3 s),
  `getDockerCatalog()` (5 s), `isDockerAvailable()` (10 s). The screen calls
  the uncached twins (`getDockerContainerList()`, `getDockerCatalogList()`,
  `getDockerComposeProjects()`, …).
- `invalidateForMutation` now evicts the whole `/docker` family on any Docker
  mutation (it did the same for `/settings/<group>` → `/settings`): one click
  has several readers — a container action changes
  `GET:/docker/containers?stats=false` **and** `…?stats=true` **and** the
  catalog's `installed`/`running` flags, an image pull changes
  `GET:/docker/system/df`. Without it a cached 3 s row could come back after
  the action that changed it.
- `get()` now reads `options?.ttl ?? this.defaultTTL` instead of `||`. Under
  `||` a deliberate `ttl: 0` silently became the 5 s default; the client has
  no `ttl: 0` caller today, but the Docker migration is exactly the change
  that would have produced one.

**The wire types moved out of the component.** `frontend/src/lib/types/docker.ts`
holds every Docker shape (`DockerContainer`, `DockerContainerDetail`,
`DockerCatalogApp`, `DockerInstallReview`, the request bodies, …) and the two
endpoint answers the screen reads, so the screen and the client cannot drift
apart. In `Docker.svelte` they are re-exported under the names the template
already uses (`Container`, `CatalogApp`, `DockerVolume`, …), so no markup
changed.

**Migrated one tab at a time**, as the item required (containers → catalog →
images/networks → volumes/compose → daemon/registries), with
`npm run check` and `npm run build` green.

`POST /docker/catalog/{id}/proxy` keeps its two-field body
(`auth_required`) inside `setDockerCatalogProxyAuth(id, authRequired)`; every
other wrapper takes one positional argument per path segment plus an optional
query value, so a call site reads like the URL it builds.

- `frontend/src/routes/Docker.svelte` — the screen. `$lib/services/api.ts` is
  its only HTTP path; `$lib/types/docker.ts` its only type source. Never add a
  local `authedFetch` back: `docker.spec.ts` §17 scans the served chunks for a
  raw `/api` fetch and fails on one.
- `frontend/src/lib/services/api.ts` — the wrappers, and the reason the
  Docker cache rules live there rather than in the screen.
- The hand-rolled modal components
  (`frontend/src/lib/components/docker/{ImagePull,ContainerCreate,Logs,DeleteConfirm,Compose}Modal.svelte`)
  were deleted on 2026-09-23 (UI audit C2): they were orphaned — `Docker.svelte`
  renders every modal on the shared `theme/Modal` (bits-ui Dialog: focus trap,
  Escape, focus restore), never `role="document"`. The `api.ts` methods only
  they called (`getContainerLogs`, `createContainer`, `pullImage`,
  `removeContainer`, `removeImage`, `createComposeProject`) went with them.
  Don't reintroduce a per-app modal skin. *(Two of those names are back in
  `api.ts` since ROADMAP 31.1 — `createDockerContainer`, `pullDockerImage`,
  `removeDockerContainer`, `removeDockerImage`,
  `createDockerComposeProject`, `createDockerLogTicket` — now as the screen's
  only path to those endpoints, which is what they should have been.)*

## Invariants

- Reads are `admin` too (see above), with exactly two `auth` exceptions:
  `GET /docker/available` and `GET /docker/catalog`. Every mutation —
  create/start/stop/restart/pause/kill/rename/exec/recreate/update,
  remove/pull/build/prune, volume and network changes, registry login,
  `daemon.json`, catalog install/uninstall — is `admin`.
- Every Docker CLI call is time-bounded and every mutation runs on the
  blocking pool (see "Production hardening"): never reintroduce a bare
  `Command::output()` on `docker`, and never call a `DockerService` method
  directly from an `async fn` handler.
- **The Docker screen has no HTTP path of its own.** Every call goes through
  `api.ts` (ROADMAP 31.1, 2026-10-24); a new endpoint gets a wrapper there,
  never a local `fetch` in the component. `docker.spec.ts` §17 asserts it.
- Docker GET wrappers are uncached unless the desktop monitor is the caller
  (see the caching contract above); a Docker mutation evicts the whole
  `/docker` cache family.
- Live logs go through the ticket, never a session token in a URL. Because
  `EventSource` cannot send a header, `/docker/containers/{name}/logs/stream`
  must stay in `middleware::api_auth::is_sessionless` (path-shape rule) — the
  handler redeems the single-use ticket. Dropping the exemption answers `401`
  before the handler runs and every live log silently shows "Disconnected"
  (fixed 2026-11-20; `capability_transports_are_sessionless` + E2E 16.7 pin it).
- A Compose action never destroys more than its label promises: only
  `down_project` (catalog teardown, stack deletion) removes containers; `stop`
  keeps them.
- Docker refusals are translated at the client boundary
  (`frontend/src/lib/utils/serverMessages.ts`): the daemon's own English
  sentences (`is a pre-defined network and cannot be removed`, `the image
  reference must not contain spaces`, …) are mapped to `server.*` keys, so a
  French interface never prints `Error response from daemon: … exit status 1`.
- The repeated rows of the create-container form (ports, volumes, environment)
  carry an `aria-label` per field (`docker.a11y_*`); a placeholder is not an
  accessible name. `PathField` takes an optional `ariaLabel` for the same
  reason.
- **A container never mounts a path the request names.** A media app's library
  is resolved from the *configured* shares (`SharesService::get_share`) and
  mounted read-only; the container path comes from the package manifest. See
  "Media integration" above.
- **A re-render must reproduce the install.** Every admin choice that changes
  the compose file (declared settings, media share, GPU) lives in
  `.install.toml`; a new one is added to `InstallMarker` *and* to
  `RenderOptions` in the same change, or an update will silently drop it.
- Destructive actions validate their input **before** touching the daemon
  (`PruneTarget`, signals, names, build context, `daemon.json`).
- `handle_catalog_install` and `handle_catalog_update` register an
  **indeterminate** `PROGRESS_MANAGER` job (`docker_install` / `docker_update`)
  around the `docker compose` work so the desktop activity taskbar shows the
  operation; the job is completed/failed on every existing return branch and
  the success/error response bodies are unchanged. See
  [Activity taskbar](./activity.md).
- If Docker is not installed, `handle_docker_available` returns
  `{ available: false }` and the UI shows "Docker is not available". If the
  `docker compose` plugin specifically isn't installed,
  `handle_compose_available`/catalog install return `{ available: false }` /
  a clear error rather than hanging or crashing.
- Verified live via `curl` with a real session: `GET /docker/catalog` returns
  all built-in apps with correct image/port/`installed_port` data, and the
  auth split is enforced. A live install (`docker compose up`) was **not**
  exercised in this pass — the verification environment has no outbound
  network access to pull images — so treat the compose templates themselves
  (image names, required env vars, volume paths) as reviewed-but-not-executed
  until the first real install on a networked host.

## Supply-chain checks (P1-27, 2026-11-05)

`src/supply_chain.rs` provides the primitives:

- `validate_image_reference` runs before every `docker pull`. A malformed
  `@sha256:` suffix is a refusal at the HomeVault layer, not a daemon error,
  so a reference cannot silently resolve to a different manifest.
- `is_sha256_digest` / `pinned_digest` / `is_pinned` distinguish a mutable tag
  from a digest-pinned reference.
- `sha256_digest`, `verify_ed25519` and `verify_artifact` verify a signed
  catalog/update: the signature covers the exact bytes on disk, and a missing
  signature or key is a refusal, never an implicit "trusted".

**Reserve:** the catalog manifest is not yet required to be digest-pinned or
signed, and no Ed25519 public key is configured in this build. The validation
above prevents a malformed digest from being sent to Docker; full pinning and
signature enforcement remain a follow-up.

`HOMEVAULT_REQUIRE_PINNED_IMAGES=1|true|yes|on` turns the pinning check on for
catalog installs: every `image:` in the rendered compose file must use
`@sha256:<64 hex>`, otherwise the install is refused with the list of unpinned
images. It is off by default because the built-in catalog still uses tags.

## Related

- [Cloud Sync](./cloud-sync.md), [API Contract](../API.md)
