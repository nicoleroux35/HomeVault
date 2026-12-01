# Development workflow (multi-instance, VM tests, client contract)

**Purpose:** the tooling a developer needs beyond `cargo run` — running several
HomeVault instances side by side, testing against a real host, and keeping the
client/server contract in sync. Developer-only: it documents the checkout, not
a feature an end user opens.

## Multiple instances on one machine (`.local` names)

`scripts/dev-instance.sh` starts an isolated instance with its own data
directory, port and mDNS name, so several branches/agents can run at once
without colliding:

```bash
scripts/dev-instance.sh            # name/port derived from the git branch
scripts/dev-instance.sh dev-1 8081 # explicit name + port
```

It sets:

| Variable | Purpose |
|----------|---------|
| `PORT` | the instance's TCP port (derived from the name when omitted) |
| `DATA_DIRECTORY` | `~/.local/share/homevault-dev/<name>` — isolated DB/uploads/logs |
| `HV_MDNS_HOSTNAME` | the `.local` name (`<name>.local` instead of `homevault.local`) |
| `LOG_LEVEL` | defaults to `debug` |

`HV_MDNS_HOSTNAME` is read by `crate::mdns::mdns_hostname()`
(`src/mdns.rs`); it overrides the default `homevault` and is also used for the
TLS certificate SANs. An override Avahi would reject is ignored, so a bad value
falls back to `homevault.local` rather than breaking mDNS.

## Real-VM tests (`*.vm.test.ts`)

The default Playwright suite runs against a scratch server and never touches
hardware. Tests that need a **real host** (real disks/SMART, real systemd, real
mDNS, a real reboot) live in `tests/vm/` and match `*.vm.test.ts`. They are run
with a separate config and are never picked up by `npx playwright test`:

```bash
HV_VM_BASE_URL=http://hv-test.local:8080 \
HV_VM_ADMIN_USER=admin HV_VM_ADMIN_PASS=secret \
HV_VM_HOSTNAME=hv-test \
npx playwright test --config=playwright.vm.config.ts
```

Without `HV_VM_BASE_URL` every VM spec skips itself with a message, so the
suite can sit in the repo (and in an optional CI job) without failing on a
machine that has no VM. `HV_VM_HOSTNAME` is only used by the mDNS assertion.

## Local test harness (`test-fixer`)

The OpenCode `test-fixer` agent drives the whole suite through one script:
`.opencode/scripts/hv-test.sh` (local OpenCode tooling, not part of a
production checkout). It mirrors the CI stage order and reclaims disk between
stages.

```bash
.opencode/scripts/hv-test.sh disk                 # free space + target size
.opencode/scripts/hv-test.sh clean [--deep]       # artefacts / incremental
.opencode/scripts/hv-test.sh parity               # fmt, clippy, build, lib, integration
.opencode/scripts/hv-test.sh audit                # cargo audit + npm audit
.opencode/scripts/hv-test.sh coverage             # frontend coverage + ratchet, Rust coverage
.opencode/scripts/hv-test.sh installer            # installer/tests/*.test.sh
.opencode/scripts/hv-test.sh serve [--fresh]      # seeded scratch instance (PORT=8099)
.opencode/scripts/hv-test.sh e2e [--only=a,b,design,visual,compat,login]
```

The agent also performs a **real-user pass** through the Playwright MCP on the
scratch instance (`serve`): every app, its primary action, notifications and
error messages. Sudo is authorised for the specific tests that genuinely need
root (PAM, mount/mdadm probes, root-only installer scenarios); never for
`cargo`/`npm`/`npx`.

## Server environment variables

Read by the running binary (not by `dev-instance.sh`):

| Variable | Effect |
|----------|--------|
| `PORT` | HTTP listen port (default 8080) |
| `DATA_DIRECTORY` | data root (default `/var/lib/homevault`) — DB, uploads, logs |
| `HV_MDNS_HOSTNAME` | `.local` name (default `homevault`) |
| `LOG_LEVEL` | tracing filter (default `info`) |
| `HOMEVAULT_SETUP_ALLOW_REMOTE` | `1`/`true`/`yes` lifts the **local-network** check on the first-run bootstrap routes — the same-origin and rate-limit checks still apply (see `setup-wizard.md`) |
| `HOMEVAULT_TRUSTED_PROXIES` | comma-separated IPs whose `X-Forwarded-For` / `X-Real-IP` are believed for the client IP used by the login throttle and the audit history. A **loopback** peer is always trusted (a reverse proxy on this host); every other peer's headers are ignored (see `auth.md`) |
| `HOMEVAULT_SQLITE_FULL_SYNC` | `1`/`true`/`yes`/`full` makes every metadata commit durable (`PRAGMA synchronous=FULL`) instead of the default `NORMAL`; one fsync per write transaction, so slower writes buy crash safety (P2-14) |
| `HOMEVAULT_REQUIRE_PINNED_IMAGES` | `1`/`true`/`yes`/`on` refuses to install a catalog app whose rendered compose file contains an image without `@sha256:<64 hex>`; off by default (P1-27) |
| `HOMEVAULT_BTRFS_MAINTENANCE` | `0`/`false`/`no`/`off` disables the built-in conditional balance + weekly TRIM loop; on by default (P1-22) |
| `HOMEVAULT_WEEKLY_HEALTH_REPORT` | `0`/`false`/`no`/`off` disables the weekly aggregated health notification; on by default (P2-12) |
| `HOMEVAULT_WITNESS_URL` / `HOMEVAULT_WITNESS_NODE` / `HOMEVAULT_WITNESS_TOKEN` / `HOMEVAULT_WITNESS_TTL` | third-site replication witness: base URL, this node's lease name, optional bearer token and lease TTL (10–86 400 s, default 60). Unset = no witness (P2-15) |
| `HOMEVAULT_OLLAMA_URL` | base URL of the Ollama daemon for the AI assistant and the knowledge base (default `http://localhost:11434`). Production never sets it. It exists so a test can prove the **offline** path deterministically: `tests/rag_integration.rs` asserted "an embedding failure is an error, not an empty result" by assuming no Ollama ran, and that assertion broke the moment this host installed the assistant — the test failed *because the product worked*. Point it at an unreachable port to exercise the failure path anywhere |

## Versioned client/server contract

The SPA and backend ship together, but a cached bundle can outlive an update.
The contract makes that fail loudly:

- `CONTRACT_VERSION` lives in **both** `src/api_contract.rs` and
  `frontend/src/lib/services/api.ts` — bump both, and only on a **breaking**
  API change.
- The SPA sends `X-HomeVault-Contract` on every request; the server answers
  `426 Upgrade Required` on a mismatch (`middleware::contract`), and the shell
  shows a reload banner.
- `GET /api/meta` is the unauthenticated discovery endpoint.

## Related

- [Architecture](../ARCHITECTURE.md) — build/run, request flow, the contract.
- [Backend Structure](../BACKEND.md), [Frontend Structure](../FRONTEND.md).
- `CLAUDE.md` — the testing rules every change must satisfy.
