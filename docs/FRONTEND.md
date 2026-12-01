# Frontend Structure

Svelte 5 (runes) + TypeScript + Vite. Source in `frontend/src/`.

```
frontend/src/
  routes/          One .svelte component per app (Dashboard.svelte, Users.svelte, …)
  lib/
    services/api.ts   API client (single `api` singleton, all HTTP calls)
    services/websocket.ts  WebSocket helpers (terminal)
    stores/           Svelte stores / rune modules (auth, i18n, theme, …)
    components/       Shared + layout + theme + desktop + per-feature components
    types/api.ts      Request/response TypeScript types
    styles/           CSS (tokens, theme, app-layout)
```

## Routes (`frontend/src/routes/`)

Screens come from two registries (2026-10-19 audit — do not call the window
registry "routes"; the SPA has no per-screen URLs):

- **Gate routes** (`App.svelte`, driven by `$appGate.route`): `setup`, `login`
  (+ `recovery` and `error` as `<Login />` variants), `app` → `/desktop`.
  Everything else is a window on the desktop.
- **Window registry**: the `apps` array in `frontend/src/routes/Desktop.svelte`
  (24 entries: dashboard, storage, raid, explorer, docker, network, vpn,
  backup/restic, users, groups, quotas, shares, rclone/cloud-sync, syncthing,
  health, chat, downloader, rescue, widgets, edit-widgets, journal,
  virtual-machines, tasks, metrics) — this is the **single source of truth** for
  both the desktop icon grid and the launcher
  (`components/desktop/HvLaunchpad.svelte`), which renders directly from that
  array and cannot show an app that isn't really there. Three more windows are
  special-cased outside the array: `terminal` and `settings` (built inline in
  `Desktop.svelte`) and `account` (opened from the user menu). Apps opened from
  the launcher become draggable windows
  (`components/desktop/WindowFrame.svelte`). Each registered app is a `.svelte`
  file in `routes/` imported lazily by the desktop shell.
> `Quotas` (2026-09-14) is the read-only transfer-quota overview — not to be
> confused with the filesystem disk quotas on the Users home-folder card. See
> [transfer-quotas.md](./guides/transfer-quotas.md) and
> [quotas.md](./guides/quotas.md) for the collision.

> **Note:** `routes/AppsCenter.svelte`, `routes/Apps.svelte`, and
> `lib/components/theme/AppsCenter.svelte` were removed — they were dead
> duplicate launcher implementations (never imported by anything, with several
> cards pointing at apps that didn't exist). `HvLaunchpad` is the real,
> currently-used launcher and was already correct by construction (it has no
> hardcoded app list). `VPN.svelte` was fully built but not reachable from any
> UI until it was added to the `apps` array — see
> [guides/apps-center.md](./guides/apps-center.md) and
> [guides/vpn.md](./guides/vpn.md).

No routes are frozen (2026-09-12). The old frozen-area registry in `CLAUDE.md`
was replaced by the **engineering invariants** section (correctness/security
knowledge) and a **design-system governance** rule: any design change to an
audited screen must keep its tests green (Rust integration + Playwright E2E)
and re-capture a reference screenshot.

Three screens keep scoped `<style>` blocks (everything else is converted to
Tailwind-on-tokens
+ `data-testid` hooks; specs updated): `Desktop.svelte` (the shell — its scoped
`<style>` is the shared desktop-chrome CSS (dock, topbar, launcher, windows,
monitor widgets) — `hv-*` classes, 100%
token-driven, deliberately not converted (see `docs/guides/design-system.md` §8)),
`Metrics.svelte` (SVG chart strokes with `vector-effect: non-scaling-stroke`,
all token-driven — SVG paint properties can't be Tailwind classes), and
`Settings.svelte`, which keeps one small token-driven loader block
(`.set-spinner`; the save-button skin lives in `SettingsSaveButton`).
## Design system

The product has **one** design identity — "HomeVault Appliance v2" (2026-11-10,
from `Nouveau_design/DESIGN.md`), which replaced "Fluent Paper", "Frosted Glass
Modernism" and the first Appliance skin. The full
reference is **`docs/guides/design-system.md`**; the summary:

- `frontend/src/lib/styles/theme/tokens.css` is the **single source of truth**
  for design tokens. Every `var(--…)` in `.svelte`/`.css` must use the
  `--hv-` prefix. Values are bespoke HomeVault stops (one brand accent
  `#2E72C9` "HomeVault Blue", cool blue-grey neutrals `#1F2733` ink family,
  semantic `#167A4D`/`#96601A`/`#C0392B`, opaque `--hv-shell-*` surfaces), so
  the compliance is auditable in the file itself — no external framework is
  authoritative.
- **Opaque paper surfaces** — `--hv-shell-glass` `#FFFFFF` / card `#F6F8FB` /
  fill `#F3F6FA` / hairlines `#E3E8EF`; no backdrop blur anywhere in-window
  (a dark photo wallpaper must never wash out ink text). Depth comes from the
  layered shadow scale.
- **Appliance radius stops** — three corners, one value each: the **badge**
  stop (**8px**: inline badges, micro chips — `--hv-radius-badge`), the
  **control** stop (**12px**: buttons, inputs, selects, chips, rows — pinned on
  every button of every screen by E2E `desktop.spec.ts` `14.12`) and the
  **surface** stop (**20px**: windows, monitor widgets, modals, drawers,
  popovers, cards). `--hv-radius-pill` (980px) is the tag corner for filter /
  severity / category chips. The v2 refresh (2026-11-10) moved the container
  stop 18 → 20px and introduced the 9–16px squircle icon pill for widget
  headers, Settings tiles, window app tiles and dock tiles (see
  `docs/guides/design-system.md` §2.2/§3.2); the 16px window, 24px chrome-panel,
  8px and 10px control stops stay retired, and the aliases (`md`/`lg`,
  `2xl`/`3xl`/`4xl`, `sm`) resolve to those three values, so retune each family
  in one place. **Typeface: Inter** (self-hosted), two deliberate
  scales: `--hv-font-size-*` (content) and `--hv-text-*` (compact chrome, one
  step smaller). In markup both go through the one `app.css` `@theme inline`
  bridge — `text-*` = content, `text-c-*` = compact (UI audit W1); the
  `text-[length:var(--hv-…)]` spelling is banned (see
  `docs/guides/design-system.md` §2.1).
- **One component language, three layers**: primitives (`theme/`) → framework
  (`ui/`, shadcn-svelte / Bits UI) → page composites (`app/`) + desktop
  (`desktop/`). New screens use these — nothing hand-rolled per app.

### Icons — Lucide (`@lucide/svelte`)

The v2 design's icon grid is Lucide outline at `stroke-width: 1.8`. Every
product icon now goes through `frontend/src/lib/icons/lucide.ts`, a facade that
re-exports the Lucide component under the historical `Icon*` name (for example
`House as IconHome`, `HeartPulse as IconHeartbeat`). Route/component imports
use that facade (`import { IconHome } from '$lib/icons/lucide'`), so a screen
never depends on the package name and the retired Tabler/Phosphor imports do
not creep back.

Names that arrive as **data** (`<Icon name="folder">`, app registry `icon`,
settings catalogue, sidebar config) resolve through
`frontend/src/lib/icons/lucide-registry.ts`, a kebab-name → Lucide component
map. Add a key there whenever a new string can reach `Icon.svelte`.

There is **no sprite sheet and no icon prebuild**: the old
`generate-sprite.mjs` / `sprite-unified.svg` / `mapping-unified.ts` pipeline and
its boot-time fetch were removed on 2026-11-10. Vite tree-shakes the Lucide
components actually imported; the `icons-lucide` chunk is the only icon chunk.
`npm run icons:generate` no longer exists.

**The Fluent System Icons set
(`@fluentui/svg-icons`, `fluent-` prefix) was removed 2026-09-11**; Tabler and
Phosphor followed on 2026-11-10 when the sprite pipeline was retired.

### shadcn-svelte + Bits UI (2026-09-11, replaces Web Awesome and Fluent)

The shared component library is **shadcn-svelte** (copy-paste components in
`frontend/src/lib/components/ui/`, built on **Bits UI** primitives
(`bits-ui`). It replaces both the `@fluentui/web-components` pilot and the
`@awesome.me/webawesome` wrapper 1:1 — same wrapped theme components, same
external prop APIs, no call site needed updating.

- **Setup:** `components.json` (style `vega`, base `neutral`), the
  `shadcn-svelte` CLI as a dev dependency, the Tailwind v4 theme bridge in
  `app.css` (`@theme inline` + `:root`), and the generated
  `lib/components/ui/` primitives (see the inventory below). `lib/utils.ts` exports
  `cn()` (clsx + tailwind-merge) and the `WithElementRef` / `WithoutChildren*`
  type helpers. `cn()` wraps **`extendTailwindMerge`**, not plain `twMerge`:
  the product's own text scales (`text-c-*` compact chrome, `text-t-*` role
  ladder, `text-micro`, `text-md`) are registered as the `font-size` group, so
  a later size no longer swallows an earlier `text-white` as if it were a
  colour. Without that registration `cn(primaryBtn, …)` dropped `text-white`
  from every primary button and rendered ink on `--hv-primary` (3.12:1, an axe
  `color-contrast` failure frozen in the baseline until 2026-11-21; white on
  the shipped `#2E72C9` is 4.81:1). `tw-animate-css` supplies the
  `animate-in/out` utilities the dialog/select/tooltip use.
- **Primitive set (v2 refresh, 2026-11-10):** the missing registry primitives
  were added: `card`, `tabs`, `tooltip`, `dropdown-menu`, `popover`,
  `progress`, `separator`, `sheet`, `scroll-area`, `slider`, `textarea`,
  `table`, `avatar`, `skeleton`, joining the existing `button`, `badge`,
  `alert`, `dialog`, `input`, `checkbox`, `radio-group`, `select`, `switch`,
  `sonner` and `spinner`. `sheet` is the shadcn bottom/top/side overlay;
  `theme/Drawer` remains the product entry point for that pattern. Toasts are
  surfaced via `theme/Toast.svelte` (mounted once in `App.svelte`; `toast()`
  from `svelte-sonner`; light-only). `accordion`, `calendar`, `command`,
  `context-menu`, `input-group`, `pagination`, `toggle` and `toggle-group` are
  **not** installed — add one only with its first caller.
- **Charts (2026-09-13):** `lib/components/charts/` wraps **LayerChart**
  (Svelte 5 / d3) with `--hv-*` tokens: `DonutChart`, `BarsChart`,
  `TrendLineChart`. The Dashboard's CPU per-core panel uses `BarsChart`.
- **Drawer (2026-09-14):** `theme/Drawer.svelte` wraps the shadcn-svelte /
  bits-ui `Dialog` primitive (Svelte 5 native) positioned as a bottom/top/
  left/right sheet (slide-in/out animations, `--hv-*` tokens, backdrop
  dismiss controlled by `interactOutsideBehavior`). Prefer `Modal` on
  desktop; `Drawer` targets < 768px. Replaces the former Vaul Svelte
  implementation, which was the only dependency pinning a Svelte-4-era
  `bits-ui@0.21`/`@melt-ui/svelte@0.76` stack (npm ERESOLVE peer warnings on
  every install); Vaul's swipe/snap-points drag layer is dropped.
- **Theming is a bridge, not a theme object:** `tokens.css` (`--hv-*`) stays
  the single source of truth. `app.css`'s `:root` maps shadcn's semantic
  variables (`--background`, `--foreground`, `--primary`, `--ring`, …) onto the
  `--hv-*` tokens — #2E72C9 brand, #1F2733 ink on #FFFFFF/#F6F8FB paper,
  #E3E8EF hairlines, #C0392B danger — and the `@theme inline` block registers
  them as Tailwind v4 color/radius tokens (`bg-primary`, `text-muted-foreground`,
  `ring-ring`, `rounded-md`, …). A `variant="brand"`-style button therefore
  renders HomeVault's blue, not shadcn's default black; `success`/`warning`/
  `danger` render `#167A4D`/`#96601A`/`#C0392B`.
- **Wrapped components (external prop API unchanged):** `Button` → shadcn
  button (variants `primary`→default, `secondary`, `success`, `danger`,
  `warning`, `ghost`; `loading` renders the shared Spinner), `Badge` → shadcn
  badge (semantic tints from the `--hv-badge-*` tokens; `dot`/`pulse` stay
  hand-built), `Spinner` → shadcn spinner (lucide loader-2), `Modal` → shadcn
  dialog (bits-ui: declarative `open` prop + `onOpenChange` → `onclose`;
  `closeOnBackdrop=false` cancels `onInteractOutside`), `Toggle` → shadcn
  switch (`bind:checked`), `Alert` → shadcn alert (semantic tint variants,
  Tabler leading icon), `Input` → shadcn input, `Checkbox` → shadcn checkbox
  (bits-ui, `checked`/`indeterminate`), `Radio` → shadcn radio-group.
- **No Shadow DOM:** unlike Web Awesome/Fluent, these render real elements, so
  pages can style them with plain scoped CSS (the former `:global(wa-button)`
  hacks were rewritten to `:global(button.hv-btn)` / `:global(div.hv-alert)`).

### Styling policy — Tailwind on tokens (2026-09-12)

One styling method, one vocabulary. Everything reads the `--hv-*` tokens from
`tokens.css` (the single source of truth):

- **New components and screens** use Tailwind utilities (wired through
  `app.css` → `@theme inline` → `--hv-*` bridge) + the shared components. Never
  introduce a third color vocabulary.
- **No hardcoded values**: a color, radius, shadow, spacing or z-index in a
  page/component must be a `var(--hv-*)` (or a Tailwind token like `bg-primary`,
  `text-muted-foreground` that resolves to one). **No per-app class prefixes**
  (`dk-*`, `db-*`, `restic-*`, `cs-*`, …) — any repeated visual becomes a
  shared component or token.
- **Legacy hand-rolled `hv-*` classes** (`components.css`/`utilities.css`) stay
  on the existing screens until each migrates (checklist in
  `docs/guides/design-system.md` §8), but nothing new is written in them.
- A scoped `<style>` block is tolerated only for a genuine one-off page layout
  and must reference tokens for every value; the long-term goal is to remove
  them entirely.

The migration is tracked in `docs/guides/design-system.md` §8 — each screen is
converted in one pass (shared components + Tailwind, scoped CSS removed,
per-app prefix deleted), its E2E suite re-run and a reference screenshot
captured, then `TESTING.md` is updated in the same change.

Most of the app's real UI (native `<button>`/`<input>`/`<select>` styled with
`hv-*` CSS classes) does **not** go through the component library at all and is
out of scope for this migration — **except where a screen is deliberately
converted**, tracked per-screen below.

**Per-screen native-element conversion (beyond the shared component
library):**

- **`Login.svelte` (2026-09-14 re-skin — approved gateway design, see
  `design-system.md` §6.1):** markup/CSS rewritten as pure Tailwind-on-tokens
  with **no scoped `<style>`**; the `<script>` logic (setup-status detection,
  credentials → 2FA flow, modal error handling, recovery-code reset) is
  unchanged. Visuals: the desktop's own canvas gradient
  (`--hv-login-bg-gradient`, an alias of `--hv-desktop-bg`) with two blurred
  orbs, a live 24 h clock (`hour12: false`) in the desktop topbar's mono /
  tabular (`data-numeric`) / semibold voice with a sentence-case callout date,
  and a 380 px
  white card with a gradient logo tile, a title-1 brand `<h1>` over a
  body-size sentence-case step subtitle (standardized spacing from the
  `--hv-*` scale), gateway fields, the remember-me checkbox (shared primitive
  inside a 44px `<label>`), the forgot-password link, a primary
  CTA via `<Button>` + `bg-[image:var(--hv-login-btn-grad)]!`, and a footer.
  The 2FA step adds a step-progress indicator, 6 code boxes (44×52 px,
  brand-tinted `--hv-login-accent-soft` filled state), a 30 s TOTP countdown
  ring and a back link. Every primary button on the screen (sign in, verify,
  recovery, retry, the error modal's dismiss) shares that one CTA treatment.
  The accent is the brand accent — `--hv-login-accent` **is** `--hv-primary`
  (#2E72C9), so the screen is the desktop palette, not a second identity
  (`design-system.md` §6.1, 2026-10-17). Errors open the shared error `<Modal>` and shake the
  card (`animate-[hv-shake_0.4s_ease]`); a successful login scales + fades the
  card out before navigating to `/desktop`.
  **Still native**: username/password/recovery-code/new-password `<input>`
  fields (password-manager autofill risk), the 2 icon-only password-toggle
  buttons and the 6 TOTP boxes. `base.css` puts its global `input`/`button`
  defaults in `@layer base` (2026-09-15), so the field visuals carry Tailwind
  trailing-`!` modifiers as belt-and-braces and live on the **wrapper** div
  (`textInputClass` / `fieldWrapperClass` constants) — the inner inputs are
  transparent and borderless. **Verified live in a real browser**: form-submit chain, 2FA
  autofocus + auto-advance, remember-me checkbox, forgot/recovery flow, tab
  order (username → password → toggle → remember → forgot → submit), and
  responsive fit down to 360 px. All `login-*` testids are unchanged, so
  `tests/e2e/login/login.spec.ts` covers the new screen as-is.

- **`SetupWizard.svelte` (2026-09-14 re-skin — approved gateway design, see
  `design-system.md` §6.2):** markup/CSS rewritten as pure Tailwind-on-tokens
  with **no scoped `<style>`**; the `<script>` logic (step flow, validation,
  server-side availability, account creation, one-time recovery code, optional
  2FA enrolment) is unchanged. Visuals: blurred orbs + live 24 h clock, a
  520 px white card with the brand tile, wizard step dots (`setup-stepper-*`,
  `class:done`/`class:current`) + gradient progress bar, welcome step with 3
  feature cards, account step (centered avatar + username/fullname fields),
  password step (strength bars + requirement checklist), and a verification
  step with a summary card (avatar, username, admin badge, availability +
  masked password rows) before the green "create account" CTA (the Appliance
  success ramp since 2026-10-17 — `design-system.md` §6.2). **Since 2026-10-17
the wizard is 4 steps** (welcome, account, password, verify): storage, RAID,
  restore and the language picker were all removed — the language is detected
  from the OS/browser locale (see `I18N.md` → *How the active language is
  chosen*) and changed in Settings, while disks and backups live in their own
  apps. After
  creation the mandatory **amber recovery box** (`.hv-recovery-box`: white
  paper inside a 2px `--hv-warning` border, the one-time code on an amber
  `--hv-warning-light` chip, non-copyable, acknowledged via checkbox) then the
  optional **2FA box**
  (`.hv-2fa-box`: secret, otpauth link, code input, backup codes) appear in
  the same card.
  **Same field rules as Login**: native `<input>` kept for autofill; the gateway
  field look lives on the wrapper div (`fieldWrapperClass`), the inner input is
  transparent/borderless (`textInputClass`), and raw `input`/`button` visual
  utilities carry the trailing-`!` important modifier as belt-and-braces
  (`base.css`'s form-element defaults are in `@layer base` since 2026-09-15, so
  the utilities win on their own — the `!` is kept for consistency with the
  still-unlayered headings). Footer CTAs stay `<Button variant="secondary|primary">`
  (`hv-btn-secondary` / `hv-btn-primary` hooks preserved) restyled with the
  gateway gradients. **Verified live in a real browser** (mocked first-run API):
  step 0→3 walkthrough, strength/checklist states, availability row, recovery
  + 2FA screens, and responsive fit down to 360 px. `setup.spec.ts` was
  updated to correct broken selectors (stray `]2`/`]B` suffixes and `hv-alert-*`
  used as tag selectors → `.hv-alert-*` classes) and test 19.1 now walks the
  mandatory recovery step before 2FA.

## API client (`frontend/src/lib/services/api.ts`)

A single `ApiClient` class exported as `api`. Responsibilities:

- Injects `X-Session-Token` and `X-CSRF-Token` headers (from localStorage).
- The **single** HTTP path of the frontend: no screen carries its own
  `authedFetch` any more. `Docker.svelte` did until 2026-10-24 (ROADMAP 31.1)
  and now calls 59 Docker wrapper methods instead; see
  [guides/docker.md](./guides/docker.md#one-http-path-the-screen-runs-on-apits-2026-10-24-roadmap-311).
- Per-method GET caching with TTL + LRU/size eviction (`saveToCache`/`getFromCache`,
  default TTL 5 s, max 100 entries). `get()` reads `options.ttl ?? defaultTTL`,
  so an explicit `ttl: 0` means "no cache" rather than falling back to 5 s.
- `invalidateForMutation(endpoint)` on mutations: evicts the endpoint's own
  GET keys — and, after a `/settings/<group>` write, every `/settings` key too,
  because the aggregate `GET:/settings` that seeds the Settings window lives
  under its own key (otherwise a close/reopen right after a save re-seeds from
  pre-save data, E2E 15.2). A `/docker*` mutation evicts the whole `/docker`
  family for the same reason: one container action changes the stats and
  no-stats lists, the catalog's `installed`/`running` flags and, for an image
  pull, `GET:/docker/system/df`.
- `subscribeToProgress(jobId, …)` opens an `EventSource` to `/progress/{job_id}`.
- Methods grouped: auth, users, groups, docker, dashboard, network, vpn, rclone,
  syncthing, explorer, rescue, shares, restic, downloader, settings, security,
  widgets, terminal, avatars, server, encryption (`getEncryptedVolumes`,
  `createEncryptedVolume`, `unlockEncryptedVolume`, `lockEncryptedVolume`,
  `deleteEncryptedVolume`), notifications (`getNotifications`,
  `getUnreadNotificationCount`, `markNotificationRead`,
  `markAllNotificationsRead`, `deleteNotification`), and since 2026-10-24 (ROADMAP 31.1) the **whole**
  Docker surface — containers, images, networks, volumes, disk usage/prune,
  registries, daemon, Compose, community stores, app catalog and port checks.
  The Docker wrappers default to `cache: false` (the screen must show live
  daemon state after every action); only the three reads the desktop monitor
  shares with it keep a TTL. Wire shapes live in
  `frontend/src/lib/types/docker.ts`. See
  [guides/docker.md](./guides/docker.md).

Import pattern: `import { api } from '$lib/services/api';` then
`await api.getUsers()`.

## Stores (`frontend/src/lib/stores/`)

| File | Responsibility |
|------|----------------|
| `auth.ts` | current user, session token, login/logout |
| `appGate.ts` | application route guard: reads `/auth/setup-status` + the session and decides `setup` / `recovery` / `login` / `app` / `error`; `App.svelte` renders from `$appGate.route` (the standard route-guard pattern) |
| `i18n.ts` | active locale, `t(key)` lookup, translation map |
| `settingsDraft.svelte.ts` | Settings draft state (per-group baseline + dirty tracking + `saveAll()`); also holds the re-hydrated theme/accent |
| `activityStore.ts` | activity taskbar state |
| `weatherDisplayPrefs.ts` | weather widget display preferences |
| `notifications.ts` | persistent notification center (server-backed rows) |
| `contract.ts` | client/server contract mismatch flag (426) → desktop reload banner |
| `windowManager.ts` | open windows, focus/minimize/maximize, sizes |
| `monitorStore.ts` | desktop monitor-tile catalog (Resource/RAID/Security/VPN/Downloader/Syncthing/Calendar/Docker/Weather/Sessions/Health) + per-tile visibility + `refreshMs`, all persisted to the `/api/monitor-layout` blob |
| `widgetCatalog.ts` | `WIDGET_DEFS` — the 11 monitors (icon, accent, i18n keys, visibility key + setter), shared by `Widgets.svelte` and Settings > Widgets |
| `weatherLocation.ts` | the Weather monitor's saved city (localStorage) |
| `search.ts`, `wallpaper.ts`, `dragState.ts`, `explorerShareIntent.ts` | misc UI state |

Widget polling infra (`subscribeWidget` / `createWidgetPolling`) lives in
`components/desktop/widgetData.ts`, not in `stores/`. Toasts go through
`svelte-sonner` (`toast()` + the `Toast` component mounted in `App.svelte`).
Dashboard metrics are fetched directly via `api.ts`. There is no
`stores/theme.ts`, `stores/toast.ts`, `stores/widgetData.ts` or
`stores/dashboard.ts`.

(`desktopWidgets.ts`, `DesktopWidget.svelte`, `widgetTheme.ts`,
`WallpaperPicker.svelte` were removed — see [Widgets](./guides/widgets.md) and
[Wallpapers](./guides/wallpapers.md).)

## Shared components (`frontend/src/lib/components/`)

- `theme/` — design-system primitives + `index.ts` barrel export. The **used
  core** (canonical for new screens): `Spinner`, `Icon`, `Modal`, `Button`,
  `Badge`, `PathField` + `FolderPicker` (modal path picker) /
  `PathPickerField` + `FloatingPathPicker` (non-modal, draggable, portalled to
  `<body>`; locations sidebar + list/grid toggle; `mode="folder"|"file"` — the
  picker for new code), `UserAvatar`,
  `Alert`, `Toggle`, `Select`, `Input` (+ `WindowHeader` from
  `desktop/`), plus `Toast` (mounted once in `App.svelte`; `toast()` from
  `svelte-sonner`) and `Drawer` (bits-ui `Dialog` mobile bottom-sheet). The
  interactive ones (`Button`, `Badge`, `Spinner`, `Modal`,
  `Toggle`, `Alert`, `Input`, `Checkbox`, `Radio`) wrap the shadcn-svelte
  components in `ui/` (Bits UI) — see "shadcn-svelte + Bits UI" above.
  - **`Toggle` vs `Switch`** — two switches, deliberately:
    `Toggle` is a bits-ui `role="switch"` **button** (label rendered as a
    sibling span) and is the general-purpose one (Shares, Docker, Restic,
    Storage); `Switch` is a visually-hidden native `<input type="checkbox">`
    inside a `<label class="settings-toggle-label">`, for places that need real
    `input` semantics. Pick `Switch` only when something reads the checkbox
    itself. **The Settings screen is entirely on `Switch`** (sub-cards
    included — its E2E suite drives `.settings-toggle-label` +
    `input[type=checkbox]` via `flipSwitch()`, and the design fixes one toggle
    geometry screen-wide); do not put a `Toggle` back there.
- `ui/` — the generated shadcn-svelte components
  (`components/ui/{alert,avatar,badge,button,card,checkbox,dialog,
  dropdown-menu,input,popover,progress,radio-group,scroll-area,select,
  separator,sheet,skeleton,slider,sonner,spinner,switch,table,tabs,textarea,
  tooltip}`), copy-paste sources built on bits-ui. Import individual modules
  (`$lib/components/ui/button/index.js`), never a barrel that pulls everything
  in.
- `charts/` — **LayerChart wrappers** (2026-09-13) themed with `--hv-*` tokens:
  `DonutChart`, `BarsChart`, `TrendLineChart`. Used by the Dashboard CPU
  per-core panel; barrel export via `index.ts`.
- `app/` — **page composites** (2026-09-12) that standardize the page anatomy
  and kill per-app CSS reinvention: `PageLayout` (WindowHeader + sidebar/
  toolbar/footer + scrolling body), `StatCard`, `DataTable`, `SectionCard`
  (`title`/`titleSnippet`/`description`/`actions` + the optional `divider` prop
  — header hairline + compact body rhythm — added 2026-09-14 for stacked card
  lists such as the Users detail pane; a card's height is always its content),
  `EmptyState`, `FormRow`. New screens are built from these.
- `desktop/` — `WindowFrame`, `WindowHeader` (the one standardized in-window
  header — **icon tile + title only**: no `subtitle` prop since the 2026-09-14
  standardization, and since 2026-09-17 **no app fills its `center` / `extra` /
  `actions` / `actionLabel` slots** either, so the bar carries the 28px tile and
  the title and nothing else — page-level actions go in a `WindowToolbar` row
  under it. The props stay for the frame-provided header; E2E `14.11` fails any
  app that refills one. The tile is `--hv-winhdr-icon-size` = `--hv-winctrl-size`,
  the same 28px as the min/max/close trio, on one shared centre line, and it is
  a **perfect circle** (`--hv-winhdr-icon-radius: 50%`, the dock/topbar shape
  language — the trio stays square); the tile
  glyph is **16px, owned by `.hv-winhdr-icon :global(svg)`** — do not pass
  `size` on an icon snippet, the CSS clamp wins and the prop is dead noise,
  while `stroke` is not clamped and must stay),
  `WindowToolbar`
  (the standard action row under the header — `left` = search/filters/
  breadcrumbs, `right` = primary buttons; reached from `PageLayout`'s
  `toolbarLeft` / `toolbarRight` snippets),
  `WindowSidebar`
  (icon-rail collapse via `collapseable`/`collapsed`/`onToggle`, published as
  the `hvSidebarCollapsed` context) with its standard `WindowSidebarItem`
  (icon + label + count + detail + trailing action, icon-only when collapsed;
  the opt-in `variant="rich"` adds a two-line `subtitle` and a per-item
  `accent` colour tile — see [Settings](./guides/settings.md) — leaving every
  other consumer's markup untouched)
  and `WindowSidebarSection` (uppercase micro-label, hidden when collapsed),
  `WindowToolbar`, `WindowFooter`, `WidgetHeader`, `HvLaunchpad`, monitor-tile
  components. (`Wallpaper*`, `AppHeader`, `MonitorHeader` removed.)
  `WindowFrame` also renders the shared 36px **frame footer** under every
  window — help far left (opens the assistant), SE resize grip far right
  (the old invisible corner hotspot, now a labelled, keyboard-operable
  button) — see [desktop.md](./guides/desktop.md#frame-footer--help--resize-grip-2026-10-18).
- `settings/` — `vocabulary.ts` (the shared section/card/row/button class
  strings) + `SettingsCard.svelte` (the shell every sub-card is built on) +
  the embedded cards `AntivirusCard`, `AntiRansomwareCard`, `FirewallCard`,
  `UpsCard`, `SnmpCard`, `TlsCard`.
  (The old sidebar-Settings layout files were removed — `Settings.svelte` is a
  single component with a left category rail.)
- `storage/`, `docker/`, `vm/`, `search/` — feature-specific components.
  `search/` (`SearchBar`, `SearchResults`, `SearchItem`) backs the desktop
  command palette and is i18n-driven via the `[search]` locale table.
- `ErrorBoundary.svelte`, `LazyLoad.svelte`, `NotificationCenter.svelte`
  (persistent center: severity filters + unread-only + search),
  `WhatsNewModal.svelte` (post-update release highlights, once per version).

## Data freshness — no manual "Refresh" buttons (2026-09-08)

App windows have **no manual Refresh button**. `lib/utils/autoRevalidate.ts`
→ `onAppVisible(loadFn, { pollMs? })` re-runs a screen's load function when the
window/tab regains attention (`visibilitychange` → visible, `window` `focus`),
with a 1.5s cooldown to coalesce that pair; the `api.ts` 5s response cache
handles longer-term de-duplication. Wire it as an `onMount` return / `$effect`
teardown. Pass `pollMs` (~45s) for genuinely live screens (Docker, Health).

- Removed from: Users, Groups, Shares, Health, Docker, Restic (had no auto
  refresh — now use `onAppVisible`); Storage (extended — also `onAppVisible`);
  Journal, Syncthing, Dashboard, Network (already poll on an interval);
  Explorer (live filesystem watcher + `onVisibilityChange` now also re-lists
  the current directory).
- Still present, and correct — these are **actions**, not a page refresh:
  regenerate avatar (Account), regenerate response (Chat), retry connection
  (Login / Setup Wizard), rebuild partition table / repair RAID (Rescue),
  restart container / service (Docker / Shares), rescan folder (Syncthing),
  sync SFTP access / permissions (Shares), sync app store (Docker), re-query
  Ollama models (Settings → AI).

## i18n usage

Components call the `t` helper from `stores/i18n.ts` with dotted keys
(`t('users.title')`). The translation map is loaded from
`GET /translations` (mounted at `/api/translations`). See [i18n](./I18N.md).

## Build & check

```bash
cd frontend
npm install
npm run dev            # Vite dev server
npm run build          # production build → static/dist
npm run check          # svelte-check type checking
npm test               # Vitest: stores, helpers, shared components
npm run test:coverage  # Vitest + v8 coverage, ratcheted thresholds
npm run lint:ui        # i18n + design-token gates (ratcheted baselines)
```

The unit/component runner is **Vitest** (`vitest.config.ts`,
`src/test/setup.ts`) with `@testing-library/svelte` on jsdom. It runs in
seconds and needs no server. Keep the coverage thresholds in
`vitest.config.ts` moving up, never down; the same applies to the two lint
baselines (`lint-i18n-baseline.json`, `lint-tokens-baseline.json`) when you
translate a screen or replace a raw value with a token.

The cross-cutting visual gates live at the repository root:

```bash
npx playwright test tests/e2e/design/a11y.spec.ts   # axe-core, WCAG 2.2 AA
npx playwright test --config=playwright.visual.config.ts   # 360/768/1280
npx playwright test --config=playwright.compat.config.ts   # WebKit + mobile
```

## Related docs

- [Architecture](./ARCHITECTURE.md)
- [API Contract](./API.md)
- [Internationalization](./I18N.md)
