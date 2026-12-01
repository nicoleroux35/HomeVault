# Groups Management

**Purpose:** Admin management of user groups and membership. Shared `GroupService` with the Users page.

## Backend

Handlers in `src/handlers/groups.rs`; service in `src/groups.rs`
(`GroupService::list_groups`, `is_admin_group`).

| Endpoint | Auth | Notes |
|----------|------|-------|
| `GET /groups` | auth | list groups |
| `POST /groups` | admin | create (name ≤32, lowercase/numbers/hyphens; optional `description`); every member must be an existing HomeVault user |
| `GET /groups/{name}` | auth | detail + members |
| `PUT /groups/{name}` | admin | rename and/or set the description — `{ name?, description? }` |
| `DELETE /groups/{name}` | admin | delete + purge every display-name reference (see below) |
| `POST /groups/{name}/members` | admin | add member `{ username }` — must be an existing HomeVault user |
| `DELETE /groups/{name}/members/{username}` | admin | remove member |
| `GET /groups/users` | admin | available users |
| `GET /users/{username}/groups` | admin/self | groups of a user — a HomeVault account with **no Linux identity** (host sync off, a bare dev/CI process) is a member of no OS group and answers `200 []`; an account with no `users` row is still a `400` |

**Status contract (2026-11-21).** Every endpoint that mutates a Linux group
shells out to `sudo groupadd` / `groupdel` / `groupmod` / `usermod`. When the
service account holds the installation's sudoers rule the call succeeds
(`200`); when it does not — a bare dev process, an unprivileged runner, a
missing `/etc/sudoers.d/homevault` — the answer is **`503` with the sudoers
sentence**, never a `400` and never a `500`. `group_failure()` in
`handlers/groups.rs` classifies it (`utils::process::is_privilege_failure`) and
`describe_failure` turns the raw `sudo: a terminal is required to read the
password` into an actionable message. A genuinely bad request (`User 'x' not
found`, a refused name, the protected group) stays a `400`; a missing group is
`400` too, but on a host without the grant `groupdel` refuses before it can
report "does not exist", so `DELETE /groups/{name}` also answers `503` there.
The frontend prints the translated capability sentence
(`server.sudo_denied`) in the page banner.

### Rename and description (2026-10-20)

`PUT /groups/{name}` (`handle_group_update`) accepts `{ name?, description? }`;
both are optional, so the same call renames, describes, or does both.

A rename is not just `groupmod -n`. Everything that keys on the group's
**display name** must follow, or the group silently loses access it was
granted. The handler migrates, after the OS rename succeeded:

| Reference | What moves |
|-----------|------------|
| `hv_groups` mirror | `name` + `full_name` (`homevault_<name>`), `gid` preserved |
| `resource_group_shares` | `group_name` (group-level resource grants, migration 051) |
| `transfer_quotas` | `subject_name` where `subject_type = 'group'` |
| `share_permissions` | `grantee_name` where `grantee_type = 'group'` |

Ordering matters: the OS rename runs **first**, so a refusal (name taken, sudo
missing) leaves every reference untouched. The dependent updates are
best-effort and logged — the OS rename already happened, so a failure there is
an inconsistency to surface, not something to roll back.

The admin group (`homevault_admin`) is refused: it is the application-admin
group, and renaming it would leave the role-derived membership dangling.
Host root is a separate group (`homevault_hostadmin`), never granted
automatically.

The description lives in the `hv_groups` mirror only (the OS group database
has no such column), so `GET /groups` fills it in from that table; a group
created straight on the host simply has none. `PUT` creates the mirror row if
it is missing rather than silently dropping the text. `description: ""` clears
it; omitting the field leaves it alone.

`GroupService::rename_group` is OS-only and knows nothing about those tables —
never call it without the handler's migration step.

### Membership validation and delete cleanup (2026-10-21)

`GroupService::create_group` / `add_user_to_group` provision a **real Linux
account** for each member (`ensure_linux_user`). An unchecked member name would
therefore create an OS account with no HomeVault user behind it — unmanageable
from this page and invisible to the Users list. Both handlers now require every
member to exist in the `users` table first:

- `POST /groups` → `400 "User '<x>' not found"`, checked before the OS group is
  created (no half-provisioned group).
- `POST /groups/{name}/members` → same check before any host command.
- `GroupService::normalize_member_list` trims, drops duplicates and enforces
  `MAX_GROUP_MEMBERS` (500); a blank name is a `400` rather than reaching
  `usermod -a -G <group> ""`.

**Delete purges everything keyed on the display name.** A rename migrates the
four references listed above; delete drops the same four, in
`handlers/groups.rs::purge_group_references` (split out so it is testable
without root):

| Reference | What is removed |
|-----------|-----------------|
| `hv_groups` mirror | the row (a stale description would reappear on a re-created group) |
| `resource_group_shares` | `revoke_all_for_group` |
| `transfer_quotas` | `subject_name` where `subject_type = 'group'` |
| `share_permissions` | `grantee_name` where `grantee_type = 'group'` |

Without the last two, a group deleted and later re-created under the same
display name silently inherited the old group's quota and share ACLs.

**No blocking commands on the async runtime.** Every `GroupService` method
shells out with `std::process::Command`. Handlers used to call them directly
from async code, so a hung `getent` (NSS/LDAP/SSSD) or `groupadd` on a locked
`/etc/group` stalled a Tokio worker — and with a few concurrent requests, the
whole runtime. All handler calls now go through
`crate::groups::run_group_op(op, closure)`: `spawn_blocking` under a 15 s
`GROUP_OP_TIMEOUT`, mirroring `run_share_op` in the shares module. The Users
page resolves the whole list's memberships in **one** hop
(`GroupService::get_users_groups`) instead of one per row.

## Frontend

- `frontend/src/routes/Groups.svelte`.
- `frontend/src/lib/services/api.ts`: `getGroups`, `getGroup`, `createGroup`,
  `updateGroup` (rename/description), `deleteGroup`, `getAvailableUsers`,
  `addMemberToGroup`, `removeMemberFromGroup`.
- The detail pane's "Identity" card (`groups-meta-card`) holds the rename input
  (`groups-rename-input`), the description input (`groups-description-input`)
  and one Save button. It is read-only for the protected admin group
  (`groups-meta-readonly`). Saving a rename re-hydrates the pane from the
  reloaded list, so the next save targets the new name.
- **A failed read is never rendered as an empty state (2026-11-21).** Each of
  the three loads keeps the rows already on screen and says why it failed, in
  the reader's language:
  - `/groups` → `groups-load-err` banner above the rail, so a broken `getent`
    no longer reads as "Aucun groupe";
  - `GET /groups/{name}` → `groups-members-err` replaces the checklist, and the
    member Save button disappears — an empty checklist would look like "nobody
    is in this group" and a save from it would look like a mass removal;
  - `GET /transfer-quotas/group/{name}` → `groups-quota-err` banner and the
    quota Save button is **disabled**: the form is still at its defaults, so
    saving would have replaced the group's real limits with "no limit".
- The page-level error banner (`groups-err`) is `role="alert"`, the success
  messages (`groups-ok`) are `role="status"`, so an async result is announced
  instead of only changing colour.
- `src/groups.rs` also backs the Users page's group assignment, so edits to one
  must be checked against the other (a regression once hid the real admin group
  from this page).

## Invariants

- The `homevault_admin` group is **listed read-only**, not hidden: it appears in
  the rail with the "Système" badge, its Identity card explains that the sudo
  grant is not renameable, and membership is read-only here
  (`groups-meta-readonly`, `groups-warn`). It cannot be deleted or renamed
  through this API (`GroupService::is_admin_group` fails the mutation). The
  optional host-root group `homevault_hostadmin` is filtered out of the list
  entirely and protected the same way: it is an explicit operator-only grant,
  never a checkbox.
- A user's OS group list distinguishes the two "not there" cases: an existing
  HomeVault account with **no Linux identity** answers `200 []` (member of no
  OS group — the state a bare dev/CI process creates), while an account with no
  `users` row stays `400`. The Users pane rendered the old shell-out error
  (`Failed to get user groups: User not found: …`) verbatim in a French UI.
- A privileged mutation the host refuses is a **`503` capability refusal**, not
  a `400` and not a `500` (see the status contract above).
- A member must be an existing HomeVault account: `create_group` provisions a
  Linux account for every member, so an unchecked name creates an unmanaged OS
  account.
- A delete must purge **all four** display-name references (see *Membership
  validation and delete cleanup*), not just the OS group.
- Handler calls into `GroupService` go through `run_group_op` (blocking pool,
  15 s ceiling) — never a direct call from async code.
- A rename must migrate **all four** display-name references listed above in the
  same request; a new table keyed by group name joins that list.
- Member-count cache: the page invalidates `/groups` cache after add/remove/delete
  so counts update immediately (a past bug showed stale counts for ~10 s).
- Error toasts must read `res.message` (a past bug read `res.error`, hiding real
  backend messages).
- **Editable since 2026-09-12** — `CLAUDE.md`'s frozen-area registry is gone, so
  `Groups.svelte`, its api.ts methods, `src/handlers/groups.rs` and
  `src/groups.rs` are open to edits. The invariants above stay binding: a change
  keeps the Rust integration + Playwright E2E suites green.

## Related

- [Users](./users.md)
- [Authentication](./auth.md)
