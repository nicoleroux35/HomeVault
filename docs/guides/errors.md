# Errors — how HomeVault reports them

This guide is the single description of the error model: what the API returns,
what the screen shows, what the person can do, and where each rule lives.
`docs/API.md` owns the status contract; this page explains how it is applied
end to end.

## 1. The envelope

Every JSON endpoint answers the same shape (`src/utils/response.rs`):

```json
{ "success": false, "message": "…" }
```

`message` is the canonical field. A few older handlers still answer `error`;
the frontend reads `message` first, then `error`, then a translated fallback
(`notifyError` in `frontend/src/lib/utils/notify.ts`). New code always uses
`message`.

A refusal never carries a stack trace, a `Debug` dump, raw `stderr` or a server
path. Host-command failures go through
`crate::utils::process::describe_failure()` (`src/utils/process.rs`), which
turns `sudo:`/permission/IO failures into one plain sentence and leaves an
unrecognised first line (trimmed, capped) otherwise.

## 2. Status classes

| Situation | Status | Helper |
|---|---|---|
| Malformed or refused body, invalid field | `400` | `json_error` |
| Missing / unknown / expired session | `401` | `json_unauthorized` (via `admin_guard`) |
| Signed in, not an admin (admin route) | `403` | `json_forbidden` |
| Valid request, resource does not exist | `400` today (documented, test-pinned) | `json_error` |
| Duplicate name / already running | `400` today | `json_error` |
| Missing tool, module or hardware | `503` | `json_unavailable(missing)` |
| Feature not implemented by this build | `501` | `json_not_implemented` |
| Internal failure (database, host) | `500` | `json_internal_error` |

The `400`-for-not-found and `400`-for-duplicate lines are deliberate for now:
they are the published contract and several E2E suites assert them. Changing
them is a contract change that must update `docs/API.md`, the specs and the
OpenAPI document together. Internal database failures already answer `500`
(they used to be `400`, which told the user to fix an input they had not
written).

## 3. Localisation

The backend has no request-scoped locale: handler messages are written in
English (`docs/I18N.md`). The frontend translates them at the API boundary:
`parseResponse()` in `frontend/src/lib/services/api.ts` runs every envelope
through `localizeServerMessage()` (`frontend/src/lib/utils/serverMessages.ts`).

- The catalogue covers the user-facing sentences: permission/sudo, share,
  group, VPN, SMART, replication and journal refusals, the account rules,
  authentication and rate-limit refusals, “not installed / not available”,
  “not found”.
- Dynamic details after a known prefix are translated recursively.
- **Unknown text passes through unchanged**, so a new backend rule stays
  visible instead of disappearing behind a generic message.
- The four locale files (`src/i18n/{en,fr,de,es}.toml`) own the strings; the
  `server.*` section is the backend-message catalogue.
- Background notifications (backup completed/failed/cancelled, scheduled task
  failures, replication and destination failures, database snapshot failures)
  are translated when the bell renders them (`localizeNotificationText`); their
  short title prefix (`Backup: <name>`, `Task: <name>`) stays as data.

## 4. What the screen shows

| Surface | Used for | Behaviour |
|---|---|---|
| **Inline field error** | validation of one field (`#c-username-err`, …) | stays next to the field, `role="alert"`, `aria-invalid` on the input |
| **Form alert** | a submit refused for a rule that spans fields | stays inside the form/modal, `role="alert"` |
| **Modal/dialog error** | an action that must not close on failure (VPN import, USB rule, SMART test, replication task) | the dialog stays open and names the reason; closing it made a refusal look like a success |
| **Notification toast** | one-shot action feedback | `notificationsStore`; survives the 30 s poll and increments the badge |
| **Empty/error state** | a listing or page that could not load | names the reason and offers *Retry* (Settings, Explorer, a directory that failed to list) |
| **Notification centre** | background events (backup, RAID, SMART, quota, UPS, ransomware) | severity, filters, open-in-app link, mark read |

Rules the screens follow (from `CLAUDE.md` and the design system):

- **Never a silent failure.** Every `await api.…` result is checked; a refused
  mutation sets an error state. A `catch` that only stops a spinner is a bug.
- **Never a false success.** A success message only appears after
  `res.success`. Secondary calls (role change after profile save) are checked
  too.
- **The message is actionable.** It names the field or the missing piece, not
  the internal function.
- **Focus is kept.** A modal that refuses keeps focus trapped; a closed modal
  returns focus to its trigger.

## 5. Retry and backoff

- Polling screens expose `http_status` (`api.ts` sets it on every response), so
  a `5xx` backs off instead of hammering the server.
- A failed listing shows *Retry* and does not keep the previous folder's totals
  on screen.
- Login/IP rate limits answer `429` with a wait message; the login form shows
  it without clearing the typed username.
- A background job that fails is reported once (notification) and stays in its
  history; it is not retried silently.

## 6. Background failures

A failure that nobody is watching still has to be visible:

- The notification engine polls health, backup jobs, app updates and UPS state
  and raises one notification per open condition (cleared when it recovers).
- Ransomware, antivirus, cache mover, quotas, scheduled tasks and database
  snapshots go through the same engine, so they honour the event toggles, the
  severity threshold and every external channel (email, SMS, webhook, push).
- `src/events.rs` writes the audit line for the journal; a background failure
  that matters to the operator gets a notification, not just a journal entry.

## 7. Testing the error paths

The error matrix is exercised at three levels:

1. **Rust integration** — `tests/*_integration.rs` assert the status and the
   envelope for validation, auth and capability refusals.
2. **E2E** — each screen's spec triggers its own refusals (empty form, wrong
   password, missing tool) and asserts the visible message.
3. **Manual matrix** — the error-testing pass documented in `TESTING.md`
   (2026-11-20) walks the classes above against a live instance: anonymous and
   invalid sessions, CSRF, malformed JSON, out-of-range values, duplicates,
   missing capabilities, concurrent requests, path traversal and XSS payloads.

When adding an endpoint, the minimum is: a `400` with the field named for a bad
body, `401`/`403` through `admin_guard`, `503` through `json_unavailable` when a
tool is missing, and a screen that shows the message (inline for a form, toast
for an action, error state with Retry for a page).

## 8. Framework refusals are normalised

Handlers answer the envelope themselves; the framework did not. The layer
`src/middleware/api_errors.rs` runs on the merged router and rewrites anything
that is not already JSON under `/api/`:

- a malformed body, an unsupported content type, a missing field (`422`, mapped
  to the documented `400`) or a wrong method now answer
  `{success:false,message}` instead of an empty `text/plain` body — the SPA used
  to throw “Unexpected end of JSON input” on those;
- parser details (`missing field … at line …`) are replaced by a plain sentence,
  so an internal schema is not leaked;
- an unknown `/api/...` path answers `404` instead of the SPA’s `200 text/html`
  (a typo used to look like a successful call);
- `Allow` and `Retry-After` are preserved.

A `101 Switching Protocols` is **never** touched: the body of an upgrade *is*
the live byte stream (`Terminal`, VM console, VM screen), and reading it to
normalise an "error" closed every WebSocket with "'Upgrade' header is missing"
(found 2026-11-21; `tests/websocket_upgrade_integration.rs` pins both the
upgrade and the ordinary-refusal path).

**The layer must sit inside `CompressionLayer`.** It reads the body to rewrite
it, so when it ran *outside* the compression layer it received the already
gzip/brotli-encoded bytes and embedded them in the envelope: a browser asking
for compression got
`{"success":false,"message":"\u001b\u007f\u0000\u0000D…"}` with no
`content-encoding` at all. That is what a user saw on the Backup destination
port field when they typed `70000` (found 2026-11-25). Two independent guards
now exist: the layer is added before `CompressionLayer` in `src/web/mod.rs`, and
`rewrite()` refuses a body that is not readable text (control characters or the
UTF-8 replacement char) and falls back to the documented sentence. A client-side
range check (e.g. the port field's 1–65535) is still required: the extractor
refusal names the shape, never the field.
`tests/api_errors_integration.rs` drives a real socket with `Accept-Encoding`
and pins the compressed-reply ordering.

### A numeric query field inside a `#[serde(flatten)]` struct

`serde_urlencoded` — the deserializer behind axum's `Query` extractor — hands
each parameter over as a string, and it buffers a flattened child struct into
`Content::String` values *before* that child sees it. A plain
`Option<u32>` field on the flattened struct therefore cannot be read: the
extractor fails and the framework answers `400 The request is not valid.`,
which names no field (found live 2026-11-28 on `/journal/export`, where it made
the System-source export always fail).

The rule: **a numeric query parameter that lives on a flattened struct carries
`#[serde(default, deserialize_with = "crate::utils::deserialize_opt_number")]`**
(`src/utils/query.rs`). It accepts a number and a numeric string, treats an
empty value as "not set", and still refuses a genuine typo. See
[System Journal](./journal.md#numeric-query-fields-must-survive-serdeflatten-2026-11-28).

The session gate is the **outermost** API layer, so an unknown or expired token
answers `401` before CSRF (`403`) or the body extractors run, matching
`docs/API.md`. CSRF refusals now carry the envelope too.

On the client, `ApiClient`:

- reads a non-JSON response instead of throwing, and falls back to a sentence
  per status;
- on `401` (or a CSRF `403` with a session that had existed) clears the stored
  tokens, raises `hv-session-expired`, and the shell returns to the login screen;
- translates every backend sentence through `serverMessages.ts`.

## 9. Capability and privilege refusals

A missing tool or module answers `503` naming it — `Syncthing is not installed
or not running on this server`, `smartctl is not installed on this server`,
`mount.nfs is not installed on this server`. A privileged command the service
account may not run (no sudoers grant) is the same class: handlers for groups
and shares now answer `503` with the plain sentence rather than `400`.

The SMART capability probe reports `available: false` when `smartctl` fails
(missing binary, unopenable device), so the Storage screen no longer offers
tests that can only fail; the scheduled S.M.A.R.T. task treats a non-zero
smartctl bitmask as a failure instead of reporting `success`.

## 10. Error matrix (tested 2026-11-20)

| Family | Cases exercised | Outcome |
|---|---|---|
| Session | anonymous, unknown/empty/expired token, logout, revoked mid-use | `401`, shell returns to login |
| CSRF | missing, wrong, stale pair | `403` JSON, client signs out |
| Authorization | member on admin routes, other user’s resources, own account deletion | `403` / clean refusal |
| Validation | malformed/empty JSON, missing field, wrong type, out-of-range, bad enum, bad cron, bad device name | `400` envelope, parser details hidden |
| Resources | unknown route, unknown id, wrong method, duplicates, oversized chunk, wrong offset, 21st upload | `404` / `405` / `400` / `409` / `413` / `429` |
| Rate/quota | login brute force, 600 anonymous req/min, transfer quota, negative quota | `429` / `400` envelope |
| Input safety | `..`, NUL, `/etc`, traversal in names, XSS payloads, SQLi strings, dangerous upload names | refused or safely renamed; never reflected as markup |
| Capabilities | Syncthing, SMART, iSCSI, aria2, rest-server, sudo-required actions | `503` naming the missing piece |
| Concurrency | duplicate user race, double task run, cancelled job | clean `400`/`409`, no SQL text leaked |

Known, deliberate limits: an unknown resource and a duplicate name still answer
`400` (the published contract, pinned by the E2E suites); a member sending a
malformed body to an admin route gets the generic `400` before the `403`; a
notification title keeps its short English prefix (`Backup: <name>`); and a very
large Explorer folder (thousands of entries) is slow to render.
