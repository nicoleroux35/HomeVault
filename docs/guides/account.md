# My Account (self-service)

**Purpose:** The logged-in user's own profile, password, 2FA management, active
sessions and recent sign-in history, opened from the desktop topbar user menu.

## Backend

- Profile/password/2FA all reuse the auth endpoints: `GET /auth/me`,
  `POST /auth/2fa/setup` (`action: disable` / `backup_codes`), and password change
  via the user-update-password path used by the Users page.
- `POST /auth/2fa/setup` with `action: disable` requires the current password.

### Active sessions

- `GET /security/sessions` — the caller's own sessions. Each row carries an
  **opaque `id`** (a 12-char SHA-256 fingerprint of the token), `ip_address`,
  `created_at`, `expires_at` and `is_current`. The live session token is
  **never** in the payload.
- `POST /security/sessions/revoke` — `{ ids: [] }`; resolves each id only
  against the caller's own sessions (a foreign id/token is a 404), refuses the
  current session, and returns `{ revoked: n }`.
- `POST /security/sessions/revoke-all` — logs out every session except the
  current one (`{ revoked: n }`).

### Recent sign-ins

- `GET /security/login-history/{username}` — the caller's own history (an admin
  may request any username). Returns `attempts[]` with `username`, `ip_address`,
  `success`, `timestamp` and `user_agent`.

## Frontend

`frontend/src/routes/Account.svelte` is not a route: it is a desktop app window
(app id `account`) opened from the topbar user menu, lazy-imported by
`frontend/src/routes/Desktop.svelte` (`openAccount`). One `PageLayout` hosts a
two-column grid of `SectionCard`s (one column under 880px):

| Card | Content and actions |
|---|---|
| Identity header | Avatar (`UserAvatar`, regenerate button → `POST /auth/me/avatar`), full name / `@username · email`, "Member since", the 2FA state badge |
| Profile | Read-only username, editable full name + email, "Save profile" → `PUT /users/{me}`. The e-mail is optional but validated server-side (`AuthService::update_user`) — the button is not a form submit, so `type="email"` never runs; a refused address is a `400` and nothing is written |
| Password | Current + new + confirm, inline validation (length, mismatch, wrong current password, reuse), "Update password" → `PUT /users/{me}/password` |
| Two-factor authentication | Enrolment (secret + `otpauth://` link + 6-digit code + password), backup codes, disable form (`POST /auth/2fa/setup`) |
| Active sessions | `GET /security/sessions`, per-row revoke, "This device" badge, "Log out all others" (confirm) |
| Trusted devices | `TrustedDevicesCard` — `GET /identity/trusted-devices`, per-row and bulk revoke |
| Passkeys | `PasskeysCard` — `GET /passkeys`, add / rename / revoke (see [Identity](./identity.md)) |
| Rescue address | `RescueEmailCard` — two-step verify (`POST /identity/rescue-email`, `/verify`, `DELETE`) |
| Recent sign-ins | `GET /security/login-history/{me}` — IP, success/failure, timestamp, user agent |

- `frontend/src/lib/services/api.ts`: `updateMyAvatar`, `getMySessions`,
  `revokeSessions(ids)`, `revokeAllSessions`, `getUserLoginHistory`,
  `disableMy2FA`, `getMy2FABackupCodes`, `getTrustedDevices`,
  `revokeTrustedDevice`, `revokeAllTrustedDevices`, `getRescueEmail`,
  `setRescueEmail`, `verifyRescueEmail`, `clearRescueEmail`, `getPasskeys`,
  `deletePasskey`.
- The `isSelf` branch in `Users.svelte::handlePassword` shares the same
  session-invalidation behavior.
- Every refusal the API answers goes through `localizeServerMessage()`
  (`frontend/src/lib/utils/serverMessages.ts`), so a French UI names the reason
  in French: `Invalid verification code` → `account.2fa_code_wrong`,
  `Invalid password` → `account.current_password_wrong`.

## Invariants

- **Self password change invalidates every session for that account server-side,
  including the one making the request.** The page logs out and redirects to
  `/login` after a self password change (same fix required in the Users page's
  `isSelf` branch — keep the two in sync).
- **The session cards work on opaque ids, never on live tokens** — the list
  payload and the DOM must not contain `x-session-token` values. See
  [Security](./security.md) → *Session identifiers*.
- **The profile e-mail is validated server-side (2026-11-21).** Both profile
  forms save through a button, so the browser's `type="email"` check never runs
  and `pas-un-email` used to be stored and printed in the identity line.
  `AuthService::update_user` applies `identity::validate_rescue_email` (minus
  the "required" half, surrounding spaces trimmed) and answers `400 Enter a
  valid e-mail address` (`serverMessages.ts` → `users.email_invalid` in the four
  locales); nothing is written on a refusal. Guards:
  `tests/account_integration.rs`
  `test_self_update_profile_rejects_an_invalid_email`, E2E `account.spec.ts`
  4.6.
- A full-page loading flicker after every save/2FA action was removed.
- Disabling 2FA requires a non-empty password (validation error otherwise).
- **A refused step-up credential never signs the owner out (2026-11-21).** A
  wrong confirmation password or TOTP code on this screen is answered `400` by
  `POST /auth/2fa/setup` and rendered inline. It used to be `401`, which the
  SPA's global rule reads as an expired session: the token was cleared, the
  window vanished and the person landed on `/login`. Guarded by
  `tests/account_integration.rs` (`test_2fa_verify_wrong_code`,
  `test_2fa_disable_wrong_password`) and E2E `account.spec.ts` 7.4 / 8.4.
- **Editable since 2026-09-12** — `CLAUDE.md`'s frozen-area registry is gone, so
  `Account.svelte`, its api.ts methods, the `Account` import in
  `Desktop.svelte` and the `account.*` i18n keys are open to edits. The
  invariants above stay binding: a change keeps the Rust integration +
  Playwright E2E suites green.

## Related

- [Users](./users.md)
- [Authentication](./auth.md)
- [Security](./security.md)
