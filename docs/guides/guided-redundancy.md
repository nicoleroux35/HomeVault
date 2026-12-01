# Guided redundancy (RAID layout suggestions)

**Purpose:** given the disks the machine actually has, show what layouts they
could become — RAID 0/1/5/6/10, and a mirror with a hot spare — with usable
capacity, efficiency, tolerated failures, rebuild time and a risk assessment.
A home user who does not know which RAID level to pick can compare the options
in plain language instead of reading `mdadm` documentation.

**Who can use it:** any signed-in account may read the recommendations. The
`apply` route is **admin-only** and destructive: it creates the selected array
through the same device gates and progress job as Storage → Create.

## Where it lives

- **Screen:** Storage → **Virtual disks** → **Suggest a RAID layout** →
  `frontend/src/lib/components/storage/GuidedRedundancyDialog.svelte`.
  The button has **two entry points on purpose**: the tab's empty state (a
  fresh machine has nothing to compare against) and the tab toolbar, which
  appears once `virtualDisks.length > 0`. Without the second one the
  suggestions became unreachable as soon as the machine owned a single array —
  exactly when a user plugs in a new disk and wants to know what it could
  become.
- **Backend:** `src/guided_redundancy.rs` (layout construction, capacity
  arithmetic, scoring, risk) and `src/handlers/guided_redundancy.rs`.
- **Storage:** the result is a virtual disk under
  `pool-<layout id>`; the dialog itself keeps no state — every open re-reads
  the live inventory.

## Endpoints

| Method | Path | Guard |
|--------|------|-------|
| `GET`  | `/api/storage/guided-redundancy?min_redundancy=none\|single\|double` | `require_auth` |
| `POST` | `/api/storage/guided-redundancy/apply/{id}` | `require_admin` — `{confirmed:true}` creates the layout |

## What is implemented, and what is not

**Implemented:** the recommendation engine, the live disk inventory, and the
apply path. `handle_recommend` reads `DiskService::get_available_devices()` and
excludes in-use disks; `handle_apply` regenerates the recommendation from that
same inventory (never trusts a client layout), maps it to a
`CreateRaidRequest` and calls `handle_raid_create`, so device validation,
same-type checks, name collisions, the progress job and the resync-speed hook
are shared with the Storage wizard.

**Safety.** Apply requires `{confirmed: true}`, is admin-only, and the dialog
asks for a second click that names the consequence before sending it. A
single-disk recommendation is refused (it is not a redundant array); use
Storage → Create for that. An unknown or stale id is a named `400` asking the
user to refresh, never a silent creation. The generated virtual disk is named
`pool-<layout id>` (`pool-raid1`, `pool-raid5`, …).

## Rules

- **Every id is stable.** `raid0`, `raid1`, `raid5`, `raid6`, `raid10`,
  `raid1_spare`, `single`. A layout is never offered under two ids, and the ids
  are what the score comparison and the tests key on.
- **RAID 0 and RAID 5 are never offered together.** `raid0_layout` is only
  generated below three disks and `raid5_layout` only from three up, so a
  comparison between the two is meaningless — a test that asserted it was fixed
  to compare the two layouts three disks actually produce.
- **Redundancy is rewarded, no-redundancy is penalised.** `score_recommendation`
  adds for double/single redundancy and subtracts thirty points from a
  no-redundancy layout, so capacity alone never outranks safety.
- **In-use disks are excluded.** `recommend_layouts` filters on `!in_use`
  before anything else; a disk that already belongs to an array is never a
  candidate.
- **The guard runs before the body is parsed.** `apply` takes raw `Bytes` and
  deserializes after `require_admin`, so an unauthenticated caller gets `401`.

## Accessibility note

The layout cards are real `<input type="radio">` elements inside a
`role="radiogroup"` with a label, not a clickable `<div>`. The previous version
selected a card with `on:click` only, which mouse and touch could use but a
keyboard could not. Hover and focus reveal the same affordance
(`:focus-within`, not `:hover` alone).

## Tests

| Suite | What it covers |
|-------|----------------|
| `src/guided_redundancy.rs` (`#[cfg(test)]`) | capacity arithmetic, layout ids, scoring |
| `tests/guided_redundancy_integration.rs` | disk-count matrix, filtering by `min_redundancy`, sorting, scoring |
| `tests/phase4_auth_integration.rs` | `401` without a session, `403` for a member, named `400` for an unknown layout |

## Related

- [RAID](./raid.md) — the creation wizard this dialog recommends layouts for
- [Storage](./storage.md) — where the array is actually created
- [Snapshots](./snapshots.md) — what protects the data once the array exists
