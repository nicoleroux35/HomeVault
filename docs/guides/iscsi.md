# iSCSI exports (disks over the network)

**Purpose:** publish a disk so another machine can mount it as a local block
device. The admin creates a **disk** (a file HomeVault owns, or a whole block
device) and an **export** (the IQN an initiator logs in to, with its portals,
LUNs, allowed initiators and optional CHAP). Saving only writes HomeVault's
metadata; **Apply now** is the single step that runs `targetcli` and makes the
export reachable, so a whole set of changes can be prepared and then published
at once — or prepared now and applied tonight.

**Who can use it:** any signed-in account can read the configuration; creating,
editing, deleting, switching the feature on/off and applying are **admin-only**
— they end in root-owned `targetcli` commands.

## Where it lives

- **Screen:** desktop app **iSCSI** → `frontend/src/routes/Iscsi.svelte`
  (Storage category, admin-only tile; hidden for a member session).
- **Backend:** `src/iscsi.rs` (model, validation, capability probe, `targetcli`
  argv generation, apply/teardown, backing-file lifecycle),
  `src/handlers/iscsi.rs` (HTTP surface),
  `src/storage/iscsi_repo.rs` (rows), migration `071_iscsi.sql`.
- **Storage:** SQLite for the disks, exports, portals, LUNs and initiators;
  `{DATA_DIRECTORY}/data/iscsi.json` for the feature switch and the last apply
  time.
- **Dependency:** `targetcli` (package **targetcli-fb**, which pulls
  `python3-rtslib`) plus the LIO kernel modules, installed as *optional* by
  `installer/install.sh` and reported by `src/dependencies.rs`. Without them the
  screen still loads, hides its editors and names exactly what is missing.

## Endpoints

| Method | Path | Guard |
|--------|------|-------|
| `GET`    | `/api/storage/iscsi` | `require_auth` |
| `PUT`    | `/api/storage/iscsi/settings` | `require_admin` — `{"enabled": true\|false}` |
| `POST`   | `/api/storage/iscsi/backstores` | `require_admin` — create a disk |
| `PUT`    | `/api/storage/iscsi/backstores/{id}` | `require_admin` — edit a disk |
| `DELETE` | `/api/storage/iscsi/backstores/{id}` | `require_admin` — `?delete_file=true&confirm=<name>` |
| `POST`   | `/api/storage/iscsi/targets` | `require_admin` — create an export |
| `PUT`    | `/api/storage/iscsi/targets/{id}` | `require_admin` — replace an export |
| `DELETE` | `/api/storage/iscsi/targets/{id}` | `require_admin` |
| `POST`   | `/api/storage/iscsi/apply` | `require_admin` — run `targetcli` now |
| `GET`    | `/api/storage/iscsi/backstores/{id}/snapshots` | `require_auth` — snapshots of a thin volume |
| `POST`   | `/api/storage/iscsi/backstores/{id}/snapshots` | `require_admin` — `{"name"}` |
| `DELETE` | `/api/storage/iscsi/backstores/{id}/snapshots/{snapshot}` | `require_admin` |
| `POST`   | `/api/storage/iscsi/backstores/{id}/clone` | `require_admin` — `{"name","snapshot","readonly?"}` |

Every mutation answers with the **full payload**, so the screen never has to
guess what a change did: `{ settings, capabilities, backstores, targets,
defaults, paths, zvol, state, apply? }`. `zvol` carries
`{ available, pools, parent }` — the UI only offers a thin volume when `zfs` is
installed and a ZFS pool exists. `state` carries `usable`, `enabled`,
`pending`, `applied_at` and `exported_targets`; `apply` is present on the
mutation that ran the pipeline and carries `{ applied, reason, reason_code,
commands, failed }` with a **`reason_code`** (`no_targetcli`, `no_kernel`,
`empty`, `off`) the UI localises instead of echoing English.

A CHAP secret is never returned: an initiator reads back as
`{ initiator_iqn, userid, has_secret }`.

## The two objects

**Disk (backstore).** `kind = fileio` is a regular file HomeVault creates and
sizes; `kind = block` is an existing block device and no size is enforced (ioctl
`BLKGETSIZE64` is the source of truth). A fileio disk must live **inside the
data directory or a storage pool**: the path is canonicalised, the parent folder
must already exist, and the result must stay under an allowed root — otherwise
`..` would let the admin point a root-owned `targetcli` at any file on the
system. `lun_count` is computed on every read, and a disk a LUN still serves
cannot be deleted.

**Thin volume (`kind = zvol`, P2, 2026-11-09).** HomeVault creates the disk
itself as a **thin ZFS volume** under `<pool>/homevault-iscsi/<name>`, so the
LUN is allocated on write instead of reserving its whole size, can be
snapshotted instantly and can be cloned without copying a block. The dataset is
the identity: the request names the pool and the size, never a path
(`/dev/zvol/<dataset>` is derived), and the volume is only ever created in
HomeVault's own folder. A non-ZFS pool is refused with the reason. The volume's
kind, name and path are not editable in place — converting a file backstore
into a zvol would silently re-point an exported LUN, so the answer is "create a
new disk".

Snapshots and clones are their own endpoints:

```
sudo zfs snapshot <pool>/homevault-iscsi/<name>@<snapshot>
sudo zfs clone <pool>/homevault-iscsi/<name>@<snapshot> <pool>/homevault-iscsi/<clone>
sudo zfs destroy <pool>/homevault-iscsi/<name>@<snapshot>
sudo zfs destroy -r <pool>/homevault-iscsi/<name>       # disk + its snapshots
```

A clone becomes a **new backstore of kind `zvol`** with its own record, ready to
be exported as another LUN; ZFS shares the snapshot's blocks until one side
changes. `DELETE …/snapshots/{snapshot}` only ever targets a dataset
HomeVault manages (the path must be `/dev/zvol/<pool>/homevault-iscsi/<name>`),
so these endpoints cannot snapshot or destroy somebody else's dataset.

**Export (target).** An IQN (≤223 chars, must parse as an iSCSI name and start
with `iqn.`), 1–8 portals, 0–32 LUNs each mapping a number (0–16383) to a disk,
0–32 initiators. An initiator entry is either bare (`userid` null) or CHAP
(`userid` + a 12–16 character secret, per RFC 7143). At most 32 exports and 64
disks.

## What gets built

One `targetcli` argv vector per object, run directly — never through a shell —
and only after the feature is on:

```
sudo targetcli /backstores/fileio create <name> <path> <size_bytes>
sudo targetcli /backstores/block create <name> dev=<path> [readonly=<true|false>]
sudo targetcli /backstores/<kind>/<name> set attribute emulate_write_cache=<0|1>
sudo targetcli /backstores/<kind>/<name> set attribute emulate_fua_write=<0|1>
sudo targetcli /backstores/<kind>/<name> set attribute emulate_tpu=<0|1>
sudo targetcli /iscsi create <iqn>
sudo targetcli /iscsi/<iqn>/tpg1/portals create <address> <port>
sudo targetcli /iscsi/<iqn>/tpg1/luns create /backstores/<kind>/<name> <lun>
sudo targetcli /iscsi/<iqn>/tpg1/acls create <initiator_iqn> add_mapped_luns=false
sudo targetcli /iscsi/<iqn>/tpg1/acls/<initiator_iqn> set auth userid=<userid>
sudo targetcli /iscsi/<iqn>/tpg1/acls/<initiator_iqn> set auth password=<secret>
sudo targetcli /iscsi/<iqn>/tpg1/acls/<initiator_iqn> create <lun> <lun> write_protect=<0|1>
sudo targetcli /iscsi/<iqn>/tpg1 set attribute authentication=1
sudo targetcli /iscsi/<iqn>/tpg1 enable
```

- **Write semantics are explicit per disk.** `write_policy=buffered` sets
  `emulate_write_cache=1`; `direct` sets it to `0` (write-through). The
  `emulate_fua` and `unmap` toggles set `emulate_fua_write` and `emulate_tpu`.
  The attributes are applied after the backstore exists and before any target
  is rebuilt; a failure stops the apply and is reported like a failed create.
  These columns survive an apply/restart (migration `090`).
- **Read-only is enforced where LIO supports it.** `targetcli-fb`'s fileio
  `create` has no `readonly` parameter, so HomeVault creates the object without
  one and maps every LUN explicitly with `write_protect=1` for a read-only
  backstore. Block backstores (including zvols) also receive `readonly=true` at
  creation. A zvol always uses the block backstore because `/dev/zvol/...` is a
  block device, while its persisted kind remains `zvol` for snapshot/clone
  management.
- **Apply rebuilds from the metadata, and only names what HomeVault owns.**
  Modules are loaded first, then every target and disk the database lists is
  forgotten (`targetcli /iscsi delete <iqn>`, `/backstores/<kind> delete
  <name>`), then each disk is created, then each enabled export is rebuilt —
  portals, LUNs, ACLs, CHAP attributes — with `enable` **last**, so an
  initiator can never log in to a half-built export. A missing object is the
  normal first-apply case, so those teardown failures are ignored; a failing
  create stops the pipeline and is reported with its argv and stderr.
  This is what makes "remove a LUN", "remove a portal" and "disable this
  export" actually take effect, and what makes a second apply safe. The app
  never runs `targetcli clearconfig`, which would also delete a target an
  admin configured by hand.
- **targetcli's automatic portal/enable are disabled for the rebuild.**
  `targetcli-fb` defaults to `auto_add_default_portal=true` and
  `auto_enable_tpgt=true`: left alone, `/iscsi create` publishes
  `0.0.0.0:3260` before HomeVault adds the configured portal (which then fails
  as already in use) and exposes a half-built TPG. Apply temporarily sets both
  preferences to `false`, serializes concurrent apply passes, and restores the
  operator's previous values even on failure.
- Turning the feature **off** unexports every listed target and removes the
  backstore objects HomeVault created; metadata and backing files stay on disk,
  so turning it back on is one click plus one apply.
- The only free-text values that reach a root command are file paths (canonical,
  root-checked), backstore names (`[A-Za-z0-9._-]`, ≤64), IQNs (parsed), initiator
  IQNs (parsed), portal addresses (IP literal or empty) and CHAP credentials
  (length-checked, never logged — `iscsi::redact_command` masks
  `password=` before anything is stored or shown).

## Apply is explicit

`state.pending` is true when the feature is on, at least one export is saved and
`settings.applied_at` is older than the newest relevant change. The status
banner turns that into a sentence, and **Apply now** is a toolbar button on every
visit. Nothing applies behind the admin's back: no scheduler, no watcher.

## Deleting a target removes its children itself (2026-11-28)

`iscsi_targets` has `ON DELETE CASCADE` on `iscsi_portals`, `iscsi_luns` and
`iscsi_acls`, but a cascade only fires when the connection has
`PRAGMA foreign_keys = ON`. `Database::configure_sqlite` applies that pragma
**once, to one pooled connection** (a documented limitation: PRAGMA is
per-connection), so a `DELETE` that lands on another connection leaves the
children behind. `delete_target` therefore deletes `iscsi_portals`,
`iscsi_luns` and `iscsi_acls` explicitly inside the same transaction before
the parent row, the pattern `scheduled_task_repo::delete` and
`notification_repo::delete` already use for the same reason.

What it prevented, live: an orphaned `iscsi_luns` row kept
`backstore_lun_count` non-zero after its target was gone, so forgetting that
backstore was refused forever with "still used by *a target*" while no target
existed to name. The backing file could no longer be deleted from the app.
Guard: `iscsi_repo::tests::delete_target_purges_its_children_without_relying_on_the_cascade`
(an in-memory pool with `foreign_keys = OFF`, so it fails on the old code).

## Tests on a workstation with the LIO stack installed

`tests/iscsi_integration.rs` asserts the absent-stack answer
(`no_targetcli`, empty command list) and branches on `targetcli_available`
when the stack is present. Three cases — forgetting a target, forgetting a
backstore, deleting a backing file — must complete a real
`sudo targetcli … delete`. Those are unreachable on a non-root shell that
cannot `sudo` while `targetcli` is installed (the appliance runs as `User=root`
and the root CI runner covers them), so they skip there through
`skip_teardown()` with a printed reason: a green run is never mistaken for
"the teardown was exercised". Run the suite as root
(`sudo target/debug/deps/iscsi_integration-…`) to execute all 13.

## Failure behaviour

- `targetcli` missing or a module absent → apply returns `applied: false`,
  `reason_code: no_targetcli` / `no_kernel` and an **empty** command list. The
  screen shows the reason and the editors stay hidden.
- A failing command stops the pipeline and returns the exact argv and its stderr
  in `failed`; the screen shows it as an alert in the status banner.
- The saved rows are re-validated on `POST /apply`, so a hand-edited database
  cannot reach `targetcli` unchecked.
- Deleting a disk with `delete_file=true` requires `confirm=<name>`; the name is
  compared after trimming, the path is re-checked against the allowed roots, and
  a block device is never unlinked.
- Deleting metadata is idempotent: a disk or target that was saved but never
  applied has no configfs object, and targetcli's "No storage object named" /
  "No such path" answer is treated as success. Permission and other host
  failures remain fatal.

## Security notes

- **Least privilege:** reads are `require_auth`, every mutation is
  `require_admin`; the routes sit behind the same CSRF middleware as the rest of
  the admin API.
- **CHAP secrets at rest:** sealed with AES-256-GCM by
  `src/storage/secret_box.rs`, with the associated data binding the target IQN
  and the initiator (`iscsi::chap_scope`) — a blob copied onto another export
  fails to open. Omitting `secret` on an update keeps the stored one; giving a
  new one re-seals with a fresh nonce. Secrets never leave the server, and are
  redacted from the command log.
- **Path safety:** every fileio path is canonicalised and must resolve under an
  allowed root; block paths must sit under `/dev`. Symlink escapes are rejected
  because the check runs on the resolved path.
- **No credential in the URL:** the delete confirmation travels in the query
  string only for the typed-name guard, and is never logged by the app.

## Hardware acceptance

The unit/integration suites prove the metadata and command contracts without
touching the host. `tests/iscsi_hardware_integration.rs` closes the remaining
gap with a real LIO target and initiator. It is **opt-in** and skipped by
default, because CI has no LIO stack and a skipped test must not read as a pass.

The acceptance suite was run on a disposable Linux host on **2026-11-25** with
`targetcli-fb`, `open-iscsi`, configfs and the LIO modules: **4/4 passed**. It
proved a byte-for-byte read/write round trip, CHAP refusal without/wrong
credentials and acceptance with the sealed secret, read-only write refusal, and
idempotent re-apply with data preserved.

```bash
# Build as the normal user so target/ never becomes root-owned.
cargo test --test iscsi_hardware_integration --no-run
# Run only the compiled test executable as root (it writes configfs and drives
# iscsiadm). Cargo itself must never run under sudo.
sudo env HV_ISCSI_HW=1 target/debug/deps/iscsi_hardware_integration-<hash> \
  --nocapture --test-threads=1
```

Prerequisites, all on a disposable host:

| Need | Why |
|---|---|
| root | `targetcli` writes to configfs, `iscsiadm` loads the initiator modules |
| `targetcli` + `target_core_mod`, `iscsi_target_mod`, `target_core_file`, `target_core_iblock` | the target side |
| `/sys/kernel/config` mounted | where the LIO objects live |
| `open-iscsi` (`iscsiadm`) + a running `iscsid` | the initiator side |
| `dd`, `cmp` | the byte-for-byte check |

The suite exports a 64 MiB fileio backstore on `127.0.0.1:3260` with a
per-process IQN (so a leftover export never collides with the next run), then:

| Test | Proves |
|---|---|
| `hardware_login_read_write` | a real initiator logs in, writes 4 MiB of a random pattern, reads it back and `cmp` finds them identical — and the bytes really reached the backstore file |
| `hardware_chap_is_enforced` | the same target refuses the login with no credentials and with a wrong secret, and accepts the secret the admin typed (sealed at rest, opened at apply) |
| `hardware_survives_reapply` | a second `POST /apply` — what a reboot runs — rebuilds the export idempotently and the data written before it is still there |
| `hardware_readonly_fileio_rejects_writes` | a read-only fileio LUN appears as `(ro)` and refuses a real initiator write |

`HV_ISCSI_HW_KEEP=1` leaves the export and the session in place after a failure
so it can be inspected with `targetcli ls` and `iscsiadm -m session -P 3`.

A skipped run prints the reason (`set HV_ISCSI_HW=1 …`, `the LIO stack is not
usable here: …`, `must run as root`), so the log always says whether the hardware
path was exercised.

## Full-volume guard (P0-12, 2026-11-05)

A fileio backstore lives on a filesystem HomeVault also uses; a client that
fills it can starve the host. `src/iscsi_guard.rs` runs a pass at startup
(3 min delay) then every 5 min:

- for each **writable fileio** backstore, it measures free space with
  `free_bytes_at` on the containing filesystem;
- below `VOLUME_FULL_RESERVE_BYTES` — or when the free space cannot be read —
  `IscsiRepository::set_backstore_readonly` sets `readonly = true` and a
  notification is raised;
- a block backstore or an already read-only store is skipped.

The protection is **reversible** (the admin can clear the read-only flag)
because refusing writes is recoverable while a corrupt backing file is not.
It is a guard, not a quota: size the fileio disk below the filesystem's free
space.

## Related

- **Shares** (`docs/guides/shares.md`) publish *files* over SMB/NFS/WebDAV; iSCSI
  publishes a *block device*, which a client formats itself.
- **Storage** (`docs/guides/storage.md`) owns the pools a fileio disk may live
  on and the devices a block disk may point at.
- **Dependencies** (`docs/guides/dependencies.md`) reports `targetcli` and the
  LIO modules on the maintenance screen.