# Network

**Purpose:** Ethernet interface configuration, WiFi scan/connect, diagnostics, and
connection summary.

## Persistance (2026-10-20)

`apply_interface_config` changes the live state only (`ip`, `dhclient`,
`/proc/sys`); `persist_interface_config` (`src/network.rs`) is called by the
config handler afterwards to make the change survive a reboot. Two backends,
probed in order:

1. **netplan** — `<base>/99-homevault-<name>.yaml`. The `99-` prefix and the
   `ethernets.<name>` key keep the file scoped to the one interface the admin
   touched; the `renderer` is **mirrored** from the existing netplan files
   (lexicographically last declared value wins, like netplan's own merge), so
   a NetworkManager-managed host is never silently handed to networkd. Static
   v4 + static v6 share one `addresses:` list and one `routes:` table
   (duplicate keys are a netplan parse error). The file is written mode 600
   over `sudo tee`.
2. **ifupdown** — `/etc/network/interfaces.d/homevault-<name>`, only when the
   include directory exists **and** `/etc/network/interfaces` sources it.

With neither backend, the request still succeeds (the live state is applied)
but the message becomes `"(temporary — persistence unavailable)"` and the
frontend shows the `network.temp_config` warning toast. A persistence failure
must never fail the request; it is logged as a warning. The YAML/stanza
rendering is pure and unit-tested (`test_netplan_yaml_*`,
`test_ifupdown_stanza_*`); no secrets are ever written (the Wi-Fi PSK stays in
wpa_supplicant's store).

## Apply, verify, roll back (2026-10-21)

Since 2026-10-21, persisting is followed by **actually applying** the persisted
file (`apply_persisted_config`, called by the config handler right after
`persist_interface_config`), so runtime and boot state can no longer drift by a
re-apply cycle and the admin sees in the same session that the file is
loadable and equivalent to what is on the wire:

1. **Capture** — before anything is touched, the handler reads
   `get_interface_config(name)`: that pre-change state is the rollback target.
2. **Live apply** — unchanged (`ip`, `dhclient`, `/proc/sys`); on failure
   nothing has been touched yet and the raw error is returned.
3. **Persist** — as above; `persist_interface_config` now returns a
   `PersistedChange` carrying which backend took the write plus the
   pre-change snapshot of our own netplan file (read back via `sudo cat` —
   after the first write the file is root-owned mode 600).
4. **Reconcile (netplan backend only)** — `netplan apply` re-asserts the exact
   settings the live step already put in place, then the wire is **verified**
   with a 10 s polling grace (250 ms steps, `VERIFY_GRACE`/`VERIFY_STEP`):
   static v4 address present, default route `via` the configured gateway,
   static v6 `addr/prefix` present, interface still up. The verdict is a pure
   function (`check_live_state_matches`, unit-tested) fed by live reads.
5. **Roll back on any failure** — both halves: restore the previous netplan
   file (or delete ours when none existed — `sudo rm -f` scoped to
   `/etc/netplan/99-homevault-*.yaml`), run `netplan apply` again, then
   re-apply the previous live configuration via `apply_interface_config` —
   that last step is what keeps the operator's own session alive. The API
   answers `success:false` with the failure detail; `Network.svelte`
   reloads the interfaces so the cards reflect the rolled-back wire.

Design decisions worth keeping:

- **Ifupdown stays write-only.** Its stanza is applied by `ifup` at boot; an
  `ifdown`/`ifup` pair would tear the interface down under the operator — the
  exact concern the rollback pattern closes for netplan. `ifupdown` changes
  there answering `(persisted)` without a reconcile.
- **Renderer choice is never invented**: only our own `99-homevault-*` files
  are written/restored; on a failed reconcile the distro's files are untouched.
- **A DHCP change needs *a* lease after the apply** (any global v4 address) —
  the wire must converge for the change to count as applied.
- The `netplan apply`, `chmod 600 /etc/netplan/99-homevault-*.yaml`,
  `rm -f /etc/netplan/99-homevault-*.yaml` and
  `cat /etc/netplan/99-homevault-*.yaml` shapes are scoped in the sudoers
  file (`src/setup.rs::configure_sudoers`) for the legacy non-root service
  mode; the root systemd service routes through sudo transparently.
- **The interface-control grants are scoped too (ROADMAP 7.4).** `ip` is
  granted per object — `addr *`, `-4 addr *`, `-4 route *`, `-6 addr *`,
  `-6 route *`, `link *` — so the network feature can rewrite addresses and
  routes but cannot reach `ip netns`/`ip tunnel`/`ip rule`. `dhclient` is
  granted (`-r <if>` release + `<if>` renew): `ip_sudo("dhclient")` was used
  for DHCP renew/release but the binary had **no grant at all**, so a DHCP
  interface could never be renewed as the service account. `wpa_cli` gets one
  entry per subcommand the module runs (`list_networks`, `status`, `scan`,
  `scan_results`, `add_network`, `set_network`, `enable_network`,
  `select_network`, `save_config`, `remove_network`) rather than `-i * *`,
  which would also delegate `terminate`.
- `netplan.io` is an optional dependency (`src/dependencies.rs`,
  `installer/install.sh`): Ubuntu always ships it, Debian hosts without it
  fall through to ifupdown or stay temporary-only.

## Deadlines on every host tool (2026-10-24, ROADMAP X.2)

Every command of this module used to be a bare `Command::output`. The module
runs on the blocking pool (its handlers wrap it in `spawn_blocking`), so a
wedged tool pinned that blocking thread — and because `GET /network/interfaces`,
`/wifi/status` and `/summary` are polled on every view of the Network screen,
the calls piled up behind the wedged one. Each call now goes through
`crate::utils::process::run_timed` behind one local `run_command(cmd, timeout)`
helper (plus `ip_sudo_run` for the privileged mutations):

| Call | Deadline | Why |
|---|---|---|
| `ip … show`, `wpa_cli status`/`list_networks`/`scan_results`, `ethtool`, `sudo cat`, `ps` | `NET_PROBE_TIMEOUT` 10 s | one-shot read; the screen polls it |
| `ip addr add\|flush\|route`, `dhclient`, `wpa_cli` connect/select/save, `netplan apply`, `sudo tee`/`chmod`/`rm` | `NET_WRITE_TIMEOUT` 30 s | can wait on the sudo/PAM stack or systemd-networkd |
| `ping -c 1 -W 2` | `NET_PING_TIMEOUT` 5 s | carries its own `-W 2`; the deadline only covers teardown |

`sudo tee` (writing `/etc/resolv.conf`, `/proc/sys/net/ipv6/...`, the netplan
file) goes through `run_timed_with_stdin`, which feeds the content from its own
thread and closes stdin afterwards — the previous bare `.spawn()` +
`wait_with_output()` could hang forever on a `tee` that never read.
`run_command` keeps a non-zero exit as *data*: `wpa_cli` reports a refusal with
stdout/stderr and the caller reads it, while only a spawn failure or a timeout
is an error. A source guard
(`test_no_subprocess_of_this_module_runs_without_a_deadline`) fails if a bare
`.output()`/`.spawn()`/`.status()`/`wait_with_output()` comes back.

## `dhclient` is start-then-verify, never wait-for-exit (2026-11-26)

`dhclient <iface>` stays in the foreground while it retries, configures the
interface, and **only then** re-execs itself into the background. Both shapes
break a "run it and read the exit code" call, and both were observed live:

- **Without a lease it never exits.** With no DHCP server on the segment the
  deadline killed it, so a lease could never arrive and the operator only read
  "no lease".
- **With a lease the daemon keeps our pipes.** The parent exits but the
  backgrounded child still holds the inherited stdout/stderr write ends, so
  `run_timed`'s drain threads never saw EOF: the call blocked for minutes past
  its deadline and the config `PUT` answered **nothing at all** — the change had
  already been applied and rolled back behind a request that never returned.

So the module never waits for it:

1. `run_dhclient`/`dhcp_acquire` starts it through
   `crate::utils::process::spawn_detached` (both streams `/dev/null`, its own
   process group — no pipe for the daemon to inherit).
2. The verdict comes from the **wire**: `DHCP_VERIFY_GRACE` (10 s) polling for
   any global IPv4 address (IPv4) or any non-link-local IPv6 address (DHCPv6).
3. On a grace that expires the whole group is stopped
   (`stop_detached_tree` — a plain `Child::kill` misses the daemonised
   grandchild) and the answer names the segment to go and check.

`run_timed` itself is now hardened for any *other* tool with the same shape:
`pipe_reader_grace` bounds the reader joins, so a surviving child can no longer
park a caller past its own deadline.

## The three failure paths that must restore state (2026-11-26)

A configuration change is not atomic anywhere, so each failing branch has to put
back what it already destroyed:

1. **Live apply fails** → the handler re-applies the captured `previous_config`
   (`apply_interface_config`). Both branches destroy first (DHCP releases the
   lease and flushes the addresses; static flushes before adding), so without
   this a DHCP change on a segment with no server left the card with **no
   address at all** while the answer only blamed the missing lease.
2. **Persist fails** → the request still succeeds with
   `"(temporary — persistence unavailable)"`; the live state is already applied.
3. **Reconcile fails** (`netplan apply` + verify) → the previous netplan file is
   restored (or ours deleted) **and** the previous live configuration is
   re-applied through `apply_interface_config`; only then is the error written.

## The session-safety refusal covers a plain config change too (2026-11-26)

`refuse_if_carries_session_address` compares interface *names* — right for a
bond/VLAN mutation, too blunt for a config change (re-applying the current
address is normal). `refuse_if_moves_session_address(peer, name, config)` is the
narrow rule used by `PUT /interfaces/{name}/config`: it refuses, before a single
`ip` runs, **only** when the card hosting the caller's TCP peer is about to lose
the address that peer is using. Found live — that change ran `netplan apply`,
dropped the Wi-Fi link, rolled the wire back, and then had nowhere to send the
answer. The peer comes from `middleware::PeerAddr` (the socket), never a header;
a same-address re-apply is allowed through.

## Lease detection is per interface, not per file (2026-11-26)

`has_dhcp_lease` used to answer `true` as soon as any lease file existed.
`/var/lib/dhcp/dhclient.leases` is **global**, so on any host that had ever run a
DHCP client every card read as `method: dhcp` — including one holding a static
address. That is not cosmetic: `get_interface_config` is the rollback target, so
a wrong method restored the wrong configuration. The global files are now parsed
for an `interface "…";` block naming the card (`lease_interfaces`), and the `ps`
fallback matches the real `dhclient <name>` / `-v6` argv (`line_names_interface`)
instead of the literal `dhclient.*<name>` needle that could never appear.

## Link aggregation and VLAN devices (2026-11-04, phase B5 + B6)

Two ways to grow a wired network out of the physical NICs, both creating a
**new virtual interface** and then handing it to the *same* configuration path
a physical card uses — `apply_interface_config` → `persist_interface_config` →
`apply_persisted_config`, i.e. apply, verify, roll back.

| Feature | Creates | Modes / bounds |
|---|---|---|
| Link aggregation (bond) | `bondN` (`ip link add … type bond`, members attached with `ip link set <nic> master <bond>`) | `802.3ad` (LACP, needs a switch configured for it) or `active-backup` (needs no switch support) |
| VLAN | `<parent>.<vid>` (`ip link add link <parent> name … type vlan id <vid>`) | id `1..=4094`; parent is a physical NIC or a bond |

**What the appliance refuses, and why**

- **A virtual device is never offered as a candidate.** `docker0`, a `veth`
  pair and a `vmnet` device are `ARPHRD_ETHER` to the kernel but have no port
  behind them, so `is_physical_nic` — the `/sys/class/net/<name>/device`
  symlink resolving outside `/devices/virtual/` — decides, not the name. The
  same check runs in the handler, so a direct `POST` cannot smuggle one in.
- **A bond member must be a physical NIC** (not a bond, VLAN, bridge, tunnel
  or radio), listed once, and at least one is required.
- **A change that would cut the session is refused before any `ip` runs.**
  `refuse_if_carries_session_address` compares the request's **TCP peer**
  (`middleware::PeerAddr`, never `X-Forwarded-For`) with the address each local
  interface holds: if the operator is talking to the appliance through an
  interface the change would re-role (a member being enslaved, a bond or VLAN
  being deleted), the answer is a `400` naming that interface. This is the one
  case no verify/rollback step can report — the reply path is gone — so it is
  rejected up front instead of attempted. A peer on no local interface (a
  remote admin) is not blocked.
- **Deleting only touches our own devices.** `delete_virtual_device` re-checks
  that the target really is a bond or a VLAN, so a typo can never take down a
  physical card; a bond's members are detached first so the NICs come back as
  ordinary Ethernet devices. The persisted netplan file goes with it, or the
  next `netplan apply` would resurrect a device that no longer exists.

**Extending a live bond** is allowed (only the missing members are attached);
**changing its mode** is not — the driver refuses that under load, so the
answer is an explicit error rather than a silent no-op.

Persistence uses the same two backends and the same file-per-interface rule as
the rest of this guide (`render_virtual_device_yaml` /
`render_ifupdown_virtual`). Creating a device does **not** run the full
reconcile: it touches no existing address, so `netplan_apply_and_verify` only
applies the new file and, if netplan rejects it, removes it again and says so —
leaving the live device the `ip` step already created.

Privileges: `ip link add … type bond|vlan`, `ip link set … master|nomaster`
and `ip link delete` all ride the existing per-object `ip link *` sudoers grant
(`src/setup.rs::network_grants`); two explicit `add` entries were added so the
grant file names what the feature needs, and
`test_bond_and_vlan_commands_are_covered_by_the_ip_grant` maps every argv the
module builds to a grant.

Not implemented on purpose: no automatic *migration* of an address from a
member NIC onto its new bond. Moving the appliance's own address is exactly
the session-severing action above; the admin configures the bond (or the VLAN)
through the normal per-interface card, from an interface that is not being
moved.

## Static routes (P1-7, 2026-11-05)

`src/static_routes.rs` adds HomeVault-managed IPv4/IPv6 routes for networks
that are reached through another gateway (a second router, a lab segment, a
VPN subnet). The screen is the **Routes** card in the Ethernet tab.

- **Validation** — `destination` must be a CIDR network with a non-zero
  prefix (the default route belongs to the interface gateway), `via` must be a
  unicast address of the same family, `interface` a plausible Linux name
  (≤ 15 chars), and `metric` 0–65535. The destination is canonicalised
  (`192.168.20.7/24` → `192.168.20.0/24`).
- **Apply** — `sudo ip -4|-6 route replace <cidr> via <gw> dev <iface>
  [metric N]` under `NET_WRITE_TIMEOUT`. The route is then read back with
  `ip route show <cidr>`; only a line carrying both `via <gw>` and
  `dev <iface>` counts.
- **Rollback** — `ip route replace` is atomic: a refused command changes
  nothing. If the read-back or the JSON save fails, the previous saved route
  is re-applied (or the new one deleted when there was none), so the screen
  never reports "saved" while the wire disagrees.
- **Persistence** — successful routes are stored in
  `{DATA_DIRECTORY}/data/static_routes.json`. At boot a background task waits
  `BOOT_REAPPLY_DELAY` (20 s) for the interfaces, then re-applies the list;
  failures are logged and the entries are **kept**, because a slow DHCP lease
  is not a reason to forget the operator's routes.
- **One route per destination** — saving a second route for the same CIDR
  replaces the first, mirroring `ip route replace`. Deleting a saved route
  whose kernel entry is already gone still removes the entry (a reboot before
  the boot re-apply must not leave a row that can never be cleaned up).
- **Capability** — `GET` reports `available: false` when the `ip` command is
  missing; mutations answer **`503`** naming `iproute2 (ip)`. A malformed
  request stays `400`.
- **Never a shell** — every host command is an argv vector through
  `run_timed`/`sudo`, and the parser never interpolates user input into a
  script.

## Backend
Router built by `src/handlers/network.rs::create_network_router` and nested at
`/api/network` (`src/web/mod.rs:1069`).

Wi-Fi operations shell out to `wpa_cli` (sudoers-granted, see
`src/setup.rs`), which ships in the **`wpasupplicant`** package — installed by
`installer/install.sh` and re-checked in its Step 4. An Ethernet-only host is
unaffected: the Wi-Fi endpoints report the tool as unavailable.

| Endpoint | Auth | Notes |
|----------|------|-------|
| `GET /network/interfaces` | auth | list interfaces |
| `GET /network/interfaces/{name}` | auth | interface detail |
| `GET /network/interfaces/{name}/config` | auth | IP/DNS/gateway config |
| `PUT /network/interfaces/{name}/config` | admin | change config — persisted **and applied** (apply-verify-rollback, see above); a failed reconcile answers `success:false` after the wire was rolled back to the pre-change state |
| `PUT /network/interfaces/{name}/state` | admin | bring up/down (`{ up }`) |
| `GET /network/wifi/scan` | auth | scan APs. `available:false` + `reason_code` (`no_interface` / `privilege_denied` / `tool_failed`) when the scan could not run at all — an empty list then means "nothing was measured", not "nothing in range"; `reason` carries the server's English detail for the log |
| `GET /network/wifi/status` | auth | WiFi status |
| `POST /network/wifi/connect` | admin | connect (`{ ssid, password, security }`) |
| `POST /network/wifi/disconnect` | admin | disconnect (`{ ssid }`) |
| `GET /network/bonds` | auth | bonds, physical-NIC candidates, the two supported modes |
| `POST /network/bonds` | admin | `{ name?, mode, members[] }` — creates a bond or attaches members to a live one; refused when it would cut the caller's own session |
| `DELETE /network/bonds/{name}` | admin | deletes the bond, hands its NICs back, removes its persisted file |
| `GET /network/vlans` | auth | VLAN devices, valid parents, `max_vid` |
| `POST /network/vlans` | admin | `{ parent, vid }` → `<parent>.<vid>`; `vid` bounded to `1..=4094` |
| `DELETE /network/vlans/{name}` | admin | deletes the VLAN and its persisted file |
| `GET /network/routes` | auth | `{ available, routes[], interfaces[] }` — saved static routes with an `active` flag; `available: false` when `ip` is missing. `interfaces` is the **routable** list the form must offer: no `lo`, `veth*`, `docker*`, `br-*`, `virbr*`, `vmnet*` (a bridge/veth has no reachable next hop, so `ip route … via` answers "Nexthop has invalid gateway"); bonds and VLANs stay |
| `POST /network/routes` | admin | `{ destination, via, metric?, interface }` — validated, `ip route replace`, read back, then persisted; one route per destination; `503` when `ip` is missing |
| `DELETE /network/routes` | admin | `{ destination, interface }` — removes the saved route from the kernel and the store; `503` when `ip` is missing |
| `GET /network/diagnostics` | auth | gateway/DNS/internet checks |
| `GET /network/summary` | auth | connection summary — `public_ip` is filled from the 15-min `PublicIpCache` when it is warm (never a fetch per poll); `null` on a cold cache, and `GET /network/public-ip` fills it |
| `GET /network/public-ip` | auth | public IP (geo lookup) |
| `GET /network/services` | auth | managed network services list — not currently called by `Network.svelte` or `api.ts` |

## Frontend

- `frontend/src/routes/Network.svelte`.
- `frontend/src/lib/services/api.ts`: `getNetworkInterfaces`,
  `getNetworkInterface`, `getNetworkInterfaceConfig`,
  `updateNetworkInterfaceConfig`, `setNetworkInterfaceState`, `scanWifiNetworks`,
  `getWifiStatus`, `connectWifi`, `disconnectWifi`, `getNetworkDiagnostics`,
  `getNetworkSummary`, `getPublicIp`, and the virtual-device pair
  `getNetworkBonds`/`createNetworkBond`/`deleteNetworkBond` and
  `getNetworkVlans`/`createNetworkVlan`/`deleteNetworkVlan`.
- The **Link aggregation and VLANs** section of the Ethernet tab: one card per
  feature, listing what exists and holding the create form. The mode radios
  say which one needs a switch configured; the VLAN field states the `1..4094`
  bound; deleting asks first and names what the network loses. `Network.svelte`
  is runes-based (`$state`/`$derived`) throughout.
- **The Routes card's interface picker offers `data.interfaces` only** — the
  runtime filter above, never `interfaces` (the whole inventory). Offering a
  Docker bridge produced a kernel refusal the person could not act on.
- **The Wi-Fi empty state distinguishes "nothing in range" from "the scan could
  not run".** `available:false` renders `network.scan_reason_<code>` (a stable
  backend code, translated on the client — the JSON API has no request locale);
  an unknown code falls back to the server's sentence so the cause is never
  hidden. The card's diagnostics summary is derived from the three booleans and
  the `network.diagnostics_*` keys, never the server's English `message`.

## Invariants

- All 18 endpoints require a session (a past audit found them wide open). Read
  endpoints use `require_auth`; config/state/WiFi/bond/VLAN mutations use
  `require_admin` — do not collapse that split to "no check".
- **A change that would cut the caller's own session is refused, never
  attempted** — `refuse_if_carries_session_address` (name-based) for the
  bond/VLAN paths and `refuse_if_moves_session_address` (address-based) for
  `PUT /interfaces/{name}/config`. The peer comes from the TCP socket
  (`middleware::PeerAddr`), never a header. Verification and rollback cannot
  report a change that severed the reply path, so the refusal is the only honest
  answer for that case.
- **Every failing branch restores what it destroyed** (live apply → re-apply the
  captured state; reconcile → previous netplan file **and** previous live
  configuration). See "The three failure paths" above.
- **Nothing waits for `dhclient` to exit** — it only daemonises on success, and
  its daemon keeps inherited pipes. Start detached, verify the wire, stop the
  group on failure.
- Toast messages use translation keys (a past bug hardcoded English strings);
  diagnostic labels are not double-prefixed (a past bug produced "Gateway Gateway
  reachable").
- The `[network]` section of `fr.toml` must stay fully translated (a ~50-key gap
  existed; DE/ES were correct).
- The verify verdict `check_live_state_matches` is pure and unit-tested; the
  live netplan path itself needs a real host (see `TESTING.md` — "remaining to
  test live"). Never run `netplan apply` outside the apply-verify-rollback
  pattern.
- **Every host command carries a deadline** (see above): `run_command` /
  `ip_sudo_run` are the only allowed shapes. A bare `Command::output()` in this
  module is a regression — the source guard test fails on it (ROADMAP X.2).
- **Editable since 2026-09-12** — `CLAUDE.md`'s frozen-area registry is gone, so
  `Network.svelte`, the network handlers and the `network.*` i18n section are
  open to edits. The invariants above stay binding: a change keeps the Rust
  integration + Playwright E2E suites green.

## Related

- [API Contract](../API.md), [VPN](./vpn.md)
