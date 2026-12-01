# ISO / IMG mounting (read-only)

**Purpose:** browse the contents of a disc image — an installer ISO, a `.img`
backup, a virtual-machine appliance — without extracting it or copying it
anywhere. The image is attached to a loop device read-only and appears in the
Explorer as one more folder, so a 6 GB ISO opens instantly instead of becoming
6 GB of files on the array.

**Who can use it:** any signed-in account may read what is mounted. Mounting and
unmounting are **admin-only** — both run root-owned `losetup`/`mount`/`umount`,
and a mount point is a directory the whole appliance can then browse.

## Where it lives

- **Screen:** Explorer sidebar → **Disc images** →
  `frontend/src/lib/components/explorer/IsoMountPanel.svelte`.
- **Backend:** `src/iso_mount.rs` (validation, slug, containment, argv
  generation, `/proc/mounts` parsing — all pure) and
  `src/handlers/iso_mount.rs` (HTTP surface, the only part that shells out).
- **Storage:** `{DATA_DIRECTORY}/iso/<slug>/` (the mount point) and
  `{DATA_DIRECTORY}/iso/mounts.json` (the label/loop-device index).
- **Dependencies:** `losetup` (util-linux), `mount`/`umount` (util-linux).
  When any is missing the panel says so and offers nothing, per
  `docs/API.md` → capability contract.

## Endpoints

| Method | Path | Guard |
|--------|------|-------|
| `GET` | `/api/explorer/iso` | `require_auth` — `{ available, iso_root, mounts[] }` |
| `POST` | `/api/explorer/iso` | `require_admin` — `{ path }` → the mounted row |
| `DELETE` | `/api/explorer/iso/{id}` | `require_admin` |

## Rules

- **Read-only, `nosuid`, `nodev` — and never `loop`.** The image is attached to
  a loop device first (`losetup --find --show --read-only`), then **that
  device** is mounted with `mount -o ro,nosuid,nodev <device> <dir>`. Read-only
  is not a nicety: a writable mount of an image that happens to hold a writable
  filesystem lets a browse operation mutate the source archive, and
  `nosuid`/`nodev` keep a crafted image from introducing a setuid binary or a
  device node into the appliance's namespace. The `loop` option is deliberately
  **omitted**: on the already-attached device it makes the kernel wrap it in a
  *second* loop device, so every image burns two entries of the kernel's fixed
  pool (`max_loop` is 8 on a stock kernel) and the appliance could hold only
  four images instead of eight (verified live — four concurrent mounts cost
  eight `/dev/loop*` nodes with `loop`, four without). `mount_is_read_only_nosuid_and_nodev`
  asserts `ro`/`nosuid`/`nodev` are present and `loop` is not;
  `mount_targets_the_device_losetup_reported` pins the device.
- **The mount point is derived, never requested.** It is
  `<iso_root>/<slug>`, where `iso_root` is `{DATA_DIRECTORY}/iso` and the slug
  is `<readable-name>-<16 hex digits of the full path>`. A client cannot name a
  directory. The hash is what lets `ubuntu.iso` in two folders mount side by
  side instead of one silently replacing the other, and being deterministic
  means re-mounting reuses the same directory instead of leaking one per
  attempt. `{DATA_DIRECTORY}/iso` is owned by the service account in both
  deployment modes, so the mount point directory is created directly; only
  `mount`/`umount`/`losetup` need root.
- **The image must already be readable by the caller.** The allowed roots come
  from `explorer::explorer_roots_for_session` — the exact function the Explorer
  sidebar uses — so a folder the sidebar would not show can never be mounted,
  and an admin's mount is bounded the same way the ⌘K search is.
- **A `..` is refused before `canonicalize`.** A lexical path like
  `/data/../etc/foo.iso` would pass a containment test on the string and then
  resolve elsewhere in the kernel, so the traversal is rejected outright first.
- **The extension is an allowlist** (`.iso`, `.img`). `mount` will treat many
  things as a filesystem; only a disc image goes through this path, and the
  refusal names the accepted set.
- **Mounting the same image twice is refused**, naming the first mount rather
  than stacking a second loop device on it.
- **The filesystem is the authority.** `mounts.json` only carries the label and
  the loop device of a mount `/proc/mounts` already confirms; a directory with
  no mount on it is never reported as mounted. A corrupt index degrades to "no
  known labels", not to an error.
- **A failed mount does not leak the loop device.** If `mount` refuses the image
  (not a filesystem, corrupt partition table), the handler detaches the loop
  device it attached and removes the directory before returning the error.
- **Unmounting re-derives and re-checks the mount point** from the id, so a
  crafted id cannot name a path. A detach failure after a successful `umount`
  is not reported as a failed unmount — the mount is genuinely gone.

## Status codes

Per `docs/API.md`:

| Situation | Status |
|---|---|
| Image outside the caller's roots, wrong extension, missing, `..` in the path | `400` — the request is refused on its merits |
| `losetup`/`mount` not installed | `503` — a capability this host lacks |
| No mount with that id | `400`, naming the id |
| Malformed body with a session | `400`, naming the field |
| No session / not an admin | `401` / `403` |

## Tests

| Suite | What it covers |
|-------|----------------|
| `src/iso_mount.rs` (`#[cfg(test)]`) | 21 unit — extension allowlist, slug determinism/collision/bounds, mount-point containment + `..` escape, pre-flight refusals, the four argv builders (`ro`/`nosuid`/`nodev`, **no `loop`** on the already-attached device, no `--detach-all`), `/proc/mounts` parsing and the "not mounted ⇒ not reported" rule |
| `src/handlers/iso_mount.rs` (`#[cfg(test)]`) | 5 unit — relative path, `..` traversal, missing file, a real file inside a root, mount-point derivation |
| `tests/iso_mount_integration.rs` | 11 — auth matrix, guard-before-body (`401` not `422`), payload shape, four refusal paths, unknown id, crafted id |
| `tests/e2e/explorer/explorer.spec.ts` §20 | 4 E2E — panel capability, a **real** `genisoimage`→`mount`→browse-through-Explorer→`umount` round trip (skipped when `genisoimage`/`losetup` are absent or no writable sidebar root exists), the wrong-extension refusal naming `.iso`/`.img`, and the non-admin 403 |
| `frontend/src/lib/components/explorer/IsoMountPanel.svelte` | covered by `npm run check` |

The E2E round trip in §20 (**4/4 Firefox and Chromium** against a real scratch
instance, 2026-12-01) is the part the Rust suites deliberately don't cover: a
genuine ISO9660 image is mounted, its `hello.txt` is listed through
`GET /explorer/list?path=<mount_point>`, and a clean unmount is asserted to
leave no loop device behind. The Rust unit/integration suites still refuse to
leave a device attached (they assert the argv and the containment directly), so
§20 is also the regression guard for the loop-pool fix: four concurrent images
now cost four loop nodes, not eight.

## Related

- [File Explorer](./explorer.md) — where the mounted folder appears
- [Storage](./storage.md) — disks and virtual disks
- [Rescue](./rescue.md) — a different read-only view of block devices
