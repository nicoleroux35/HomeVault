# Traffic control (per-service bandwidth limits)

**Purpose:** stop one protocol server from saturating a home connection. The
admin gives SMB, NFS, FTP, WebDAV or SFTP a ceiling in kbit/s; HomeVault shapes
the traffic the appliance **sends** through the interface they pick. An optional
weekly schedule narrows when the limits apply, and a pause-all switch releases
the link in one click without deleting the policy.

**Who can use it:** any signed-in account can read the policy and its state;
saving, pausing and re-applying are **admin-only** — the policy drives
root-owned `tc` commands.

## Where it lives

- **Screen:** desktop app **Traffic control** → `frontend/src/routes/TrafficControl.svelte`
  (Network category, admin-only tile; hidden for a member session).
- **Backend:** `src/traffic_control.rs` (policy, validation, schedule
  arithmetic, `tc` command generation, apply/scheduler),
  `src/handlers/traffic_control.rs` (HTTP surface).
- **Storage:** `{DATA_DIRECTORY}/data/traffic_control.json` (atomic JSON write —
  no migration, the policy is a single document).
- **Dependency:** `tc` from **iproute2** (`src/dependencies.rs`, installed by
  `installer/install.sh`). Without it the screen still loads and says so;
  nothing is shaped.

## Endpoints

| Method | Path | Guard |
|--------|------|-------|
| `GET`  | `/api/network/traffic-control` | `require_auth` |
| `PUT`  | `/api/network/traffic-control` | `require_admin` — save + apply |
| `POST` | `/api/network/traffic-control/pause` | `require_admin` — `{"paused": true\|false}` |
| `POST` | `/api/network/traffic-control/apply` | `require_admin` — re-apply now |

`GET` returns `{ settings, capabilities, interfaces, state }`. `state` carries
`shaping`, `wanted`, a `reason` sentence for the event log and a
**`reason_code`** (`off`, `paused`, `no_interface`, `all_unlimited`,
`outside_schedule`, `apply_failed`) that the UI localises instead of echoing
English.

**`shaping` reports the kernel, `wanted` reports the policy** (2026-11-27).
`shaping` is `should_shape() && queue_present(interface)`, where
`queue_present` runs the read-only `tc qdisc show dev <iface>` (no privilege)
and looks for `htb 1:`. Deriving it from the saved policy alone made the card
claim "shaping active" right next to the red "The policy could not be applied"
alert whenever an apply failed (an interface that disappeared, a reboot that
cleared the queue, a hand-run `tc qdisc del`). When the policy wants shaping
and the kernel has no queue, `reason_code` is `apply_failed` so the screen can
say so.

The interface picker is ordered with the default-route interface first
(`network::default_route_interface()`, read from `/proc/net/route`), then the
addressable ones, then `veth*`. A container host otherwise lists one ephemeral
`veth*` per running container ahead of the real uplink — eight of them, real
interface last, on the development box. Nothing is hidden: an admin may
legitimately shape a bridge or a VLAN.

## Egress only — the honest limit

HomeVault shapes the **egress** direction on the chosen interface. That is the
direction the appliance controls: an `smbclient get` (a client downloading from
a share) leaves the NAS through this queue, so the acceptance case is covered.
**Ingress** shaping needs an intermediate functional block (IFB) device, and is
not applied. The API says `supports_download_limit: false` for every service,
and the screen repeats it, rather than implying a download limit exists.

## Management traffic is never shaped

`MANAGEMENT_PORTS = [22, 80, 443, 8443]` — SSH/SFTP, the web UI and the per-app
proxy. Their filters are skipped even if a service rule lists them, and the
default class stays generous. An admin must not be able to throttle their own
session out of the appliance.

## What gets built

One HTB queue, torn down and rebuilt on each apply:

```
sudo tc qdisc del dev <iface> root
sudo tc qdisc add dev <iface> root handle 1: htb default 30
sudo tc class replace dev <iface> parent 1:  classid 1:1   htb rate 1000000kbit ceil 1000000kbit
sudo tc class replace dev <iface> parent 1:1 classid 1:30  htb rate <total>kbit ceil 1000000kbit
# per limited service:
sudo tc class  replace dev <iface> parent 1:1 classid 1:100 htb rate <rate>kbit ceil <rate>kbit
sudo tc filter replace dev <iface> protocol ip parent 1: prio 1 u32 match ip sport <port> 0xffff flowid 1:100
```

**The root is deleted then added — never `replace`d** (2026-11-27). `tc qdisc
replace` on an existing HTB root answers `Error: Change operation not supported
by specified qdisc` (iproute2 6.1.0), so a `replace` pipeline only worked on
the very first apply: every later save reported "The policy could not be
applied" and kept the previous limits. A `del` on an interface that was never
shaped exits non-zero with `Cannot delete qdisc with handle of zero`; that is
the desired end state and is treated as success (`is_missing_qdisc_error`).

**The tree is trunk → children, and the trunk carries the ceiling.** HTB lends
tokens down a class hierarchy, never sideways: a child can only borrow what its
*parent* has to spare. Attaching the classes to the root and giving the trunk
the sum of the limits turned one 2 Mbit/s SMB rule into a 2 Mbit/s cap on the
whole interface — the default class and the management traffic in it included
(measured: 239 kB/s on an unlisted port, 2026-11-27). So:

- class ids start at `100`; the default class is `30`;
- the trunk `1:1` is `DEFAULT_CLASS_CEIL_KBPS` (**1 000 000 kbit/s**);
- the default class keeps a `rate` equal to the sum of the limits (the shaped
  budget stays the admin's) and a `ceil` of the same 1 Gbit/s ceiling, so
  unlisted traffic — and every management port, which no filter matches — can
  use the whole link;
- a limited service keeps `rate = ceil = its own limit`.

- `replace` on the classes and filters makes a re-apply idempotent.
- Disabling the feature, pausing, or leaving the schedule tears the queue down
  with `tc qdisc del dev <iface> root`; a non-zero exit because no queue exists
  is the normal case and is ignored.
- Every command is an argv vector run directly — never a shell string. The
  interface name is gated by `valid_interface_name` (≤15 chars, `[A-Za-z0-9._:-]`,
  never `lo`), the only free-text field that reaches a root command.
- The sudoers grant names `tc qdisc add …` and `tc qdisc del … root` (not
  `replace`), so the only root shapes reachable are the ones this module builds.

## Schedule arithmetic

A window holds `days` (0 = Monday … 6 = Sunday), `start_minute` and
`end_minute` (minutes after midnight). A window whose end is less than or equal
to its start **wraps over midnight** (`22:00 → 06:00`): it owns the tail of its
own day and the head of the next one, so a Sunday 22:00 → Monday 06:00 window
covers Monday 05:59 and starts the previous Sunday evening.

No window means "always". At most **8** windows; each needs at least one day
and non-equal times. The scheduler evaluates in **UTC** (the same instant the
`run_scheduler` loop polls).

## Scheduler

`web::run` spawns `traffic_control::run_scheduler`, one pass per **60 s**. A
pass reads the saved policy and reapplies only when the *effective* signature
changed (`interface`, shape on/off, each limited rate, window count), so a
schedule boundary flips the queue on its own and an idle pass runs no command.

## Settings and their limits

| Field | Range | Notes |
|-------|-------|-------|
| Interface | valid kernel name, not `lo` | Empty is allowed while the feature is off |
| Services | the five known ids, no duplicates | `rate_kbps = 0` means unlimited |
| Rate | 0 – 10 000 000 kbit/s | Validated against `MAX_RATE_KBPS` |
| Windows | 0 – 8 | Days 0–6, times 00:00–23:59, start ≠ end |
| Pause | boolean | Keeps the policy, removes the queue |

## Failure behaviour

- `tc` missing → apply reports `"The `tc` tool is not installed"` and does not
  pretend it shaped anything. The screen localises it through the generic
  `… is not installed` rule in `serverMessages.ts`.
- Every validation sentence (`The limit for '<svc>' must be between …`, the
  schedule refusals, `No interface is selected`, `The policy could not be
  applied`) is mapped to a `traffic.err_*` key in the four locales, so a
  mistyped rate is explained in the reader's language instead of being echoed
  in English (guarded by `serverMessages.test.ts`).
- A failing command stops the pipeline and returns `applied: false` with the
  exact command and its stderr in `failed`; the screen shows it as an alert.
- The saved policy is validated on `PUT` **and** again on `POST /apply`, so a
  hand-edited JSON file cannot reach `tc` unchecked.

## Related

- **Replication** (`docs/guides/replication.md`) has its own per-job bandwidth
  cap (`pv -L`), which is right for one bulk transfer; traffic control is the
  host-wide, per-protocol policy.
- **Network** (`docs/guides/network.md`) owns the interfaces this screen picks.

## Tests

- `src/traffic_control.rs` unit (**17**): validation (interface names, unknown
  and duplicate services, rate bounds, window bounds), the schedule arithmetic
  (plain, across midnight and across the week boundary), `should_shape` and the
  reason codes, the command pipeline (**del + add root**, trunk/children
  hierarchy, the default class ceiling, no management port ever filtered), the
  teardown gate, and `is_missing_qdisc_error` (an interface that was never
  shaped is not a failure; a real refusal still is).
- `src/network.rs` unit: `parse_default_route_interface` — lowest metric wins,
  a subnet row is not a default route, a down default route is ignored.
- `tests/traffic_control_integration.rs` (**8**): the auth matrix (reads need a
  session, mutations an admin), the payload shape, every validation refusal, the
  save/reload round-trip, pause/resume, **the honest state** (`shaping: false`,
  `wanted: true`, `reason_code: apply_failed` for an interface that cannot
  exist) and the picker order (default-route interface first). No test names a
  real interface, so nothing on the host is shaped.
- `tests/e2e/network/traffic-control.spec.ts` (**15**, Playwright): load and
  status, per-service rates, the schedule editor, pause-all, apply-now, the
  44px/aria-pressed weekday toggles, the named rate inputs, and §6 (2026-11-27)
  — a wanted-but-absent queue reads as stopped with a localised reason, the
  footer follows the kernel, a rate outside the allowed range is refused in
  French, and the picker offers the default-route interface first. Every
  backend call is intercepted, so the suite never runs `tc`.
- **Live pass 2026-11-27** (privileged scratch instance, root deployment, on a
  dedicated `veth` pair so the host's own uplink was never shaped): a real HTB
  tree built from the API, a measured 1000 kbit/s WebDAV class at 119 kB/s
  against 110 MB/s on an unlisted port, a second save actually changing the
  rate (the case that used to fail), pause/resume, and the scheduler restoring
  the queue ~40 s after a schedule edit with no request. Not verifiable here:
  a real 2.5G/10G uplink's throughput ceiling, and IFB/ingress (not
  implemented by design).
