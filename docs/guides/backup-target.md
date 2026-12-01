# Backup destination

**Purpose:** HomeVault can be the **place another machine keeps its `restic`
backups**. Each source is a tenant with its own token, its own append-only
repository and its own quota. Off by default — receiving backups is a network
service an admin turns on deliberately.

## Where it lives

- **Screen:** desktop app **Backup destination** → route
  `frontend/src/routes/Destinations.svelte` (Backup → Destinations).
- **Backend:** `src/backup_target.rs` (model, validation, rendering, apply),
  `src/handlers/backup_target.rs` (HTTP surface),
  `src/backup_target_scheduler.rs` (quota watchdog + daily integrity check).
- **Unit file:** `homevault-rest-server.service`, running
  `rest-server --path <repos> --listen <addr>:<port> --htpasswd-file <auth>
  --append-only --private-repos`.
- **Repositories:** under the data directory, `<data>/backup-target/<tenant>/`,
  so a backup of the data directory carries the received backups with it (the
  screen shows the exact path).

## Settings

| Setting | Default | Notes |
|---------|---------|-------|
| Enable | off | The unit is started and enabled only when on |
| Port | `8001` | Deliberately not rest-server's `8000`, so a hand-run instance cannot collide |
| Listen | `0.0.0.0` | `127.0.0.1` keeps the role local until the admin opens it to the LAN |

`rest-server` is a separate program: when it is missing the screen says so and
the role degrades to unavailable instead of failing at the first request. The
generated unit uses the resolved binary path, runs as the HomeVault service
account in non-root deployments, and enable/start is not reported successful
until systemd is active and the listener accepts connections. Disable failures
are reported instead of being ignored. Generated files are replaced atomically,
and the unit allows enough legitimate auth rotations/quota changes without
tripping systemd's start limiter.

## Tenants

Creating a tenant returns **three secrets exactly once** — the repository
address, the token and the repository password. They are never shown again:

- the **token** is 256 bits of randomness, stored only as a SHA-256;
- the **repository password** is sealed with the appliance key and never
  returned by any read.

The row keeps: name, quota, used bytes, over-quota flag, last seen, and the
last integrity check. The name becomes the repository directory and the
`rest-server` username, so `validate_tenant_name` accepts only lowercase
letters, digits, `-` and `_` (no leading `-`, 64 characters at most); the create
dialog applies the same rules itself and explains a refusal in the interface
language instead of letting the API's English sentence reach the screen.
**Rotate** issues a new HTTP token (the old token stops
working immediately) while preserving the repository encryption password, so
existing snapshots remain readable; **Delete** removes the tenant row and
access, leaving the repository directory on disk so nothing is destroyed by
accident. The delete dialog offers an explicit **also delete received backups**
choice; access is revoked before the recursive purge, the path must remain the
tenant's exact direct child, and a purge failure is reported. A name with retained
data cannot be reused until that data is purged: the screen lists every kept
repository no tenant owns under **Backups kept from removed computers**, with
its size and a **Delete these backups** button that asks first — naming the
folder and the space it frees, because the purge is permanent (`POST
/backup-target/retained/{name}/purge`) — so the space can be reclaimed and the
name reused without a shell on the host. A live tenant's name is refused by
that route — removing the computer owns that decision.

### Quota

The watchdog walks each repository every five minutes. When a tenant grows
past its quota, the tenant is **removed from the `htpasswd` file**, so
`rest-server` refuses every further request — upload and read alike — until an
admin raises the quota or frees space. Dropping back under the quota restores
the entry. A quota of `0` means unlimited. An unreadable repository fails closed
(access stays revoked), and every watchdog pass reconciles the auth file so a
transient write failure is retried. The daemon restarts only when the auth file
or unit actually changed.

### Integrity check

A tenant can opt into a daily `restic check`, and **Check now** runs one on
demand. The whole check has one ten-minute ceiling, `restic dump` streams to
`/dev/null` instead of buffering a multi-gigabyte file, empty files are valid,
and a failed listing is a failed verification. Only a successful pass advances
the verification timestamp; a failed pass is shown and retried on the next
scheduler tick. Verification runs independently so it cannot delay quota
enforcement.

## Why append-only

`rest-server --append-only` is the point of the feature: a **compromised
source cannot `forget` or `prune` the history it depends on**, so ransomware
on the sending machine cannot reach round and delete its own backups. It also
means the destination never rewrites data on the source's behalf. `--private-repos`
keeps each tenant inside its own repository.

There is deliberately **no second backup format**: the source side is plain
`restic -r rest:http://<host>:<port>/<tenant>/`.

## Client side

On the machine whose backups this destination receives:

```sh
export RESTIC_REPOSITORY=rest:http://homevault.local:8001/laptop-julie/
export RESTIC_REST_USERNAME=laptop-julie
export RESTIC_REST_PASSWORD='<the token shown once>'
export RESTIC_PASSWORD='<the repository password shown once>'
restic init
restic backup /home/julie
```

The listener is plaintext HTTP. LAN mode therefore exposes the Basic-auth
token to network observers; the screen warns explicitly and loopback remains
available for a local-only role.

`rest-server` uses HTTP Basic authentication. The username is the tenant name
and the HTTP password is its token, supplied through `RESTIC_REST_USERNAME` and
`RESTIC_REST_PASSWORD`. `RESTIC_PASSWORD` is different: it is the repository
encryption password. Keeping the token out of the repository URL prevents it
from leaking through shell history, process listings and URL logs.

## API

| Method | Path | Auth |
|--------|------|------|
| `GET` | `/api/backup-target` | session (settings + tenants, no secrets) |
| `PUT` | `/api/backup-target/config` | admin |
| `POST` | `/api/backup-target/tenants` | admin (returns the secrets once) |
| `PUT` | `/api/backup-target/tenants/{id}` | admin (quota, verification) |
| `POST` | `/api/backup-target/tenants/{id}/rotate` | admin (new token + password) |
| `POST` | `/api/backup-target/tenants/{id}/verify` | admin (check now) |
| `DELETE` | `/api/backup-target/tenants/{id}` | admin |

## Tests

- **Unit** (`src/backup_target.rs`): tenant-name and path confinement, quota
  validation and the revoke/restore decision, repository-URL rendering for the
  LAN vs loopback bind, the generated unit file (it must contain
  `--append-only` and `--private-repos`), and secrets never appearing in the
  tenant JSON.
- **Integration** (`tests/backup_target_integration.rs`): the endpoints plus a
  real `rest-server` HTTP flow — tenant authentication and isolation,
  `restic init`/backup/snapshots, append-only deletion refusal, token rotation
  without rekeying, quota revoke/restore, verification and revoke-before-purge.
  It runs only when `rest-server` and `restic` are installed and says so
  explicitly otherwise.
- **E2E** (`tests/e2e/backup/destinations.spec.ts`): the screen renders,
  creating a tenant reveals the one-time secrets and usable REST authentication
  variables, an invalid name is refused in the dialog (in the interface
  language, with no request), a held-back reason stays inside the modal,
  rotating a token asks first, cancelling a delete fires no request.
- **Scheduler** (`src/backup_target_scheduler.rs`): the pure quota decision and
  the daily-verification cadence.

## Related

- [Replication](./replication.md), [Configuration backup](./settings.md),
  [Disaster recovery](./disaster-recovery.md), [Backups (restic)](./backup-restic.md),
  [API Contract](../API.md)
