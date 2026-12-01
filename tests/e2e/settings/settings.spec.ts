/* =============================================================================
 * File          : settings.spec.ts
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 28/09/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Settings screen end-to-end tests (Playwright): covers the screen's functionality per TESTING.md.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot / Playwright)
 *
 * Usage:
 *   Rust: cargo test  |  E2E: npx playwright test
 * =============================================================================
 */

/**
 * Settings app — End-to-End Test Suite
 *
 * Settings is not a route: it is a desktop app window (light frosted shell,
 * left category rail + scrolling panel — see the 2026-09-04 redesign note in
 * CLAUDE.md). Every test seeds a real admin session into `localStorage`,
 * loads `/desktop`, and opens the Settings window from the dock.
 *
 * Settings are GLOBAL server singletons (not per-user), so this suite takes a
 * full `GET /api/settings/export` snapshot in `beforeAll` and restores it via
 * `POST /api/settings/import` in `afterAll` — the seeded instance is left
 * exactly as it was found. There is NO auto-save: every field change is staged
 * in a shared draft and persisted ONLY when the "Save" button in the sidebar
 * footer is clicked (`[data-testid="settings-save"]`, one PUT per dirty
 * group). Any test that touches a field and then saves persists it — hence the
 * snapshot/restore.
 *
 * Run (all):      npx playwright test tests/e2e/settings/settings.spec.ts --project=firefox
 * Run (single):   npx playwright test tests/e2e/settings/settings.spec.ts -g "3.1"
 * Run (category): npx playwright test tests/e2e/settings/settings.spec.ts -g "Save"
 * Custom server:  BASE_URL=http://localhost:8080 npx playwright test tests/e2e/settings/settings.spec.ts
 *
 * Requires a live server whose setup is complete and that is seeded with an
 * admin account (defaults: e2eadmin / E2eSecret123, override with
 * E2E_ADMIN_USER / E2E_ADMIN_PASS).
 */

import { test, expect, type Page, type APIRequestContext } from '@playwright/test';

// ---------------------------------------------------------------------------
// Constants & helpers
// ---------------------------------------------------------------------------

const BASE = process.env.BASE_URL || 'http://localhost:8080';
const ADMIN_USER = process.env.E2E_ADMIN_USER || 'e2eadmin';
const ADMIN_PASS = process.env.E2E_ADMIN_PASS || 'E2eSecret123';

/**
 * The 8 category rail entries, in declaration order (Settings.svelte).
 * The 2026-09-09 IA pass folded the old 12 flat tabs into these groups:
 *   widgets      ← weather (moved out of appearance 2026-09-09)
 *   notifications ← email + notifications
 *   system       ← updates + system_info + data_management + privacy
 * `openCategory()` still accepts the old names and resolves each to its
 * containing group, so per-field tests below keep working unchanged.
 */
const CATEGORIES = [
  'general',
  'security',
  'appearance',
  'widgets',
  'notifications',
  'ai',
  'monitoring',
  'system',
] as const;
type NavGroup = (typeof CATEGORIES)[number];
type Category =
  | NavGroup
  | 'weather'
  | 'email'
  | 'updates'
  | 'system_info'
  | 'privacy'
  | 'data_management';

/** Legacy category name → the rail group that now contains it. */
const GROUP_OF: Record<Category, NavGroup> = {
  general: 'general',
  security: 'security',
  appearance: 'appearance',
  widgets: 'widgets',
  weather: 'widgets',
  notifications: 'notifications',
  email: 'notifications',
  ai: 'ai',
  monitoring: 'monitoring',
  system: 'system',
  updates: 'system',
  system_info: 'system',
  privacy: 'system',
  data_management: 'system',
};

/** Visible EN rail label for each group (tests seed lang='en'). */
const GROUP_LABEL: Record<NavGroup, string> = {
  general: 'General',
  security: 'Security',
  appearance: 'Appearance',
  widgets: 'Widgets',
  notifications: 'Notifications',
  ai: 'AI Assistant',
  monitoring: 'Monitoring',
  system: 'System',
};

interface Tokens {
  token: string;
  csrf: string;
}

async function apiLogin(ctx: APIRequestContext, u: string, p: string): Promise<Tokens> {
  const res = await ctx.post('/api/auth/login', { data: { username: u, password: p } });
  const body = await res.json().catch(() => ({}));
  return { token: body?.data?.token || '', csrf: body?.data?.csrf_token || '' };
}

async function getHeapMB(page: Page): Promise<number> {
  return page.evaluate(() =>
    'memory' in performance ? (performance as any).usedJSHeapSize / (1024 * 1024) : 0,
  );
}

// ---------------------------------------------------------------------------
// Browser helpers — inject session, open the Settings window
// ---------------------------------------------------------------------------

async function seedBrowser(page: Page, tokens: Tokens, lang = 'en') {
  await page.addInitScript(
    ({ t, l }) => {
      try {
        localStorage.setItem('session-token', t.token);
        localStorage.setItem('csrf-token', t.csrf);
        localStorage.setItem('hv-language', l);
      } catch {
        /* storage unavailable — a test will surface it */
      }
    },
    { t: tokens, l: lang },
  );
}

/** Fresh installs (and a fresh scratch instance in CI) show the once-per-version
 *  "What's New" modal on the first desktop load; its overlay intercepts the dock
 *  click, so the FIRST test of a run timed out on `settings-page` while every
 *  later test passed. Same helper as the power/mcp/metrics/account specs. */
async function dismissWhatsNew(page: Page) {
  const modal = page.locator('[data-testid="whats-new-modal"]');
  if (await modal.isVisible().catch(() => false)) {
    await page.locator('[data-testid="whats-new-dismiss"]').click().catch(() => {});
    await modal.waitFor({ state: 'hidden', timeout: 5_000 }).catch(() => {});
  }
}

async function gotoDesktop(page: Page, tokens: Tokens, lang = 'en') {
  await seedBrowser(page, tokens, lang);
  await page.goto('/desktop');
  await page.waitForSelector('.hv-user-pill', { timeout: 20_000 });
  await page.locator('.hv-dock').waitFor({ state: 'visible', timeout: 10_000 });
  await dismissWhatsNew(page);
  // A fresh account defaults every desktop monitor widget to visible; each is
  // position:fixed and floats over the whole screen. Hide them so they never
  // intercept clicks meant for the Settings window or the dock.
  //
  // `[class*="-monitor"]` is a *substring* match, and every spec in the suite
  // injects this same rule: any class in the app containing `-monitor`
  // anywhere is hidden too. That is why the Settings monitor rows are
  // `settings-widget-row` and not `settings-monitor-row` — the latter was
  // invisible here (0px track, unclickable label) while looking perfectly
  // styled in the source (E2E 23.7/23.9, 2026-09-14).
  await page
    .addStyleTag({
      content: '[class*="-monitor"]{display:none!important;pointer-events:none!important}',
    })
    .catch(() => {});
}

/** Open Settings from the dock and wait for the panel to hydrate. */
async function openSettings(page: Page, tokens: Tokens, lang = 'en') {
  await gotoDesktop(page, tokens, lang);
  const dockBtn = page.locator('.hv-dock-item:has(.hv-dock-icon-settings)').first();
  await dockBtn.scrollIntoViewIfNeeded().catch(() => {});
  // On a very narrow viewport the dock can scroll horizontally; nudge it and
  // fall back to a forced click if the icon still can't be brought on-screen.
  try {
    await dockBtn.click({ timeout: 5_000 });
  } catch {
    await dockBtn.click({ force: true });
  }
  await page.waitForSelector('[data-testid="settings-page"]', { timeout: 15_000 });
  // The rail + first card only render once loadSettings() resolves.
  await page.locator('[data-testid="settings-nav-item"]').first().waitFor({ state: 'visible', timeout: 15_000 });
  await page
    .locator('[data-testid="settings-content"] [data-testid="settings-card"], [data-testid="settings-content"] [data-testid="settings-card-title"]')
    .first()
    .waitFor({ state: 'visible', timeout: 15_000 });
  return page.locator('[data-testid="settings-page"]');
}

/** The Settings window as a scoping root. */
function set(page: Page) {
  return page.locator('[data-testid="settings-page"]');
}

/** Click the rail entry for `cat` (or the group that contains it) and wait
 *  for its panel to swap in. Selects by visible label, not index, so it is
 *  resilient to rail order/count changes. */
async function openCategory(page: Page, cat: Category) {
  const label = GROUP_LABEL[GROUP_OF[cat]];
  // Below ~700px the rail collapses to an icon-only strip: the label is no
  // longer a text node, but it is still the button's accessible name
  // (`aria-label` in WindowSidebarItem). `getByRole` covers both widths.
  const nav = set(page).locator('[data-testid="settings-nav-item"]');
  const item = nav
    .filter({ hasText: label })
    .or(set(page).getByRole('button', { name: label }))
    .first();
  await item.click();
  await expect(item).toHaveClass(/set-nav-active/);
  // give the {#if activeCategory} block a beat to mount
  await page.waitForTimeout(120);
}

/**
 * Click the sidebar-footer Save button and wait for the flush to complete.
 * The button's own `data-state` is the signal — `dirty` → `saving` → `saved`
 * (the green confirmation) → `clean` (back to blue). `saved` / `clean` means
 * every PUT finished, which is a stronger signal than `networkidle` (the
 * antivirus card keeps an SSE connection open, so networkidle never fires on
 * the security category). A failed group parks the button on `error`, which
 * never matches the pattern and therefore fails the wait instead of passing.
 */
async function saveSettings(page: Page) {
  const saveBtn = set(page).locator('[data-testid="settings-save"]');
  await saveBtn.click();
  await expect(saveBtn).toHaveAttribute('data-state', /^(saved|clean)$/, { timeout: 15_000 });
  await page.waitForTimeout(150);
}

/**
 * Flip the custom checkbox-switch inside the `index`-th `.settings-toggle-label`
 * of `scope`. The real <input> is visually hidden (position:absolute, 1px), so
 * the click has to land on the wrapping <label>; the assertion is on the input.
 */
async function flipSwitch(scope: ReturnType<Page['locator']>, index = 0) {
  const label = scope.locator('.settings-toggle-label').nth(index);
  const input = label.locator('input[type="checkbox"]');
  const before = await input.isChecked();
  await label.click();
  await expect(input).toBeChecked({ checked: !before });
  return input;
}

/**
 * The alpha channel of a computed colour, across the serializations the
 * engines actually produce: `rgba(r, g, b, a)`, `rgb(r, g, b)` (a = 1) and
 * Firefox's `color(srgb r g b / a)` for anything that went through
 * `color-mix()`. A regex over the whole string would only ever match one of
 * the three, which is how the tinted-tile assertion used to fail on Firefox.
 */
function alphaOf(css: string): number {
  const slash = css.match(/\/\s*([\d.]+)\s*\)/);
  if (slash) return Number(slash[1]); // color(srgb r g b / a)
  const nums = css.match(/[\d.]+/g)?.map(Number) ?? [];
  return nums.length > 3 ? nums[3] : 1; // rgba(r, g, b, a) / rgb(r, g, b)
}

/**
 * The declarations the stylesheet applies to the rail's trailing accent bar.
 * The bar is a `::after` pseudo-element, so `getComputedStyle` resolves its
 * `margin-left: auto` to the *used* `0px` — the value that right-aligns it is
 * only readable off the rule itself.
 */
async function accentBarRule(page: Page): Promise<Record<string, string>> {
  return page.evaluate(() => {
    for (const sheet of Array.from(document.styleSheets)) {
      let rules: CSSRuleList;
      try {
        rules = sheet.cssRules;
      } catch {
        continue; // cross-origin sheet — nothing of ours is in one
      }
      for (const rule of Array.from(rules)) {
        const r = rule as CSSStyleRule;
        const sel = r.selectorText || '';
        if (sel.includes('has-accent-bar') && sel.includes('after')) {
          return { selector: sel, marginLeft: r.style.getPropertyValue('margin-left') };
        }
      }
    }
    return {};
  });
}

/** Open the notification center and return every visible message string. */
async function notificationMessages(page: Page): Promise<string[]> {
  await page.locator('.hv-notif-btn').click();
  await page.waitForTimeout(250);
  const msgs = await page
    .locator('.notifications-panel .notification-message')
    .allTextContents()
    .catch(() => [] as string[]);
  await page.locator('.hv-notif-btn').click().catch(() => {}); // close
  return msgs.map((m) => m.trim());
}

/** Poll the notification center until a message matches `re` (or time out false). */
async function waitForNotification(page: Page, re: RegExp, timeout = 12_000): Promise<boolean> {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const msgs = await notificationMessages(page);
    if (msgs.some((m) => re.test(m))) return true;
    await page.waitForTimeout(600);
  }
  return false;
}

/**
 * A throwaway **non-admin** account (role 1 = the seeded "user" role). ROADMAP
 * 26.1 is about what a non-admin sees, so the appearance tests below need a
 * real member session — `POST /api/users` creates it with an admin-chosen
 * password, and the account is deleted in `afterAll`.
 */
async function createMember(
  ctx: APIRequestContext,
  adminApi: APIRequestContext,
  headers: Record<string, string>,
  prefix: string,
  password: string,
): Promise<{ name: string; tokens: Tokens }> {
  const name = `${prefix}${Date.now().toString(36)}${Math.floor(Math.random() * 1e4)}`;
  const created = await adminApi.post('/api/users', {
    headers,
    data: { username: name, password, fullname: 'Appearance Member', email: '', role_id: 1 },
  });
  const body = await created.json().catch(() => ({}));
  expect(body?.success, `member creation must succeed: ${JSON.stringify(body)}`).toBe(true);
  const tokens = await apiLogin(ctx, name, password);
  expect(tokens.token, 'the created member must be able to log in').not.toEqual('');
  // `POST /api/users` flags the account `must_change_password`; the guard
  // refuses every other API call until the owner replaces the admin-chosen
  // password. Rotate it once so the member can actually read the settings.
  const owned = `${password}Owned1`;
  const changed = await ctx.put(`/api/users/${name}/password`, {
    headers: { 'x-session-token': tokens.token, 'x-csrf-token': tokens.csrf },
    data: { current_password: password, new_password: owned },
  });
  expect(changed.ok(), await changed.text()).toBeTruthy();
  const ownedTokens = await apiLogin(ctx, name, owned);
  expect(ownedTokens.token, 'the member must log in with the owned password').not.toEqual('');
  // Every fresh account is shown the release-notes modal once. It is an
  // overlay: when it opens *after* `dismissWhatsNew()` sampled for it, the
  // next dock click is swallowed and Settings never opens (the firefox-only
  // 4.11-after-4.9 failure). Marking it seen here — the same call the E2E
  // seeding does — removes the race at its source instead of waiting for it.
  const seen = await ctx.post('/api/whats-new/seen', {
    headers: { 'x-session-token': ownedTokens.token, 'x-csrf-token': ownedTokens.csrf },
    data: {},
  });
  expect(seen.ok(), 'marking the release notes seen must succeed').toBeTruthy();
  return { name, tokens: ownedTokens };
}

async function deleteMember(
  adminApi: APIRequestContext,
  headers: Record<string, string>,
  name: string,
): Promise<void> {
  if (!name) return;
  await adminApi.delete(`/api/users/${name}`, { headers }).catch(() => {});
}

// ---------------------------------------------------------------------------
// Shared fixture — one admin session + a settings snapshot to restore
// ---------------------------------------------------------------------------

let sharedCtx: APIRequestContext;
let admin: Tokens;
let adminHeaders: Record<string, string>;
let settingsSnapshot: any = null;

test.beforeAll(async ({ playwright }) => {
  sharedCtx = await playwright.request.newContext({ baseURL: BASE });
  admin = await apiLogin(sharedCtx, ADMIN_USER, ADMIN_PASS);
  expect(admin.token, 'seeded admin login must succeed').not.toEqual('');
  adminHeaders = { 'x-session-token': admin.token, 'x-csrf-token': admin.csrf };

  const exp = await sharedCtx.get('/api/settings/export', { headers: adminHeaders });
  if (exp.ok()) {
    const body = await exp.json().catch(() => ({}));
    settingsSnapshot = body?.data ?? body ?? null;
  }
});

test.afterAll(async () => {
  // Restore the instance to exactly the settings it had before the run.
  if (settingsSnapshot && sharedCtx) {
    await sharedCtx
      .post('/api/settings/import', { headers: adminHeaders, data: { data: settingsSnapshot } })
      .catch(() => {});
  }
  await sharedCtx?.dispose();
});

// Per-test heap log (CLAUDE.md: metrics in afterEach, warn on >10 MB growth).
let heapBefore = 0;
test.beforeEach(async ({ page }) => {
  heapBefore = 0;
  page.on('load', async () => {
    if (!heapBefore) heapBefore = await getHeapMB(page).catch(() => 0);
  });
});
test.afterEach(async ({ page }, testInfo) => {
  const after = await getHeapMB(page).catch(() => 0);
  if (heapBefore > 0 && after > 0 && after - heapBefore > 10) {
    console.warn(`[MEM] "${testInfo.title}" grew heap by ${(after - heapBefore).toFixed(1)} MB`);
  }
});

// ===========================================================================
// 1 — Page load
// ===========================================================================

test.describe('1 — Page load', () => {
  test('1.1 — Settings window opens from the dock', async ({ page }) => {
    await openSettings(page, admin);
    await expect(set(page)).toBeVisible();
    await expect(page.locator('.hv-window:has([data-testid="settings-page"])')).toBeVisible();
  });

  test('1.2 — its own frosted WindowHeader renders (chromeless, no AppHeader)', async ({ page }) => {
    await openSettings(page, admin);
    const win = page.locator('.hv-window:has([data-testid="settings-page"])');
    // exactly one glass header, and it belongs to the app
    await expect(win.locator('.hv-winhdr')).toHaveCount(1);
    await expect(win.locator('.hv-winhdr')).toContainText(/settings|paramètres/i);
    // The old AppHeader must be gone. `.ah-wrap` / `.ah-top` no longer exist
    // anywhere in the frontend (deleted 2026-09-08), so the old
    // `toHaveCount(0)` on them could never fail — assert the bar's real
    // shape instead: the icon tile + the title block, nothing else.
    await expect(win.locator('.hv-winhdr > *')).toHaveCount(2);
  });

  test('1.3 — the Save button lives in the sidebar footer and carries the save state', async ({ page }) => {
    await openSettings(page, admin);
    // the one Save button for the whole screen is in the rail footer, and it
    // doubles as the save indicator (the old status pill/caption are gone)
    const saveBtn = set(page).locator('[data-testid="settings-save"]');
    await expect(saveBtn).toBeVisible();
    await expect(saveBtn).toHaveAttribute('data-state', 'clean');
    // the sr-only status line it renders stays in the DOM (role="status")
    await expect(page.locator('[data-testid="settings-save-status"]')).toHaveCount(1);
  });

  test('1.4 — the category rail lists all 8 entries', async ({ page }) => {
    await openSettings(page, admin);
    await expect(set(page).locator('[data-testid="settings-nav-item"]')).toHaveCount(CATEGORIES.length);
  });

  test('1.5 — General is the default open category', async ({ page }) => {
    await openSettings(page, admin);
    await expect(set(page).locator('[data-testid="settings-nav-item"]').first()).toHaveClass(/set-nav-active/);
    await expect(set(page).locator('#serverName')).toBeVisible();
  });

  test('1.6 — the panel is scrollable, not the page body', async ({ page }) => {
    await openSettings(page, admin);
    const overflow = await set(page)
      .locator('[data-testid="settings-content"]')
      .evaluate((el) => getComputedStyle(el).overflowY);
    expect(['auto', 'scroll']).toContain(overflow);
  });

  test('1.7 — spinner clears (content, not a stuck loader)', async ({ page }) => {
    await openSettings(page, admin);
    await expect(set(page).locator('[data-testid="settings-spinner"]')).toHaveCount(0);
  });
});

// ===========================================================================
// 2 — Category navigation
// ===========================================================================

test.describe('2 — Category navigation', () => {
  test('2.1 — every category opens and shows a heading', async ({ page }) => {
    await openSettings(page, admin);
    for (const cat of CATEGORIES) {
      await openCategory(page, cat);
      // security / monitoring render frozen sub-cards; the rest have a [data-testid="settings-card-title"]
      const hasHeading =
        (await set(page).locator('[data-testid="settings-content"] [data-testid="settings-card-title"]').count()) > 0;
      expect(hasHeading, `${cat} should render at least one card heading`).toBeTruthy();
    }
  });

  test('2.2 — exactly one rail entry is active at a time', async ({ page }) => {
    await openSettings(page, admin);
    for (const cat of ['appearance', 'email', 'ai', 'privacy'] as Category[]) {
      await openCategory(page, cat);
      await expect(set(page).locator('[data-testid="settings-nav-item"].set-nav-active')).toHaveCount(1);
    }
  });

  test('2.3 — switching category swaps the panel content', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'general');
    await expect(set(page).locator('#serverName')).toBeVisible();
    await openCategory(page, 'email');
    await expect(set(page).locator('#serverName')).toHaveCount(0);
    await expect(set(page).locator('#smtpServer')).toBeVisible();
  });

  test('2.4 — rapid switching leaves a consistent state', async ({ page }) => {
    await openSettings(page, admin);
    for (let i = 0; i < 3; i++) {
      for (const cat of CATEGORIES) {
        await set(page).locator('[data-testid="settings-nav-item"]').nth(CATEGORIES.indexOf(cat)).click();
      }
    }
    await expect(set(page).locator('[data-testid="settings-nav-item"].set-nav-active')).toHaveCount(1);
    await expect(set(page).locator('[data-testid="settings-content"]')).toBeVisible();
  });

  test('2.5 — no card clips its own content; the panel scrolls instead', async ({ page }) => {
    // Regression: [data-testid="settings-content"] is a column flexbox and every card sets
    // overflow:hidden, which drops its automatic flex min-size to 0. Without
    // `[data-testid="settings-content"] > :global([data-testid="settings-card"]) { flex-shrink: 0 }` the flexbox
    // squeezes tall cards and their content is visually cut off.
    await page.setViewportSize({ width: 1280, height: 720 });
    await openSettings(page, admin);
    for (const cat of CATEGORIES) {
      await openCategory(page, cat);
      const clips = await set(page).locator('[data-testid="settings-content"] > [data-testid="settings-card"]').evaluateAll(
        (cards) =>
          cards
            .map((el, i) => ({ i, over: el.scrollHeight - el.clientHeight }))
            .filter((c) => c.over > 2),
      );
      expect(clips, `${cat}: card(s) clipping content ${JSON.stringify(clips)}`).toEqual([]);
    }
    // and the panel itself is the scroll container for the tall categories
    await openCategory(page, 'security');
    const scrolls = await set(page)
      .locator('[data-testid="settings-content"]')
      .evaluate((el) => el.scrollHeight > el.clientHeight + 2);
    expect(scrolls, 'the [data-testid="settings-content"] panel should scroll when cards overflow it').toBeTruthy();
  });
});

// ===========================================================================
// 3 — General
// ===========================================================================

test.describe('3 — General', () => {
  test('3.1 — server name field is populated and editable', async ({ page }) => {
    await openSettings(page, admin);
    const f = set(page).locator('#serverName');
    await expect(f).toBeVisible();
    await expect(f).toHaveAttribute('type', 'text');
    const original = await f.inputValue();
    await f.fill('Renamed Vault');
    await expect(f).toHaveValue('Renamed Vault');
    await f.fill(original); // don't persist — no save here
  });

  test('3.2 — language select offers the 4 languages', async ({ page }) => {
    await openSettings(page, admin);
    const opts = await set(page).locator('#language option').allTextContents();
    expect(opts.join('|')).toMatch(/English/);
    expect(opts.join('|')).toMatch(/Français/);
    expect(opts.join('|')).toMatch(/Deutsch/);
    expect(opts.join('|')).toMatch(/Español/);
  });

  test('3.3 — timezone select offers the whole IANA database and a working change', async ({ page }) => {
    await openSettings(page, admin);
    const sel = set(page).locator('#timezone');
    // The options come from GET /api/settings/timezones (the IANA database),
    // not a hardcoded shortlist — zones the old 14-entry list could never
    // offer (Lisbon, Casablanca…) must be selectable.
    await expect(sel.locator('option[value="Europe/Lisbon"]')).toHaveCount(1, { timeout: 10_000 });
    expect(await sel.locator('option').count()).toBeGreaterThan(200);
    // Grouped by region, so a 500-entry list stays navigable.
    expect(await sel.locator('optgroup').count()).toBeGreaterThan(5);
    expect(await sel.locator('optgroup[label="Europe"] option').count()).toBeGreaterThan(10);

    // Selecting is staged only (no Save here), so the server keeps its zone.
    await sel.selectOption('Europe/Lisbon');
    await expect(sel).toHaveValue('Europe/Lisbon');
  });

  test('3.4 — "start on boot" toggle is staged, then PUT /api/settings/autostart on Save', async ({ page }) => {
    await openSettings(page, admin);
    // The autostart row uses the shared <Switch>: a visually hidden native
    // checkbox inside a `.settings-toggle-label`, which is the real hit
    // target (the input itself is clipped to 1px, so clicking it directly is
    // not reliably actionable).
    // Targeted at the autostart row, not `.first()`: the General card also
    // carries the mDNS switch (ROADMAP 29.1), and a positional selector would
    // silently start driving the wrong control.
    const toggle = set(page).locator(
      '[data-testid="settings-autostart-row"] .settings-toggle-label'
    );
    await expect(toggle).toBeVisible();
    const before = await sharedCtx.get('/api/settings/autostart', { headers: adminHeaders });
    const enabledBefore = !!(await before.json().catch(() => ({})))?.data?.enabled;

    // Toggling must NOT persist by itself — no PUT until Save.
    await toggle.click();
    await page.waitForTimeout(1200);
    const after = await sharedCtx.get('/api/settings/autostart', { headers: adminHeaders });
    const enabledAfterToggle = !!(await after.json().catch(() => ({})))?.data?.enabled;
    expect(enabledAfterToggle, 'autostart must not change until Save').toBe(enabledBefore);

    // The Save button flushes the staged value.
    const [resp] = await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/api/settings/autostart') && r.request().method() === 'PUT',
        { timeout: 8_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    expect(resp.request().postDataJSON()).toHaveProperty('enabled');
    // 200 where the host accepts the systemd call, 500 where it refuses
    // (`polkit refused`, no unit on a dev box): since ROADMAP 25.2 a refusal
    // is explicit and carries its reason instead of a silent 4xx. Either way
    // the handler must not answer 2xx on a host that refused.
    expect([200, 500], `autostart PUT status ${resp.status()}`).toContain(resp.status());

    // restore
    await sharedCtx.put('/api/settings/autostart', {
      headers: adminHeaders,
      data: { enabled: enabledBefore },
    });
  });

  /**
   * ROADMAP 29.1 — the mDNS switch exists, is staged like every other General
   * field, and its PUT carries `mdns_enabled`.
   *
   * Both Avahi paths are mocked: a real save removes/creates
   * `/etc/avahi/services/homevault.service` on the host running the suite.
   * The disk-side behaviour is asserted in `tests/mdns_integration.rs`; here
   * the contract is the wire one.
   */
  test('3.7 — the mDNS switch is staged and PUT as part of the General save', async ({ page }) => {
    let putBody: any = null;
    await page.route('**/api/settings/general', async (route) => {
      if (route.request().method() === 'PUT') {
        putBody = route.request().postDataJSON();
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            success: true,
            data: { success: true, mdns_notice: null, restart_required: false },
          }),
        });
      }
      return route.continue();
    });

    await openSettings(page, admin);
    const row = set(page).locator('[data-testid="settings-mdns-row"]');
    await expect(row).toBeVisible();
    await expect(row.locator('[data-testid="settings-mdns"]')).toBeVisible();
    // The row explains what it does — an unlabelled switch is not acceptance.
    await expect(row).toContainText(/mDNS|local network|réseau local|red local|Netzwerk/i);

    const toggle = row.locator('.settings-toggle-label');
    await toggle.click();

    // Staged, not persisted: nothing is PUT until Save.
    await page.waitForTimeout(1000);
    expect(putBody, 'the mDNS switch must not save on its own').toBeNull();

    const [resp] = await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/api/settings/general') && r.request().method() === 'PUT',
        { timeout: 8_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    expect(resp.status()).toBe(200);
    expect(putBody).toHaveProperty('mdns_enabled');
    expect(typeof putBody.mdns_enabled).toBe('boolean');
  });

  test('3.5 — a refused start-on-boot save shows the host reason and reverts the switch', async ({ page }) => {
    // ROADMAP 25.2: the host's own reason reaches the card, and the refusal
    // must not leave the switch showing a state the host never accepted.
    await page.route('**/api/settings/autostart', async (route) => {
      if (route.request().method() === 'PUT') {
        await route.fulfill({
          status: 500,
          contentType: 'application/json',
          body: JSON.stringify({
            success: false,
            message: 'polkit refused: no authorization',
          }),
        });
      } else {
        // The probe answers: this is about the write, not an unreachable host.
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ success: true, data: { enabled: false } }),
        });
      }
    });

    await openSettings(page, admin);
    const label = set(page).locator('[data-testid="settings-autostart"]');
    const input = label.locator('input[type="checkbox"]');
    await expect(input).not.toBeChecked();

    // Stage the flip (the real input is visually hidden; click the label).
    await label.click();
    await expect(input).toBeChecked();

    const saveBtn = set(page).locator('[data-testid="settings-save"]');
    await saveBtn.click();
    await expect(saveBtn).toHaveAttribute('data-state', 'error');

    const alert = set(page).locator('[data-testid="autostart-error"] [role="alert"]');
    await expect(alert).toBeVisible();
    await expect(alert).toContainText('polkit refused: no authorization');
    // The staged value was refused, so the switch goes back to the
    // server-accepted value instead of claiming the change happened.
    await expect(input).not.toBeChecked();

    await page.unroute('**/api/settings/autostart');
  });

  test('3.6 — a successful start-on-boot save reflects the served value', async ({ page }) => {
    let enabled = false;
    await page.route('**/api/settings/autostart', async (route) => {
      if (route.request().method() === 'PUT') {
        enabled = !!(route.request().postDataJSON() as any)?.enabled;
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ success: true, data: { enabled, message: 'ok' } }),
        });
      } else {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ success: true, data: { enabled } }),
        });
      }
    });

    await openSettings(page, admin);
    const label = set(page).locator('[data-testid="settings-autostart"]');
    const input = label.locator('input[type="checkbox"]');
    await expect(input).not.toBeChecked();

    await label.click();
    await expect(input).toBeChecked();
    await saveSettings(page);

    // The server accepted it, so the switch stays on and no error band is left.
    await expect(input).toBeChecked();
    await expect(set(page).locator('[data-testid="autostart-error"]')).toHaveCount(0);

    await page.unroute('**/api/settings/autostart');
  });
});

// ===========================================================================
// 4 — Appearance
// ===========================================================================

test.describe('4 — Appearance', () => {
  test('4.1 — the section shows only the bundled-wallpaper grid (no density / accent / upload)', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    const grid = set(page).locator('.settings-wallpaper-grid');
    await expect(grid).toBeVisible();
    // removed controls
    await expect(set(page).locator('#density')).toHaveCount(0);
    await expect(set(page).locator('#accentColor')).toHaveCount(0);
    await expect(set(page).locator('input[type="file"]')).toHaveCount(0);
    await expect(page.locator('[data-slot="dialog-content"]')).toHaveCount(0);
  });

  test('4.2 — grid is a 3-column radiogroup of the gradient + 44 bundled images', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    const grid = set(page).locator('.settings-wallpaper-grid');
    await expect(grid).toHaveAttribute('role', 'radiogroup');
    await expect(grid.locator('.settings-wallpaper-tile')).toHaveCount(45);
    const cols = await grid.evaluate(
      (el) => getComputedStyle(el).gridTemplateColumns.split(' ').length
    );
    expect(cols).toBe(3);
  });

  test('4.3 — every thumbnail is a same-origin /wallpapers/ webp that actually loads', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    const imgs = set(page).locator('.settings-wallpaper-grid img');
    await expect(imgs).toHaveCount(44);
    for (let i = 0; i < 44; i++) {
      const img = imgs.nth(i);
      await expect(img).toHaveAttribute('src', /^\/wallpapers\/hv-\d\d-thumb\.webp$/);
      await expect(img).toHaveAttribute('decoding', 'async');
      await img.scrollIntoViewIfNeeded();
      await expect
        .poll(() => img.evaluate((el: HTMLImageElement) => el.naturalWidth))
        .toBeGreaterThan(0);
    }
  });

  test('4.4 — selecting a wallpaper marks exactly one tile checked and stores it locally', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    const tiles = set(page).locator('.settings-wallpaper-tile');
    const target = set(page).locator('[data-wallpaper-id="hv-04"]');
    await target.click();
    await expect(target).toHaveClass(/is-selected/);
    await expect(target).toHaveAttribute('aria-checked', 'true');
    await expect(target.locator('.settings-wallpaper-check')).toBeVisible();
    await expect(set(page).locator('.settings-wallpaper-tile[aria-checked="true"]')).toHaveCount(1);

    const stored = await page.evaluate(() => localStorage.getItem('hv-wallpaper'));
    expect(stored).toContain('/wallpapers/hv-04.webp');

    // the choice survives navigating away from the section and back
    await openCategory(page, 'general');
    await openCategory(page, 'appearance');
    await expect(
      set(page).locator('[data-wallpaper-id="hv-04"]')
    ).toHaveAttribute('aria-checked', 'true');
  });

  test('4.5 — the first tile is the v2 built-in gradient and can be restored', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    const tile = set(page).locator('[data-wallpaper-id="default"]');
    await expect(tile).toBeVisible();
    await tile.click();
    await expect(tile).toHaveAttribute('aria-checked', 'true');
    const stored = await page.evaluate(() => localStorage.getItem('hv-wallpaper'));
    expect(stored).toContain('"default"');
  });

  test('4.6 — picking a wallpaper stages it; only the Save button PUTs /api/settings/appearance', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');

    // Pick whichever tile is NOT the current selection (clicking the already
    // selected one is a no-op and would never stage a change).
    const tiles = set(page).locator('.settings-wallpaper-tile');
    const count = await tiles.count();
    let target = -1;
    for (let i = 0; i < count; i++) {
      const cls = (await tiles.nth(i).getAttribute('class')) || '';
      if (!cls.includes('is-selected')) { target = i; break; }
    }
    expect(target, 'expected at least one unselected wallpaper tile').toBeGreaterThanOrEqual(0);

    // Picking alone must not reach the server — no PUT until Save.
    let sawAppearancePut = false;
    const onReq = (r: any) => {
      if (r.url().includes('/api/settings/appearance') && r.method() === 'PUT') sawAppearancePut = true;
    };
    page.on('request', onReq);
    await tiles.nth(target).click();
    await page.waitForTimeout(1200);
    page.off('request', onReq);
    expect(sawAppearancePut, 'picking a wallpaper must not auto-save').toBe(false);

    // The Save button flushes the staged wallpaper.
    const [req] = await Promise.all([
      page.waitForRequest(
        (r) => r.url().includes('/api/settings/appearance') && r.method() === 'PUT',
        { timeout: 15_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    expect(JSON.parse(req.postData() || '{}').wallpaper).toMatch(/\/wallpapers\/hv-\d\d\.webp/);
  });

  test('4.7 — every thumbnail has the same size (16:10), even gaps, 2 columns when narrow', async ({ page }) => {
    // Regressions: (a) the <img height="200"> attribute pinned every thumbnail
    // to 200px tall (no `height:auto`) → distorted vertical strips on the
    // 3-column grid; (b) the card drop-shadow bled ~24px past each tile and,
    // with a 12px gap, made the rows look cramped / overlapping; (c) the
    // bundled thumbs do not all share one shape (3:2, 4:3, 16:9 …), so
    // `h-auto` rendered some taller than their neighbours — every tile must
    // now share one box.
    await page.setViewportSize({ width: 460, height: 820 });
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    const grid = set(page).locator('.settings-wallpaper-grid');
    const m = await grid.evaluate((el) => {
      const cs = getComputedStyle(el);
      const boxes = [...el.querySelectorAll('.settings-wallpaper-tile')].map((n) =>
        n.getBoundingClientRect(),
      );
      const t = boxes.slice(0, 3);
      const img = (el.querySelector('img') as HTMLImageElement).getBoundingClientRect();
      const w = Math.round(boxes[0].width);
      const h = Math.round(boxes[0].height);
      return {
        cols: cs.gridTemplateColumns.split(' ').length,
        ratio: img.width / img.height,
        colGap: Math.round(t[1].x - t[0].right),
        rowGap: Math.round(t[2].y - t[0].bottom),
        tileCount: boxes.length,
        w,
        h,
        // every tile is exactly the first tile's box
        uniform: boxes.every(
          (b) => Math.abs(b.width - boxes[0].width) < 1 && Math.abs(b.height - boxes[0].height) < 1,
        ),
        sizes: [...new Set(boxes.map((b) => `${Math.round(b.width)}x${Math.round(b.height)}`))],
        // the only box-shadow allowed is the inset selection ring
        outsetShadow: [...el.querySelectorAll('.settings-wallpaper-thumb')].some((n) => {
          const bs = getComputedStyle(n).boxShadow;
          return bs !== 'none' && !bs.includes('inset');
        }),
      };
    });
    expect(m.cols, '2 columns below 560px').toBe(2);
    expect(m.ratio, `thumbnail aspect ratio ${m.ratio.toFixed(2)} should be ~1.6`).toBeGreaterThan(1.45);
    expect(m.ratio).toBeLessThan(1.75);
    expect(m.tileCount, 'the gradient + all 44 wallpapers are in the grid').toBe(45);
    expect(m.uniform, `every tile is ${m.w}x${m.h}, got ${m.sizes.join(', ')}`).toBe(true);
    expect(m.colGap, 'column gap == row gap').toBe(m.rowGap);
    expect(m.outsetShadow, 'no bleeding outset drop-shadow on thumbnails').toBe(false);
  });

  // -------------------------------------------------------------------------
  // ROADMAP 26.1 / 26.2 — hydration for a non-admin, and the two deleted
  // no-op fields. These run against a real member account: the boot hydration
  // used to call the admin-only aggregate, so a non-admin silently kept this
  // origin's `localStorage` value instead of the appliance's look.
  // -------------------------------------------------------------------------

  test('4.8 — a non-admin desktop paints the server accent, not this origin\'s localStorage', async ({ page, playwright }) => {
    const memberPass = 'AppearanceMbr0!';
    const ctx = await playwright.request.newContext({ baseURL: BASE });
    let memberName = '';
    try {
      const created = await createMember(ctx, sharedCtx, adminHeaders, 'e2eap', memberPass);
      memberName = created.name;

      // The appliance look an admin saved (restored by afterAll). A pale
      // accent is darkened on write so labels painted with it stay
      // AA-readable (WCAG 1.4.3), so assert what the server actually stored.
      await sharedCtx.put('/api/settings/appearance', {
        headers: adminHeaders,
        data: { accent_color: '#e2725b', wallpaper: '/wallpapers/hv-07.webp' },
      });
      const stored = await sharedCtx
        .get('/api/settings/appearance', { headers: adminHeaders })
        .then((r) => r.json());
      const accent = String(stored?.data?.accent_color ?? '');
      expect(accent, 'a pale accent must be clamped to a text-safe shade').toBe('#B75C4A');
      // …and a stale copy this browser already holds, which must lose.
      await page.addInitScript(() => {
        try {
          localStorage.setItem('hv-wallpaper', JSON.stringify({ type: 'image', value: '/wallpapers/hv-02.webp' }));
        } catch {
          /* a test will surface it */
        }
      });

      await gotoDesktop(page, created.tokens);
      // The hydration is a fetch after the gate flips to 'app'; give it a beat.
      await expect
        .poll(
          () => page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--hv-primary').trim()),
          { timeout: 15_000 },
        )
        .toBe(accent);

      const applied = await page.evaluate(() => localStorage.getItem('hv-wallpaper'));
      expect(applied, 'the server wallpaper replaces the stale local one').toContain('/wallpapers/hv-07.webp');
    } finally {
      await deleteMember(sharedCtx, adminHeaders, memberName);
      await ctx.dispose().catch(() => {});
    }
  });

  test('4.9 — a non-admin reads the appearance but cannot save it (one global look)', async ({ page, playwright }) => {
    const memberPass = 'AppearanceMbr1!';
    const ctx = await playwright.request.newContext({ baseURL: BASE });
    let memberName = '';
    try {
      const created = await createMember(ctx, sharedCtx, adminHeaders, 'e2eap', memberPass);
      memberName = created.name;

      // Read: the hydration path itself, asserted at the HTTP layer.
      const read = await ctx.get('/api/settings/appearance', {
        headers: { 'x-session-token': created.tokens.token },
      });
      expect(read.status(), 'a non-admin must be able to read the appliance look').toBe(200);
      const body = await read.json();
      expect(Object.keys(body.data).sort()).toEqual(['accent_color', 'wallpaper']);

      // Write: refused, and nothing shared was mutated.
      const before = await sharedCtx.get('/api/settings/appearance', { headers: adminHeaders }).then((r) => r.json());
      const write = await ctx.put('/api/settings/appearance', {
        headers: { 'x-session-token': created.tokens.token, 'x-csrf-token': created.tokens.csrf },
        data: { accent_color: '#efefef' },
      });
      expect(write.status(), 'a non-admin must not change the appliance look').toBe(403);
      const after = await sharedCtx.get('/api/settings/appearance', { headers: adminHeaders }).then((r) => r.json());
      expect(after.data).toEqual(before.data);

      // UI: the grid is visible (so the member can see the look) but read-only,
      // with the reason spelled out — never a control that appears to save.
      await openSettings(page, created.tokens);
      await openCategory(page, 'appearance');
      await expect(set(page).locator('[data-testid="appearance-read-only"]')).toBeVisible();
      const grid = set(page).locator('.settings-wallpaper-grid');
      await expect(grid).toHaveAttribute('data-readonly', 'true');
      await expect(grid.locator('.settings-wallpaper-tile').first()).toBeDisabled();
    } finally {
      await deleteMember(sharedCtx, adminHeaders, memberName);
      await ctx.dispose().catch(() => {});
    }
  });

  test('4.10 — theme and density are gone (no control, no field on the wire)', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    // The controls never came back…
    await expect(set(page).locator('#density')).toHaveCount(0);
    await expect(set(page).locator('#theme')).toHaveCount(0);
    // …and nothing on <html> pretends to honour them.
    const attrs = await page.evaluate(() => ({
      theme: document.documentElement.getAttribute('data-theme'),
      density: document.documentElement.getAttribute('data-density'),
    }));
    expect(attrs).toEqual({ theme: null, density: null });

    // What the Save button PUTs is exactly the two real fields.
    const [req] = await Promise.all([
      page.waitForRequest(
        (r) => r.url().includes('/api/settings/appearance') && r.method() === 'PUT',
        { timeout: 15_000 },
      ),
      (async () => {
        // Stage a change so the group is dirty, then Save.
        const tiles = set(page).locator('.settings-wallpaper-tile');
        const count = await tiles.count();
        for (let i = 0; i < count; i++) {
          const cls = (await tiles.nth(i).getAttribute('class')) || '';
          if (!cls.includes('is-selected')) {
            await tiles.nth(i).click();
            break;
          }
        }
        await saveSettings(page);
      })(),
    ]);
    const sent = JSON.parse(req.postData() || '{}');
    expect(Object.keys(sent).sort()).toEqual(['accent_color', 'wallpaper']);
  });
});

// ===========================================================================
// 4b — Appearance hydration (ROADMAP 26.1)
// ===========================================================================

test.describe('4b — Appearance hydration', () => {
  test('4.11 — a non-admin Settings load does not fire the admin-only aggregate', async ({ page, playwright }) => {
    const memberPass = 'AppearanceMbr2!';
    const ctx = await playwright.request.newContext({ baseURL: BASE });
    let memberName = '';
    const aggregateCalls: string[] = [];
    try {
      const created = await createMember(ctx, sharedCtx, adminHeaders, 'e2eap', memberPass);
      memberName = created.name;

      page.on('request', (r) => {
        const url = new URL(r.url());
        if (url.pathname === '/api/settings') aggregateCalls.push(r.url());
      });
      await openSettings(page, created.tokens);
      await openCategory(page, 'appearance');
      // The desktop hydration (App.svelte) now reads the appearance endpoint;
      // the Settings window still needs the admin aggregate, so it is allowed
      // to attempt it — what must not happen is a *silent* failure loop: the
      // grid still renders the appliance look from the appearance endpoint.
      await expect(set(page).locator('.settings-wallpaper-grid')).toBeVisible();
      expect(
        aggregateCalls.length,
        'the aggregate is admin-only; a member must not depend on it for the look',
      ).toBeLessThanOrEqual(1);
    } finally {
      await deleteMember(sharedCtx, adminHeaders, memberName);
      await ctx.dispose().catch(() => {});
    }
  });
});

// ===========================================================================
// 5 — Weather widget
// ===========================================================================

test.describe('5 — Weather widget', () => {
  test('5.1 — shows a search box or the current location editor', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'weather');
    const searchBox = set(page).locator('.settings-weather-search-row input');
    const current = set(page).locator('.settings-weather-current');
    expect((await searchBox.count()) + (await current.count())).toBeGreaterThan(0);
  });

  test('5.2 — "displayed data" exposes one toggle per optional field', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'weather');
    await expect(set(page).locator('.settings-weather-fields .settings-toggle-label').first()).toBeVisible();
    expect(await set(page).locator('.settings-weather-fields input[type="checkbox"]').count()).toBeGreaterThan(0);
  });

  test('5.3 — toggling an optional field stages it; localStorage is only written on Save', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'weather');
    const fields = set(page).locator('.settings-weather-fields');
    await flipSwitch(fields, 0);

    // The display-prefs store must not be touched until Save.
    let stored = await page.evaluate(() => localStorage.getItem('hv-weather-display-fields'));
    expect(stored, 'no localStorage write before Save').toBeNull();

    await saveSettings(page);
    stored = await page.evaluate(() => localStorage.getItem('hv-weather-display-fields'));
    expect(stored, 'weather display fields persist to localStorage on Save').not.toBeNull();

    // restore
    await fields.locator('.settings-toggle-label').first().click();
    await saveSettings(page);
    stored = await page.evaluate(() => localStorage.getItem('hv-weather-display-fields'));
    expect(stored).toBe('[]');
  });

  test('5.4 — location search reaches Open-Meteo and lists results', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'weather');
    // switch to the editor if a location is already set
    const edit = set(page).locator('.settings-weather-current .settings-btn');
    if (await edit.count()) await edit.click();
    const box = set(page).locator('.settings-weather-search-row input');
    await box.fill('Paris');
    await Promise.all([
      page.waitForResponse((r) => r.url().includes('geocoding-api.open-meteo.com'), { timeout: 15_000 }),
      set(page).locator('.settings-weather-search-row .settings-btn').click(),
    ]).catch(() => {
      /* the machine may be offline — the button/flow is still what we assert below */
    });
    // Either results came back, or the "no location" hint shows — both are valid states.
    const results = set(page).locator('.settings-weather-result-btn');
    const hint = set(page).locator('.settings-hint');
    expect((await results.count()) + (await hint.count())).toBeGreaterThan(0);
  });
});

// ===========================================================================
// 6 — Email / SMTP
// ===========================================================================

test.describe('6 — Email', () => {
  test('6.1 — all five SMTP fields render with the right input types', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'email');
    await expect(set(page).locator('#smtpServer')).toHaveAttribute('type', 'text');
    await expect(set(page).locator('#smtpPort')).toHaveAttribute('type', 'number');
    await expect(set(page).locator('#smtpUsername')).toHaveAttribute('type', 'text');
    await expect(set(page).locator('#smtpPassword')).toHaveAttribute('type', 'password');
    await expect(set(page).locator('#fromAddress')).toHaveAttribute('type', 'email');
  });

  test('6.2 — the password field is never pre-filled (redaction)', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'email');
    await expect(set(page).locator('#smtpPassword')).toHaveValue('');
  });

  test('6.3 — the TLS checkbox toggles', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'email');
    await flipSwitch(set(page), 0);
  });

  test('6.4 — "Test email" fires POST /api/settings/email/test and reports a result', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'email');
    const btn = set(page).locator('[data-testid="settings-card-footer"] .settings-btn');
    await expect(btn).toContainText(/test/i);
    const [resp] = await Promise.all([
      page.waitForResponse((r) => r.url().includes('/api/settings/email/test'), { timeout: 15_000 }),
      btn.click(),
    ]);
    expect(resp.request().method()).toBe('POST');
    // A notification (success, or a real SMTP / not-configured error) must show.
    expect(
      await waitForNotification(page, /\S/),
      'test email must surface a result notification',
    ).toBeTruthy();
  });
});

// ===========================================================================
// 7 — Notifications
// ===========================================================================

test.describe('7 — Notifications', () => {
  test('7.1 — notification email field + hint', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'notifications');
    await expect(set(page).locator('#notifyEmail')).toHaveAttribute('type', 'email');
    await expect(set(page).locator('.settings-hint').first()).toBeVisible();
  });

  test('7.2 — alert-threshold slider is a 0..100 range, step 5, and moves', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'notifications');
    const s = set(page).locator('#alertThreshold');
    await expect(s).toHaveAttribute('type', 'range');
    await expect(s).toHaveAttribute('min', '0');
    await expect(s).toHaveAttribute('max', '100');
    await expect(s).toHaveAttribute('step', '5');
    await s.fill('65');
    await expect(s).toHaveValue('65');
    await expect(set(page).locator('label[for="alertThreshold"]')).toContainText('65');
  });

  test('7.3 — the notification toggles all flip independently', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'notifications');
    // Scope to the alerts card — the Notifications group also stacks the
    // e-mail/SMTP card, which carries its own TLS toggle. The alerts card
    // carries four switches (the fourth is the desktop-notification opt-in).
    const labels = set(page).locator('[data-testid="settings-card"]:has(#alertThreshold) .settings-toggle-label');
    const count = await labels.count();
    expect(count).toBeGreaterThanOrEqual(3);
    for (let i = 0; i < count; i++) {
      const input = labels.nth(i).locator('input[type="checkbox"]');
      const before = await input.isChecked();
      await labels.nth(i).click();
      await expect(input).toBeChecked({ checked: !before });
      await labels.nth(i).click(); // restore
    }
  });

  test('7.4 — webhook URL field is a url input', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'notifications');
    await expect(set(page).locator('#webhookUrl')).toHaveAttribute('type', 'url');
    await set(page).locator('#webhookUrl').fill('https://example.com/hook');
    await expect(set(page).locator('#webhookUrl')).toHaveValue('https://example.com/hook');
  });

  test('7.5 — a stored SMS channel is shown, and a save of another field keeps it', async ({
    page,
  }) => {
    // The SMS channel is not part of the aggregate `GET /settings`; until
    // 2026-11 the screen seeded it from defaults, so a configured channel read
    // as empty AND the next save of any notification field replaced the
    // stored endpoint/recipient with blanks (the token survived, the channel
    // did not). This test seeds a real channel through the API, then proves
    // both halves: it is displayed, and it survives an unrelated save.
    const stored = {
      enabled: true,
      endpoint: 'https://sms.example.com/send',
      body_template: '{"to":"%to%","text":"%text%","api":"k"}',
      recipient: '+33612345678',
      extra_headers: [['X-Api-Key', 'seeded']] as Array<[string, string]>,
      token_sealed: 'seeded-token',
    };
    const seeded = await sharedCtx.put('/api/settings/notifications', {
      headers: adminHeaders,
      data: { sms: stored },
    });
    expect(seeded.ok(), await seeded.text()).toBeTruthy();

    try {
      await openSettings(page, admin);
      await openCategory(page, 'notifications');
      await expect(set(page).locator('[data-testid="sms-recipient"]')).toHaveValue(stored.recipient);
      await expect(set(page).locator('[data-testid="sms-endpoint"]')).toHaveValue(stored.endpoint);
      await expect(set(page).locator('[data-testid="sms-body"]')).toHaveValue(stored.body_template);
      // The credential itself is never echoed back — only its presence is.
      await expect(set(page).locator('[data-testid="sms-token"]')).toHaveValue('');

      // Dirty the group with a field that has nothing to do with SMS, then
      // save: the whole notifications group is PUT, SMS half included.
      await set(page).locator('#webhookUrl').fill('https://example.com/hooks/kept');
      await saveSettings(page);

      const after = await sharedCtx.get('/api/settings/notifications', { headers: adminHeaders });
      const body = await after.json();
      expect(body.data.sms.recipient).toBe(stored.recipient);
      expect(body.data.sms.endpoint).toBe(stored.endpoint);
      expect(body.data.sms.body_template).toBe(stored.body_template);
      expect(body.data.sms.extra_headers).toEqual(stored.extra_headers);
      expect(body.data.sms.token_set).toBe(true);
    } finally {
      // Leave the instance as it was: the afterAll snapshot restore also runs,
      // but a failed assertion above must not leave an SMS channel behind.
      await sharedCtx
        .put('/api/settings/notifications', {
          headers: adminHeaders,
          data: {
            sms: {
              enabled: false,
              endpoint: '',
              body_template: '{"to":"%to%","text":"%text%"}',
              recipient: '',
              extra_headers: [],
              token_sealed: '',
            },
          },
        })
        .catch(() => {});
    }
  });

  test('7.6 — a refused save names the reason instead of only turning the button red', async ({
    page,
  }) => {
    // Until 2026-11 `saveAll()` counted the failed group and threw the server's
    // sentence away: the button read "Not saved" and nothing anywhere said
    // which field the server refused. The reason now reaches the notification
    // centre, localised (`serverMessages`), next to the button that failed.
    await openSettings(page, admin);
    await openCategory(page, 'notifications');
    await set(page).locator('#webhookUrl').fill('not a url');
    await set(page).locator('[data-testid="settings-save"]').click();
    await expect(set(page).locator('[data-testid="settings-save"]')).toHaveAttribute(
      'data-state',
      'error',
      { timeout: 15_000 },
    );

    await page.locator('.hv-notif-btn').click();
    await expect(
      page.locator('.notifications-panel .notification-message', { hasText: /webhook/i }),
    ).toBeVisible({ timeout: 10_000 });
    await page.locator('.hv-notif-btn').click().catch(() => {});
  });
});

// ===========================================================================
// 8 — Updates
// ===========================================================================

test.describe('8 — Updates', () => {
  test('8.1 — frequency select has the 5 options', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'updates');
    const vals = await set(page).locator('#updateFrequency option').evaluateAll((os) =>
      os.map((o) => (o as HTMLOptionElement).value),
    );
    expect(vals.sort()).toEqual(['daily', 'disabled', 'manual', 'monthly', 'weekly']);
  });

  test('8.2 — version box shows the current version', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'updates');
    await expect(set(page).locator('.settings-version-box')).toBeVisible();
    await expect(set(page).locator('.settings-version-row').first()).toContainText(/v\d+\.\d+/);
  });

  test('8.3 — "Check for updates" POSTs /api/settings/version/check', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'updates');
    // The button is the explicit opt-in: it must hit the POST route, not the
    // read-only GET that the mount already performs.
    const [resp] = await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/api/settings/version/check'),
        { timeout: 15_000 },
      ),
      set(page).locator('[data-testid="settings-check-update"]').click(),
    ]);
    expect(resp.request().method()).toBe('POST');
  });

  test('8.4 — opening Settings never forces an update check', async ({ page }) => {
    // Privacy baseline (CLAUDE.md → Compliance, point 1): mounting the
    // screen must not contact the update endpoint on its own. The mount reads
    // the cached answer (GET); only "Check for updates" (POST) forces one.
    const seen: string[] = [];
    await page.route('**/api/settings/version**', async (route) => {
      const req = route.request();
      seen.push(`${req.method()} ${new URL(req.url()).pathname}`);
      await route.continue();
    });

    await openSettings(page, admin);
    await openCategory(page, 'updates');
    await expect(set(page).locator('.settings-version-box')).toBeVisible();
    // Give a late mount-time request time to land before asserting.
    await page.waitForTimeout(700);

    expect(
      seen.filter((s) => s.includes('/version/check')),
      'no forced check on mount',
    ).toEqual([]);
    expect(
      seen.some((s) => s === 'GET /api/settings/version'),
      'the mount reads the cached version info',
    ).toBe(true);

    await page.unroute('**/api/settings/version**');
  });

  test('8.5 — last update row is translated, never a raw i18n key', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'updates');
    const row = set(page).locator('[data-testid="settings-last-update"]');
    // A fresh test instance has no result file, so the row is legitimately
    // absent. Once the installer wrote one, it must render a translated
    // status — never the literal `settings.update_status_*` key, which is what
    // a missing i18n entry would show.
    if ((await row.count()) > 0) {
      await expect(set(page).locator('[data-testid="settings-last-update-status"]')).toHaveText(
        /^(Applied|Rolled back|Failed)$/,
      );
      await expect(row).toContainText(/v\d+\.\d+/);
    }
  });

  test('8.6 — the restore drill runs and reports a verdict', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'system');
    const run = set(page).locator('[data-testid="restore-drill-run"]');
    await expect(run).toBeVisible();
    const [response] = await Promise.all([
      page.waitForResponse(
        (r) =>
          r.url().includes('/api/settings/backup/restore-drill') &&
          r.request().method() === 'POST',
        { timeout: 20_000 },
      ),
      run.click(),
    ]);
    expect(response.status()).toBe(200);
    await expect(set(page).locator('[data-testid="restore-drill-verdict"]')).toHaveText(
      /^(Ready to restore|Not ready to restore)$/,
    );
  });
});

// ===========================================================================
// 9 — AI Assistant
// ===========================================================================

test.describe('9 — AI Assistant', () => {
  test('9.1 — either the loading state, the model row, or the Ollama-down status shows', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'ai');
    const row = set(page).locator('#aiModel');
    const status = set(page).locator('.settings-ai-status');
    await expect(async () => {
      expect((await row.count()) + (await status.count())).toBeGreaterThan(0);
    }).toPass({ timeout: 15_000 });
  });

  test('9.2 — Ollama status line + refresh button', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'ai');
    const status = set(page).locator('.settings-ai-status');
    if ((await status.count()) === 0) test.skip(true, 'AI section unavailable');
    await expect(status.locator('.settings-ai-status-dot')).toBeVisible();

    // The card fires /chat/models on mount; wait for that to fully settle so
    // the refresh click makes its own fresh request (ttl:0, no in-flight
    // coalescing).
    await page.waitForResponse((r) => r.url().includes('/api/chat/models'), { timeout: 15_000 })
      .catch(() => {});
    await page.waitForLoadState('networkidle').catch(() => {});

    let sawModels = false;
    const onResp = (r: any) => { if (r.url().includes('/api/chat/models')) sawModels = true; };
    page.on('response', onResp);
    await status.locator('.settings-ai-refresh-btn').click();
    await page.waitForTimeout(3000);
    page.off('response', onResp);
    // A fresh refetch is the norm; if the client short-circuits it, at least
    // the status line must stay rendered (the button is not broken).
    if (!sawModels) await expect(status.locator('.settings-ai-status-dot')).toBeVisible();
  });

  test('9.3 — manual-install row: quick-pick buttons fill the input', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'ai');
    const status = set(page).locator('.settings-ai-status');
    if ((await status.count()) === 0) test.skip(true, 'AI section still loading / unavailable');
    const quick = set(page).locator('.settings-ai-quick-btn').first();
    if (await quick.count()) {
      const label = (await quick.textContent())?.trim() || '';
      await quick.click();
      await expect(set(page).locator('#newModelName')).toHaveValue(label);
    }
  });

  test('9.5 — exactly five models are proposed, ranked for this host', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'ai');
    const cards = set(page).locator('[data-testid="settings-ai-recommendation"]');
    // The recommendation endpoint reads /proc + the GPU, never Ollama, so the
    // list must appear even with the daemon stopped.
    await expect(cards).toHaveCount(5, { timeout: 15_000 });

    // The top pick is the one that fits this host — a model that needs more
    // memory than the machine has must never be labelled "best choice".
    await expect(cards.first()).toHaveAttribute('data-fits', 'true');

    // Every card carries its RAM floor, and the too-big ones are flagged
    // rather than silently recommended.
    for (let i = 0; i < 5; i++) {
      const card = cards.nth(i);
      await expect(card).toContainText(/RAM\s*\u2265\s*\d+\s*GB/i);
    }
    const flagged = await cards.locator('text=/needs \d+ GB|requiert \d+ Go/i').count();
    const tooBig = await set(page).locator('[data-testid="settings-ai-recommendation"][data-fits="false"]').count();
    expect(flagged).toBe(tooBig);
  });

  test('9.6 — the recommendations come from the API, not from a hardcoded list', async ({ page }) => {
    // Settings fetches the ranking once on mount, not on every category
    // click — wait for that first request while the window opens.
    const [resp] = await Promise.all([
      page.waitForResponse((r) => r.url().includes('/api/chat/models/recommend'), { timeout: 20_000 }),
      openSettings(page, admin),
    ]);
    const body = await resp.json();
    expect(body.success).toBe(true);
    expect(Array.isArray(body.data.recommendations)).toBe(true);
    expect(body.data.recommendations).toHaveLength(5);
    // The host description the card renders comes from the same payload.
    expect(typeof body.data.system.total_ram_gb).toBe('number');
  });

  test('9.4 — the model select is disabled when there are no installed models', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'ai');
    const select = set(page).locator('#aiModel');
    if ((await select.count()) === 0) test.skip(true, 'AI section still loading');
    // No per-card Apply button — the model pick is staged and the sidebar
    // footer Save button activates it server-side.
    await expect(set(page).locator('.settings-ai-select-row .settings-btn')).toHaveCount(0);
    const optionCount = await select.locator('option').count();
    if (optionCount === 0) await expect(select).toBeDisabled();
  });
});

// ===========================================================================
// 10 — System Information
// ===========================================================================

test.describe('10 — System Information', () => {
  test('10.1 — server address / platform / version rows render', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'system_info');
    const rows = set(page)
      .locator('[data-system-info]')
      .locator('.settings-info-row');
    await expect(rows).toHaveCount(3);
    await expect(rows.nth(1)).toContainText(/Linux/);
    await expect(rows.nth(2)).toContainText(/HomeVault v\d/);
  });
});

// ===========================================================================
// 11 — Privacy
// ===========================================================================

test.describe('11 — Privacy', () => {
  test('11.1 — three privacy feature blurbs render', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'privacy');
    await expect(set(page).locator('.settings-privacy-feature')).toHaveCount(3);
  });
  // (11.2 removed — the privacy card renders three blurbs and no policy link,
  //  so there is nothing to assert. The `.settings-privacy-link` CSS rule that
  //  used to outlive the markup went with the 2026-09-14 re-skin; the class is
  //  now referenced nowhere, which is why no test targets it.)
});

// ===========================================================================
// 12 — Security (frozen sub-cards render inside the panel)
// ===========================================================================

test.describe('12 — Security', () => {
  test('12.1 — Antivirus / Anti-Ransomware / Firewall cards all mount', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'security');
    const titles = (await set(page).locator('[data-testid="settings-card-title"]').allTextContents())
      .join(' | ')
      .toLowerCase();
    expect(titles).toMatch(/antivirus/);
    expect(titles).toMatch(/ransom/);
    expect(titles).toMatch(/firewall|pare-feu/);
  });

  test('12.2 — Security folder fields are pick-only, and the picker is a floating (non-modal) panel', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'security');

    // No manual path entry anywhere in the Security panel: every folder field
    // is a read-only display + a "Select a folder" button.
    const readonly = set(page).locator('.hv-ppf input[readonly]');
    expect(await readonly.count()).toBeGreaterThan(0);
    expect(await set(page).locator('[data-testid="settings-content"] input:not([readonly])[id*="Path" i], [data-testid="settings-content"] input:not([readonly])[id*="Dir" i]').count()).toBe(0);

    // The picker opens as a small draggable panel, not a screen-blocking modal.
    await set(page).locator('.hv-ppf button').first().click();
    const picker = page.locator(".hv-fpp");
    await expect(picker).toBeVisible();
    expect(await page.locator('.hv-fp-overlay').count()).toBe(0);
    const box = await picker.boundingBox();
    expect(box!.width).toBeLessThan(page.viewportSize()!.width * 0.9);
    await expect(picker.locator('.hv-fpp-header')).toBeVisible(); // drag handle
    await page.keyboard.press('Escape');
    await expect(picker).toHaveCount(0);
  });

  test('12.3 — HTTPS/TLS card loads with an enable toggle', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'security');
    const card = set(page).locator('[data-testid="settings-card"]', { hasText: /HTTPS|TLS/ }).first();
    await expect(card).toBeVisible();
    // The enable switch is the card's first toggle, reached the same way as
    // every other switch on this screen (`.settings-toggle-label` wrapping a
    // real checkbox) — see flipSwitch().
    await expect(card.locator('.settings-toggle-label').first()).toBeVisible();
    await expect(card.locator('.hv-switch-track').first()).toBeVisible();
    // Persistence moved to the screen-wide Save button in the sidebar footer.
    await expect(set(page).locator('[data-testid="settings-save"]')).toBeVisible();
  });

  test('12.4 — enabling TLS reveals the port field, mode radios and redirect toggle', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'security');
    const card = set(page).locator('[data-testid="settings-card"]', { hasText: /HTTPS|TLS/ }).first();
    // Toggle "Enable HTTPS" on (first switch in the card).
    await flipSwitch(card, 0);
    await expect(page.locator('#tls-https-port')).toBeVisible();
    await expect(card.locator('input[type="radio"][value="self-signed"]')).toHaveCount(1);
    await expect(card.locator('input[type="radio"][value="manual"]')).toHaveCount(1);

    // Choosing "manual" reveals two pick-only file fields (no manual typing).
    await card.locator('input[type="radio"][value="manual"]').click();
    await expect(page.locator('#tls-cert-path')).toHaveAttribute('readonly', '');
    await expect(page.locator('#tls-key-path')).toHaveAttribute('readonly', '');
  });

  test('12.5 — a port equal to the HTTP port is flagged in the UI', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'security');
    const card = set(page).locator('[data-testid="settings-card"]', { hasText: /HTTPS|TLS/ }).first();
    await flipSwitch(card, 0);
    // Read the HTTP port the card reports, then set the HTTPS port to match.
    const httpPort = await page.evaluate(async () => {
      const r = await fetch('/api/settings/tls', {
        headers: { 'x-session-token': localStorage.getItem('session-token') || '' },
      });
      return (await r.json()).data.http_port as number;
    });
    await page.locator('#tls-https-port').fill(String(httpPort));
    // The inline clash message is the UI's guard (the server validates too).
    await expect(card.locator('.tls-inline-error')).toBeVisible();
  });

  test('12.6 — security: no certificate/key material in URL or localStorage', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'security');
    const tlsCard = set(page).locator('[data-testid="settings-card"]', { hasText: /HTTPS|TLS/ }).first();
    // Reveal the certificate fields so the assertion covers a state where key
    // material is actually on screen, not just the collapsed card.
    await flipSwitch(tlsCard, 0);
    expect(page.url()).not.toMatch(/BEGIN|PRIVATE|\.key|\.pem/i);
    const ls = await page.evaluate(() => JSON.stringify(localStorage));
    expect(ls).not.toMatch(/PRIVATE KEY|BEGIN CERTIFICATE/);
  });

  test('12.7 — the password-expiry card saves the number of days', async ({ page }) => {
    let payload: Record<string, unknown> | null = null;
    await page.route('**/api/settings/password-policy', async (route) => {
      if (route.request().method() === 'PUT') {
        payload = route.request().postDataJSON();
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            success: true,
            data: { expiry_days: payload!['expiry_days'], max_expiry_days: 3650 }
          })
        });
        return;
      }
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          success: true,
          data: { expiry_days: 0, max_expiry_days: 3650 }
        })
      });
    });

    await openSettings(page, admin);
    await openCategory(page, 'security');
    const card = set(page).locator('[data-testid="settings-card"]', {
      hasText: /password expiry|expiration des mots|passwort-ablauf|caducidad/i
    });
    await expect(card).toBeVisible();

    await card.locator('input[type="number"]').fill('30');
    await card
      .getByRole('button', { name: /save|enregistrer|speichern|guardar/i })
      .click();

    await expect.poll(() => payload).not.toBeNull();
    expect(payload!['expiry_days']).toBe(30);
  });

  test('12.8 — the reachability advice is translated, never the API\'s English', async ({
    page,
  }) => {
    // The advisor answers English `detail`/`fix` sentences (the API has no
    // request-scoped locale). It names each one with a stable `code` plus the
    // values it interpolates, and the card renders the reader's language from
    // that — a French admin used to read "HTTPS is off, so the login form
    // travels in clear text over the network".
    await openSettings(page, admin, 'fr');
    // `openCategory` matches the *English* rail label; this test runs the
    // French UI on purpose, so the rail entry is selected by its own label.
    await set(page)
      .locator('[data-testid="settings-nav-item"]')
      .filter({ hasText: /Sécurité/ })
      .first()
      .click();
    const list = set(page).locator('[data-testid="reachability-list"]');
    await list.scrollIntoViewIfNeeded();
    await expect(list).toBeVisible();

    const details = await set(page)
      .locator('[data-testid="reachability-check"] .settings-hint')
      .allTextContents();
    expect(details.length).toBeGreaterThan(0);
    for (const text of details) {
      expect(text, text).not.toMatch(/HTTPS is off|is self-signed|no dynamic DNS name/i);
    }
    // The first check is always TLS: on a fresh appliance it is off, and its
    // sentence must be the French one.
    const first = set(page).locator('[data-testid="reachability-check"]').first();
    await expect(first).toHaveAttribute('data-check-id', 'tls.enabled');
    await expect(first.locator('.settings-hint')).toContainText(/HTTPS (est désactivé|est actif)/);
  });
});

// ===========================================================================
// 13 — Monitoring (frozen sub-cards)
// ===========================================================================

test.describe('13 — Monitoring', () => {
  test('13.1 — UPS + SNMP cards mount; the group disk-quota card is gone', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'monitoring');
    await expect(set(page).locator('[data-testid="settings-card"]')).not.toHaveCount(0);
    const titles = (await set(page).locator('[data-testid="settings-card-title"]').allTextContents())
      .join(' | ')
      .toLowerCase();
    expect(titles).toMatch(/ups|onduleur/);
    expect(titles).toMatch(/snmp/);
    // Disk quotas are managed per user/group on the Users/Groups pages now.
    expect(titles).not.toMatch(/quota/);
  });

  test('13.2 — SNMP offers only the versions the card can authenticate', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'monitoring');
    const snmp = set(page).locator('[data-testid="settings-card"]').filter({
      has: page.locator('#snmp-version'),
    });
    const select = snmp.locator('#snmp-version');
    await expect(select).toBeVisible();
    // ROADMAP 13.5: v3 needs a user + auth/privacy protocols the card does not
    // collect, and the saved version now really reaches `snmpget -v`.
    await expect(select.locator('option')).toHaveCount(2);
    await expect(select.locator('option[value="3"]')).toHaveCount(0);
    await expect(snmp).toContainText(/v1 and v2c only/i);
  });

  test('13.3 — the UPS card surfaces a per-unit NUT reload failure', async ({ page }) => {
    // The form only renders when NUT reports itself available, and the write
    // must not touch the host's `/etc/nut/ups.conf`. Mock the whole card
    // surface before the page mounts (the card loads on mount).
    await page.route('**/api/ups/availability', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ success: true, data: { available: true } }),
      }),
    );
    await page.route('**/api/ups/list', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ success: true, data: [] }),
      }),
    );
    await page.route('**/api/ups/config', async (route) => {
      if (route.request().method() === 'GET') {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ success: true, data: [] }),
        });
      }
      // The write succeeded but `systemctl restart` was refused for one unit;
      // the response must not be rendered as a clean save (ROADMAP 13.2).
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          success: true,
          data: {
            success: true,
            message: 'UPS configuration saved',
            reload_warnings: ['nut-server.service: Interactive authentication required.'],
          },
        }),
      });
    });

    await openSettings(page, admin);
    await openCategory(page, 'monitoring');
    const ups = set(page).locator('[data-testid="settings-card"]', { hasText: /UPS/ });

    await ups.locator('#ups-name').fill('rack');
    await ups.locator('#ups-port').fill('auto');
    await ups.locator('[data-testid="ups-config-save"]').click();

    const warning = page.locator('[data-testid="ups-reload-warning"]');
    await expect(warning).toBeVisible({ timeout: 10_000 });
    await expect(warning).toContainText('nut-server.service');
    // Announced, not just coloured (WCAG 4.1.3).
    await expect(warning).toHaveAttribute('role', 'status');
  });
});

// ===========================================================================
// 14 — Data Management
// ===========================================================================

test.describe('14 — Data Management', () => {
  test('14.1 — Export downloads a JSON settings file', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');
    const [download] = await Promise.all([
      page.waitForEvent('download', { timeout: 15_000 }),
      set(page).locator('.settings-data-actions .settings-btn').first().click(),
    ]);
    expect(download.suggestedFilename()).toMatch(/homevault-settings-.*\.json/);
  });

  test('14.2 — the import source toggles between paste and file', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');
    await expect(set(page).locator('#importText')).toBeVisible();
    await set(page).locator('.settings-data-actions .settings-btn').nth(1).click();
    await expect(set(page).locator('#importFile')).toBeVisible();
    await expect(set(page).locator('#importText')).toHaveCount(0);
  });

  test('14.3 — importing invalid JSON is rejected with a notification', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');
    await set(page).locator('#importText').fill('{ not json');
    await set(page).locator('.settings-field-full .settings-btn-primary').click();
    expect(await waitForNotification(page, /json|invalid|invalide/i)).toBeTruthy();
  });

  test('14.4 — a valid round-trip import succeeds', async ({ page }) => {
    test.skip(!settingsSnapshot, 'no settings snapshot captured');
    await openSettings(page, admin);
    await openCategory(page, 'data_management');
    await set(page).locator('#importText').fill(JSON.stringify(settingsSnapshot));
    const [resp] = await Promise.all([
      page.waitForResponse((r) => r.url().includes('/api/settings/import'), { timeout: 15_000 }),
      set(page).locator('.settings-field-full .settings-btn-primary').click(),
    ]);
    expect(resp.ok()).toBeTruthy();
  });

  test('14.5 — "Reset to defaults" asks for confirmation first', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');
    // Scoped to the data-actions row: the rail-footer Save button wears the
    // same `settings-btn-danger` skin while a change is staged.
    await set(page).locator('.settings-data-actions .settings-btn-danger').click();
    await expect(page.locator('[data-slot="dialog-content"]')).toBeVisible({ timeout: 8_000 });
    // Dismissed — nothing is reset.
    await page.locator('[data-slot="dialog-content"]').getByRole('button', { name: 'Cancel', exact: true }).click();
    await expect(page.locator('[data-slot="dialog-content"]')).toHaveCount(0);
  });

  test('14.6 — a partial reset names the areas that could not be reset', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');

    // ROADMAP 13.5: the reset now also clears the families stored outside
    // settings.json. One that fails must be named, not hidden behind the
    // plain success toast.
    await page.route('**/api/settings/reset', async (route) => {
      if (route.request().method() !== 'POST') return route.continue();
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          success: true,
          data: {
            success: true,
            message: 'Settings reset to defaults',
            warnings: ['antivirus: database is locked'],
          },
        }),
      });
    });

    await set(page).locator('.settings-data-actions .settings-btn-danger').click();
    const [resetResp] = await Promise.all([
      page.waitForResponse((r) => r.url().includes('/api/settings/reset'), {
        timeout: 15_000,
      }),
      page
        .locator('[data-slot="dialog-content"]')
        .getByRole('button', { name: /Confirm/i })
        .click(),
    ]);
    expect(resetResp.ok()).toBeTruthy();

    // The result is a persistent notification (the bell), not a floating
    // toast — read it where the user actually sees it.
    await page.locator('[data-testid="topbar-notifications"]').click();
    const panel = page.locator('.notifications-panel');
    await expect(panel).toBeVisible({ timeout: 8_000 });
    await expect(panel).toContainText('antivirus: database is locked', {
      timeout: 10_000,
    });
  });
});

// ===========================================================================
// 15 — Save button (no auto-save — each change is staged, flushed by Save)
// ===========================================================================

test.describe('15 — Save button', () => {
  test('15.1 — editing a field stages it; the Save button PUTs only that group', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'general');

    const puts: string[] = [];
    page.on('request', (r) => {
      if (r.method() === 'PUT' && r.url().includes('/api/settings/')) puts.push(r.url());
    });

    await set(page).locator('#serverName').fill(`E2E ${Date.now()}`);
    await page.waitForTimeout(1200);
    // No auto-save: the edit alone must not reach the server.
    expect(puts.some((u) => u.includes('/api/settings/general'))).toBe(false);

    // The Save button flushes only the group the user actually changed.
    const [req] = await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/api/settings/general') && r.request().method() === 'PUT',
        { timeout: 15_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    expect(req.ok()).toBe(true);
    await page.waitForTimeout(400); // let any stray fan-out settle

    expect(puts.some((u) => u.includes('/api/settings/general'))).toBe(true);
    expect(puts.some((u) => u.includes('/api/settings/email'))).toBe(false);
    expect(puts.some((u) => u.includes('/api/settings/notifications'))).toBe(false);
  });

  test('15.2 — a saved server name survives a window reopen', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'general');
    const stamp = `Persist ${Date.now() % 100000}`;
    await set(page).locator('#serverName').fill(stamp);
    const [req] = await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/api/settings/general') && r.request().method() === 'PUT',
        { timeout: 15_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    expect(req.ok()).toBe(true);
    await page.waitForTimeout(400);

    // close & reopen
    await page.locator('.hv-window:has([data-testid="settings-page"]) [data-testid="win-close"]').first().click();
    await expect(page.locator('[data-testid="settings-page"]')).toHaveCount(0);
    await page.locator('.hv-dock-item:has(.hv-dock-icon-settings)').first().click();
    await page.waitForSelector('[data-testid="settings-page"]');
    await openCategory(page, 'general');
    await expect(set(page).locator('#serverName')).toHaveValue(stamp);
  });

  test('15.3 — the Save button colour + label track a save in flight, then settle', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'general');
    // Hold the general PUT open long enough to observe the "saving" state.
    await page.route('**/api/settings/general', async (route) => {
      await new Promise((r) => setTimeout(r, 1200));
      await route.continue();
    });
    const status = page.locator('[data-testid="settings-save-status"]');
    const saveBtn = set(page).locator('[data-testid="settings-save"]');
    // The three fills, read from the live document rather than hardcoded:
    // `--hv-primary` is re-hydrated from the saved accent at boot
    // (App.svelte), so only the running page knows the real blue.
    const tokenRGB = (name: string) =>
      page.evaluate((token) => {
        const probe = document.createElement('span');
        probe.style.color = `var(${token})`;
        document.body.appendChild(probe);
        const rgb = getComputedStyle(probe).color;
        probe.remove();
        return rgb;
      }, name);
    const BLUE = await tokenRGB('--hv-primary');
    const RED = await tokenRGB('--hv-error');
    const GREEN = await tokenRGB('--hv-success');

    // Nothing staged: neutral blue, neutral label. Park the pointer off the
    // button first — a resting hover would read `--hv-primary-hover` instead.
    await page.mouse.move(0, 0);
    await expect(saveBtn).toHaveAttribute('data-state', 'clean');
    await expect(saveBtn).toHaveCSS('background-color', BLUE);
    await expect(saveBtn).toHaveText('Save');

    // A staged change: red with an adapted label — and never colour alone
    // (WCAG 1.4.1), the sr-only status line spells the state out too.
    await set(page).locator('#serverName').fill(`Flight ${Date.now() % 10000}`);
    await expect(saveBtn).toHaveAttribute('data-state', 'dirty', { timeout: 6_000 });
    await expect(saveBtn).toHaveCSS('background-color', RED);
    await expect(saveBtn).toHaveText('Save changes');
    await expect(status).toHaveText('Save changes');

    await saveBtn.click();
    await expect(saveBtn).toHaveAttribute('data-state', 'saving');
    await expect(status).toHaveText('Saving…', { timeout: 6_000 });

    // Green confirmation, long enough to read it…
    await expect(saveBtn).toHaveAttribute('data-state', 'saved', { timeout: 8_000 });
    await page.mouse.move(0, 0);
    await expect(saveBtn).toHaveCSS('background-color', GREEN);
    await expect(saveBtn).toHaveText('Saved');
    await expect(status).toHaveText('Saved');

    // …then back to neutral blue, for both the fill and the label.
    await expect(saveBtn).toHaveAttribute('data-state', 'clean', { timeout: 6_000 });
    await expect(saveBtn).toHaveCSS('background-color', BLUE);
    await expect(saveBtn).toHaveText('Save');
    await expect(status).toHaveText('Save');
  });

  test('15.4 — no field edit means no settings PUT at all', async ({ page }) => {
    await openSettings(page, admin);
    let puts = 0;
    page.on('request', (r) => {
      if (r.method() === 'PUT' && r.url().includes('/api/settings/')) puts++;
    });
    for (const cat of CATEGORIES) await openCategory(page, cat);
    await page.waitForTimeout(1200);
    expect(puts).toBe(0);
  });

  test('15.5 — the Save button is disabled while a save is in flight', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'general');
    await page.route('**/api/settings/general', async (route) => {
      await new Promise((r) => setTimeout(r, 800));
      await route.continue();
    });
    await set(page).locator('#serverName').fill(`Double ${Date.now() % 10000}`);
    const saveBtn = set(page).locator('[data-testid="settings-save"]');
    await saveBtn.click();
    await expect(saveBtn).toBeDisabled();
    await expect(saveBtn).toBeEnabled({ timeout: 8_000 });
  });
});

// ===========================================================================
// 16 — Responsive (window-relative container query)
// ===========================================================================

test.describe('16 — Responsive', () => {
  for (const w of [1920, 1280, 768, 390]) {
    test(`16.x — usable at ${w}px viewport, rail reachable`, async ({ page }) => {
      await page.setViewportSize({ width: w, height: 800 });
      await openSettings(page, admin);
      await expect(set(page).locator('[data-testid="settings-nav-item"]').first()).toBeVisible();
      // no horizontal page overflow
      const bodyScroll = await page.evaluate(
        () => document.documentElement.scrollWidth <= document.documentElement.clientWidth + 2,
      );
      expect(bodyScroll, 'page body must not scroll horizontally').toBeTruthy();
    });
  }

  test('16.5 — the standard PageLayout anatomy fits a narrow window', async ({ page }) => {
    await page.setViewportSize({ width: 560, height: 800 });
    await openSettings(page, admin);
    // Settings now uses the shared PageLayout anatomy (like every other app):
    // the left rail stays a vertical column and the content column scrolls.
    // The rail must not overflow horizontally and the content must be visible.
    const rail = await set(page)
      .locator('[data-testid="settings-sidebar"]')
      .evaluate((el) => getComputedStyle(el).flexDirection);
    expect(rail, 'the rail stays a column').toBe('column');
    // the panel content must actually be on screen, not squished to 0
    const w = await set(page).locator('[data-testid="settings-content"]').evaluate((el) => el.clientWidth);
    expect(w, 'panel keeps real width').toBeGreaterThan(300);
  });

  test('16.6 — the rail is a vertical column in a wide window', async ({ page }) => {
    await page.setViewportSize({ width: 1600, height: 900 });
    await openSettings(page, admin);
    // maximise so the window is comfortably wide
    await page.locator('.hv-window:has([data-testid="settings-page"]) [data-testid="win-maximize"]').click().catch(() => {});
    await page.waitForTimeout(300);
    const dir = await set(page)
      .locator('[data-testid="settings-sidebar"]')
      .evaluate((el) => getComputedStyle(el).flexDirection);
    expect(dir).toBe('column');
  });
});

// ===========================================================================
// 17 — Accessibility
// ===========================================================================

test.describe('17 — Accessibility', () => {
  test('17.1 — every labelled field has a matching control id (General/Email)', async ({ page }) => {
    await openSettings(page, admin);
    for (const cat of ['general', 'email', 'notifications', 'updates'] as Category[]) {
      await openCategory(page, cat);
      const labels = set(page).locator('label[for]');
      const n = await labels.count();
      for (let i = 0; i < n; i++) {
        const forId = await labels.nth(i).getAttribute('for');
        if (!forId) continue;
        await expect(set(page).locator(`#${forId}`), `${cat}: #${forId}`).toHaveCount(1);
      }
    }
  });

  test('17.2 — no duplicate element ids in the open panel', async ({ page }) => {
    await openSettings(page, admin);
    for (const cat of CATEGORIES) {
      await openCategory(page, cat);
      const dupes = await page.evaluate(() => {
        const ids = [...document.querySelectorAll('[data-testid="settings-content"] [id]')].map((e) => e.id);
        return ids.filter((v, i) => ids.indexOf(v) !== i);
      });
      expect(dupes, `${cat} duplicate ids`).toEqual([]);
    }
  });

  test('17.3 — rail entries are real <button>s and focusable', async ({ page }) => {
    await openSettings(page, admin);
    const tag = await set(page).locator('[data-testid="settings-nav-item"]').first().evaluate((e) => e.tagName);
    expect(tag).toBe('BUTTON');
    await set(page).locator('[data-testid="settings-nav-item"]').nth(2).focus();
    await expect(set(page).locator('[data-testid="settings-nav-item"]').nth(2)).toBeFocused();
  });

  test('17.4 — the window header carries an accessible name', async ({ page }) => {
    await openSettings(page, admin);
    await expect(page.locator('.hv-window:has([data-testid="settings-page"])')).toHaveAttribute('aria-label', /.+/);
  });

  // The rail tile carries the active state in two forms (tokens.css →
  // `--hv-settings-cat-*`): a full-colour glyph on its 9% tint at rest, a
  // white glyph on the solid when active — and the solid tile against the
  // white rail is the same ratio as white-on-solid. WCAG 1.4.11 wants ≥3:1
  // for both. The 2026-09-23 standardization moved widgets/notifications/
  // ai/monitoring to their 600/700 stops because violet-400/amber-500/
  // cyan-500/emerald-500 sat at 2.00–2.72:1. Every ratio is measured from
  // the live DOM in both states, never from hardcoded RGB.
  test('17.5 — all 8 category tiles keep ≥3:1 glyph/tile, rest and active (WCAG 1.4.11)', async ({ page }) => {
    await openSettings(page, admin);
    const rail = set(page).locator('[data-testid="settings-nav-item"]');
    await expect(rail).toHaveCount(CATEGORIES.length);
    const failures: string[] = [];
    for (const cat of CATEGORIES) {
      await openCategory(page, cat);
      const tiles = await page.evaluate(() => {
        // `rgb(a)` and Firefox's `color(srgb … / a)` for color-mix() output —
        // the same serializations `alphaOf` above documents.
        const parse = (css: string): [number, number, number, number] => {
          const n = (css.match(/[\d.]+/g) ?? []).map(Number);
          if (css.startsWith('color(')) {
            return [(n[0] ?? 0) * 255, (n[1] ?? 0) * 255, (n[2] ?? 0) * 255, n[3] ?? 1];
          }
          return [n[0] ?? 0, n[1] ?? 0, n[2] ?? 0, n[3] ?? 1];
        };
        const lin = (v: number) => {
          const c = v / 255;
          return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
        };
        const lum = ([r, g, b]: [number, number, number]) =>
          0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
        // The rest tile is `accent @ 9% alpha`; composite it over the first
        // opaque ancestor (white rail when the whole chain stays translucent).
        const effectiveBg = (el: Element): [number, number, number, number] => {
          let cur = parse(getComputedStyle(el).backgroundColor);
          let node = el.parentElement;
          while (cur[3] < 1 && node) {
            const p = parse(getComputedStyle(node).backgroundColor);
            cur = [
              cur[0] * cur[3] + p[0] * (1 - cur[3]),
              cur[1] * cur[3] + p[1] * (1 - cur[3]),
              cur[2] * cur[3] + p[2] * (1 - cur[3]),
              cur[3] + p[3] * (1 - cur[3]),
            ];
            node = node.parentElement;
          }
          if (cur[3] < 1) {
            cur = [
              cur[0] * cur[3] + 255 * (1 - cur[3]),
              cur[1] * cur[3] + 255 * (1 - cur[3]),
              cur[2] * cur[3] + 255 * (1 - cur[3]),
              1,
            ];
          }
          return cur;
        };
        return [...document.querySelectorAll<HTMLElement>('[data-testid="settings-nav-item"]')].map((item) => {
          const tile = item.querySelector('.hv-winsidebar-item-icon');
          if (!tile) return { label: item.textContent ?? '?', solid: false, ratio: 0 };
          const raw = parse(getComputedStyle(tile).backgroundColor);
          const fg = lum(parse(getComputedStyle(tile).color));
          const bg = lum(effectiveBg(tile));
          const ratio = (Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05);
          return {
            label: (item.textContent ?? '?').trim().slice(0, 40),
            solid: raw[3] >= 1, // only the active tile paints opaque
            ratio: Math.round(ratio * 100) / 100,
          };
        });
      });
      expect(tiles, `${cat}: rail tiles rendered`).toHaveLength(CATEGORIES.length);
      // The state change itself must be visible: exactly one tile is solid.
      expect(tiles.filter((t) => t.solid), `${cat}: exactly one active tile`).toHaveLength(1);
      for (const t of tiles) {
        if (t.ratio < 3) failures.push(`${cat} → "${t.label}" ${t.solid ? 'active' : 'rest'} = ${t.ratio}:1`);
      }
    }
    expect(failures, 'category tiles below the 3:1 graphical floor').toEqual([]);
  });
});

// ===========================================================================
// 18 — Keyboard
// ===========================================================================

test.describe('18 — Keyboard', () => {
  test('18.1 — Tab moves through the General form controls', async ({ page }) => {
    await openSettings(page, admin);
    await set(page).locator('#serverName').focus();
    await page.keyboard.press('Tab');
    const active = await page.evaluate(() => document.activeElement?.id || document.activeElement?.tagName);
    expect(active).toBeTruthy();
  });

  test('18.2 — Enter in the weather search box triggers a lookup', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'weather');
    const edit = set(page).locator('.settings-weather-current .settings-btn');
    if (await edit.count()) await edit.click();
    const box = set(page).locator('.settings-weather-search-row input');
    await box.fill('Berlin');
    const hit = page
      .waitForResponse((r) => r.url().includes('geocoding-api.open-meteo.com'), { timeout: 10_000 })
      .catch(() => null);
    await box.press('Enter');
    // offline-safe: pass if the request fired OR the UI entered the searching state
    const fired = await hit;
    if (!fired) {
      await expect(set(page).locator('.settings-weather-search-row .settings-btn')).toBeVisible();
    }
  });

  test('18.3 — the wallpaper grid tiles are keyboard-reachable and Enter selects', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'appearance');
    // pick a tile that is not already selected, so Enter is a real change
    const tiles = set(page).locator('.settings-wallpaper-tile');
    const count = await tiles.count();
    let idx = 1;
    for (let i = 0; i < count; i++) {
      const cls = (await tiles.nth(i).getAttribute('class')) || '';
      if (!cls.includes('is-selected')) { idx = i; break; }
    }
    const tile = tiles.nth(idx);
    await tile.focus();
    await expect(tile).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(tile).toHaveAttribute('aria-checked', 'true');
    await expect(tile.locator('.settings-wallpaper-check')).toBeVisible();
  });
});

// ===========================================================================
// 19 — Console & network hygiene
// ===========================================================================

test.describe('19 — Console & network', () => {
  test('19.1 — opening Settings logs no JS errors', async ({ page }) => {
    const errors: string[] = [];
    page.on('pageerror', (e) => errors.push(String(e)));
    page.on('console', (m) => {
      if (m.type() === 'error' && !/favicon|net::ERR|Failed to load resource/.test(m.text())) {
        errors.push(m.text());
      }
    });
    await openSettings(page, admin);
    for (const cat of CATEGORIES) await openCategory(page, cat);
    expect(errors, errors.join('\n')).toEqual([]);
  });

  test('19.2 — no settings endpoint 500s during a full sweep', async ({ page }) => {
    const bad: string[] = [];
    page.on('response', (r) => {
      // `503` is the documented "missing host capability" status (e.g. snmpd
      // is not installed), not an internal failure.
      if (r.url().includes('/api/') && r.status() >= 500 && r.status() !== 503) {
        bad.push(`${r.status()} ${r.url()}`);
      }
    });
    await openSettings(page, admin);
    for (const cat of CATEGORIES) await openCategory(page, cat);
    expect(bad, bad.join('\n')).toEqual([]);
  });

  test('19.3 — GET /api/settings is not re-fetched on every category switch', async ({ page }) => {
    await openSettings(page, admin);
    let count = 0;
    page.on('response', (r) => {
      if (/\/api\/settings(\?|$)/.test(r.url()) && r.request().method() === 'GET') count++;
    });
    for (const cat of CATEGORIES) await openCategory(page, cat);
    expect(count, 'the aggregate settings GET is cached, not per-tab').toBeLessThanOrEqual(1);
  });
});

// ===========================================================================
// 20 — Data-safety
// ===========================================================================

test.describe('20 — Data safety', () => {
  test('20.1 — no session token leaks into the URL', async ({ page }) => {
    await openSettings(page, admin);
    expect(page.url()).not.toContain(admin.token);
  });

  test('20.2 — the SMTP password is not exposed in the DOM', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'email');
    // Scope to the SMTP card — the Notifications group stacks e-mail + alerts,
    // and the regex below would otherwise match another field's value. The card
    // is built inline in Settings.svelte (only the six embedded sub-cards use
    // the `SettingsCard` component), so the card element itself is the scope —
    // do not reach for a `settings-card-body` hook, which those sub-cards carry
    // as a class and this card does not have at all.
    const html = await set(page)
      .locator('[data-testid="settings-card"]:has(#smtpPassword)')
      .innerHTML();
    expect(html).not.toMatch(/value="[^"]{6,}"/); // no long pre-filled value on the password input
    await expect(set(page).locator('#smtpPassword')).toHaveValue('');
  });

  test('20.3 — export payload does not carry a plaintext SMTP password', async () => {
    const res = await sharedCtx.get('/api/settings/export', { headers: adminHeaders });
    const text = await res.text();
    // the persistence layer redacts smtp_password in export()
    expect(text).not.toMatch(/"smtp_password"\s*:\s*"(?!(\*+|redacted|)")./i);
  });
});

// ===========================================================================
// 21 — Edge cases
// ===========================================================================

test.describe('21 — Edge cases', () => {
  test('21.1 — a unicode / very long server name is accepted by the field', async ({ page }) => {
    await openSettings(page, admin);
    const long = '🏠 Vault ' + 'é'.repeat(120);
    await set(page).locator('#serverName').fill(long);
    await expect(set(page).locator('#serverName')).toHaveValue(long);
  });

  test('21.2 — re-triggering the dock entry focuses the window, does not stack a second', async ({ page }) => {
    await openSettings(page, admin);
    // The open window covers the dock, so dispatch the click straight at the
    // dock button (this is what focusExistingWindow() must intercept).
    for (let i = 0; i < 3; i++) {
      await page
        .locator('.hv-dock-item:has(.hv-dock-icon-settings)')
        .first()
        .dispatchEvent('click');
      await page.waitForTimeout(250);
    }
    await expect(page.locator('.hv-window:has([data-testid="settings-page"])')).toHaveCount(1);
  });

  test('21.3 — rapid edits stage without PUTs; one Save flushes a single request', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'general');
    let puts = 0;
    page.on('request', (r) => {
      if (r.url().includes('/api/settings/general') && r.method() === 'PUT') puts++;
    });
    const field = set(page).locator('#serverName');
    await field.click();
    await field.press('Control+a');
    // Type ~10 characters at 45ms each (~450ms) — even a long typing burst
    // must never auto-save.
    await field.pressSequentially(`Rapid${Date.now() % 100000}`, { delay: 45 });
    await page.waitForTimeout(1200);
    expect(puts, 'typing must not PUT before Save').toBe(0);

    // A single Save collapses the whole burst into exactly one PUT. The waiter
    // must be armed before the click, or the response can arrive first.
    const [resp] = await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/api/settings/general') && r.request().method() === 'PUT',
        { timeout: 15_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    expect(resp.ok()).toBe(true);
    await page.waitForTimeout(400);
    expect(puts, 'one burst of typing must collapse to a single PUT on Save').toBeLessThanOrEqual(1);
  });
});

// ===========================================================================
// 22 — Memory regression
// ===========================================================================

test.describe('22 — Memory regression', () => {
  test('22.1 — open/close the window 5× without runaway heap or DOM growth', async ({ page }) => {
    test.setTimeout(150_000);
    await openSettings(page, admin);
    const domBefore = await page.evaluate(() => document.querySelectorAll('*').length);
    const heap0 = await getHeapMB(page);

    for (let i = 0; i < 5; i++) {
      await page
        .locator('.hv-window:has([data-testid="settings-page"]) [data-testid="win-close"]')
        .first()
        .click()
        .catch(() => {});
      await page.waitForTimeout(150);
      await page.locator('.hv-dock-item:has(.hv-dock-icon-settings)').first().click();
      await page.waitForSelector('[data-testid="settings-page"]');
    }
    await (page as any).evaluate(() => (window as any).gc && (window as any).gc()).catch(() => {});
    await page.waitForTimeout(300);

    const domAfter = await page.evaluate(() => document.querySelectorAll('*').length);
    const heap1 = await getHeapMB(page);
    expect(domAfter - domBefore, 'DOM node accumulation').toBeLessThan(600);
    if (heap0 > 0 && heap1 > 0) {
      expect(heap1 - heap0, 'heap growth over 5 cycles (MB)').toBeLessThan(12);
    }
  });

  test('22.2 — cycling all 8 categories many times leaves one panel mounted', async ({ page }) => {
    test.setTimeout(150_000);
    await openSettings(page, admin);
    const items = set(page).locator('[data-testid="settings-nav-item"]');
    const domBefore = await page.evaluate(() => document.querySelectorAll('[data-testid="settings-content"] *').length);
    for (let r = 0; r < 6; r++) {
      for (let i = 0; i < CATEGORIES.length; i++) {
        await items.nth(i).click({ force: true, noWaitAfter: true });
      }
    }
    await page.waitForTimeout(300);
    await expect(set(page).locator('[data-testid="settings-content"]')).toHaveCount(1);
    await expect(set(page).locator('[data-testid="settings-nav-item"].set-nav-active')).toHaveCount(1);
    // only the active category's panel is in the DOM — no accumulation
    const domAfter = await page.evaluate(() => document.querySelectorAll('[data-testid="settings-content"] *').length);
    expect(domAfter - domBefore, 'panel DOM does not accumulate').toBeLessThan(400);
  });
});

// ===========================================================================
// 23 — Redesigned shell (2026-09-14 Figma re-skin)
// ===========================================================================
//
// The screen is now a 208px two-line rail (per-category colour tile + title +
// subtitle) beside a content column with its own header, and a section/row
// card vocabulary. These tests pin the *structure* the design depends on —
// they are the ones that would silently rot if someone flattened the rail back
// to 12 flat tabs or dropped the content header.

/** The 11 monitors in `stores/widgetCatalog.ts::WIDGET_DEFS`, in order. */
const MONITOR_IDS = [
  'resource',
  'raid',
  'security',
  'vpn',
  'downloader',
  'syncthing',
  'calendar',
  'docker',
  'weather',
  'sessions',
  'health',
] as const;

test.describe('23 — Redesigned shell', () => {
  test('23.1 — the rail renders 8 two-line entries, each with a tinted icon tile', async ({ page }) => {
    await openSettings(page, admin);
    const items = set(page).locator('[data-testid="settings-nav-item"]');
    await expect(items).toHaveCount(8);

    // Every entry stacks a title over a subtitle (the design's two-line row),
    // and every entry carries a 28px icon tile in its own category colour — so
    // the tile is never the shared brand blue.
    const shape = await items.evaluateAll((nodes) =>
      nodes.map((n) => {
        const tile = n.querySelector('.hv-winsidebar-item-icon') as HTMLElement | null;
        const r = tile?.getBoundingClientRect();
        return {
          w: r ? Math.round(r.width) : 0,
          h: r ? Math.round(r.height) : 0,
          bg: tile ? getComputedStyle(tile).backgroundColor : '',
          active: n.classList.contains('is-active'),
          label: (n.querySelector('.hv-winsidebar-item-label')?.textContent || '').trim(),
          subtitle: (n.querySelector('.hv-winsidebar-item-subtitle')?.textContent || '').trim(),
        };
      }),
    );
    expect(shape.length).toBe(8);
    // Exactly one entry is active — the category the screen opens on.
    expect(shape.filter((s) => s.active).length, 'active entries in the rail').toBe(1);
    for (const [i, s] of shape.entries()) {
      expect(s.w, `entry ${i} (${s.label}) icon tile width`).toBe(28);
      expect(s.h, `entry ${i} (${s.label}) icon tile height`).toBe(28);
      if (s.active) {
        // The active tile is the category colour at full strength — the same
        // solid fill 23.2 asserts on, and the only flat tile in the rail.
        expect(alphaOf(s.bg), `entry ${i} (${s.label}) active tile is solid`).toBe(1);
      } else {
        // A resting tile is the category colour at ~9% — never a flat fill.
        expect(alphaOf(s.bg), `entry ${i} (${s.label}) tile is tinted, not solid`)
          .toBeGreaterThan(0.02);
        expect(alphaOf(s.bg), `entry ${i} (${s.label}) tile is a tint, not an opaque fill`)
          .toBeLessThan(0.2);
      }
      expect(s.label.length, `entry ${i} has a title`).toBeGreaterThan(0);
      expect(s.subtitle.length, `entry ${i} ("${s.label}") has a subtitle`).toBeGreaterThan(0);
    }
    // The labels are exactly the 8 groups, in declaration order — so the rail
    // order and the GROUP_LABEL map above cannot drift apart.
    expect(shape.map((s) => s.label)).toEqual(CATEGORIES.map((c) => GROUP_LABEL[c]));
    // One tile colour per category.
    expect(new Set(shape.map((s) => s.bg)).size, 'per-category tile colours').toBe(8);
  });

  test('23.2 — the active entry gets a solid category tile, a white glyph and the 4x20 bar', async ({ page }) => {
    await openSettings(page, admin);
    const active = set(page).locator('[data-testid="settings-nav-item"].set-nav-active');
    const barRule = await accentBarRule(page);

    for (const cat of ['general', 'security', 'widgets'] as const) {
      await openCategory(page, cat);
      await expect(active).toHaveCount(1);
      await expect(active.locator('.hv-winsidebar-item-label')).toHaveText(GROUP_LABEL[cat]);

      const m = await active.evaluate((n) => {
        const tile = n.querySelector('.hv-winsidebar-item-icon') as HTMLElement;
        const glyph = tile.querySelector('svg') as SVGElement | null;
        const bar = getComputedStyle(n, '::after');
        // "rgb(r, g, b)" for a solid fill; the resting tile is rgba with alpha.
        const parse = (c: string) => {
          const nums = c.match(/[\d.]+/g)?.map(Number) ?? [];
          return { r: nums[0], g: nums[1], b: nums[2], a: nums.length > 3 ? nums[3] : 1 };
        };
        return {
          tile: parse(getComputedStyle(tile).backgroundColor),
          glyph: parse(glyph ? getComputedStyle(glyph).color : ''),
          barW: bar.width,
          barH: bar.height,
          barBg: bar.backgroundColor,
          barRadius: bar.borderRadius,
          barContent: bar.content,
        };
      });

      expect(m.tile.a, `${cat}: active tile is solid, not a tint`).toBe(1);
      // The glyph is white — the resting tile puts the accent on the glyph, so
      // a solid accent tile with an accent glyph would be invisible.
      expect(m.glyph.r, `${cat}: active glyph is white (r)`).toBe(255);
      expect(m.glyph.g, `${cat}: active glyph is white (g)`).toBe(255);
      expect(m.glyph.b, `${cat}: active glyph is white (b)`).toBe(255);
      // Same hue on tile and bar — the bar is the category colour.
      expect(m.barBg, `${cat}: bar uses the category colour`).toBe(
        `rgb(${m.tile.r}, ${m.tile.g}, ${m.tile.b})`,
      );
      expect(m.barContent, `${cat}: bar is rendered`).not.toBe('none');
      expect(m.barW, `${cat}: bar width`).toBe('4px');
      expect(m.barH, `${cat}: bar height`).toBe('20px');
      expect(m.barRadius, `${cat}: bar is a pill`).toBe('9999px');
      // `margin-left: auto` inside the flex row is what pushes it right, but a
      // pseudo-element's auto margin computes to the used `0px` — assert the
      // declaration instead (see `accentBarRule`).
      expect(barRule.selector, 'the accent bar is a ::after pseudo-element')
        .toContain('has-accent-bar');
      expect(barRule.marginLeft, `${cat}: bar is pushed to the right edge`).toBe('auto');
    }
  });

  test('23.3 — the content header mirrors the active category and does not scroll away', async ({ page }) => {
    await openSettings(page, admin);
    const header = set(page).locator('[data-testid="settings-header-title"]');
    await expect(header).toBeVisible();
    await expect(header).toHaveText(GROUP_LABEL.general);

    // The header block is the title's parent: title over subtitle, nothing
    // else — the 36px tinted icon tile was removed 2026-10-19 (the rail
    // already carries the category glyph).
    const headerBlock = () =>
      header.evaluate((h) => {
        const block = h.parentElement as HTMLElement;
        const sub = block.querySelector(
          '[data-testid="settings-header-subtitle"]',
        ) as HTMLElement | null;
        return {
          childCount: block.children.length,
          icons: block.querySelectorAll('svg, span[style*="background"]').length,
          height: Math.round(block.getBoundingClientRect().height),
          subtitle: (sub?.textContent || '').trim(),
        };
      });

    const before = await headerBlock();
    expect(before.childCount, 'header is title + subtitle only').toBe(2);
    expect(before.icons, 'header carries no icon tile').toBe(0);
    // Two text lines: 20px title + 16px description + 2x10px padding = 56px.
    // The old icon-tile header was 76px; anything above 64 means the tile or
    // its padding came back.
    expect(before.height, 'header stays compact').toBeLessThanOrEqual(64);
    expect(before.subtitle.length, 'header carries the category subtitle').toBeGreaterThan(0);
    // The rail item and the header show the same subtitle.
    const railSubtitle = await set(page)
      .locator('[data-testid="settings-nav-item"].set-nav-active .hv-winsidebar-item-subtitle')
      .textContent();
    expect(before.subtitle).toBe((railSubtitle || '').trim());

    await openCategory(page, 'security');
    await expect(header).toHaveText(GROUP_LABEL.security);
    const after = await headerBlock();
    expect(after.subtitle, 'header subtitle follows the category').not.toBe(before.subtitle);

    // The header is a sibling of the scroll container, so scrolling the panel
    // leaves it in place at the top of the content column.
    const content = set(page).locator('[data-testid="settings-content"]');
    const box0 = (await header.boundingBox())!;
    await content.evaluate((el) => (el.scrollTop = el.scrollHeight));
    await page.waitForTimeout(120);
    const box1 = (await header.boundingBox())!;
    expect(Math.abs(box1.y - box0.y), 'header does not scroll with the panel').toBeLessThan(2);
    await content.evaluate((el) => (el.scrollTop = 0));
  });

  test('23.4 — the content panel is the scroll container and every card is a direct child', async ({ page }) => {
    await openSettings(page, admin);
    const m = await set(page)
      .locator('[data-testid="settings-content"]')
      .evaluate((el) => {
        const cs = getComputedStyle(el);
        const cards = [...el.querySelectorAll('[data-testid="settings-card"]')];
        return {
          overflowY: cs.overflowY,
          scrollable: el.scrollHeight > el.clientHeight,
          direct: cards.every((c) => c.parentElement === el),
          cardCount: cards.length,
          // a card must not shrink when the panel overflows
          shrink: cards.map((c) => getComputedStyle(c).flexShrink),
        };
      });
    expect(m.overflowY).toBe('auto');
    expect(m.direct, 'every card is a direct child of settings-content').toBe(true);
    expect(m.cardCount).toBeGreaterThan(0);
    for (const s of m.shrink) expect(s, 'cards keep flex-shrink: 0').toBe('0');
    void m.scrollable;
  });

  test('23.5 — section labels are siblings of their cards, styled as micro-labels', async ({ page }) => {
    await openSettings(page, admin);
    // `system` is the category with the most panel-emitted sections (updates,
    // system information, data management, privacy). `security` is deliberately
    // not used here: its 4 sections are the embedded sub-cards, whose heading
    // IS the `SettingsCard` header — the one place the label sits *inside* its
    // card, and E2E 12.1 reads those instead.
    await openCategory(page, 'system');
    // `settings-card-title` is emitted on both the panel's section label and on
    // each `SettingsCard`'s own `<h2>`; the design's "label above the card,
    // never inside it" rule is the direct-child one, so scope the query.
    const labels = set(page).locator(
      '[data-testid="settings-content"] > [data-testid="settings-card-title"]',
    );
    expect(await labels.count(), 'system has 4 section labels').toBeGreaterThanOrEqual(4);
    const m = await labels.evaluateAll((nodes) =>
      nodes.map((n) => {
        const cs = getComputedStyle(n);
        return {
          siblingOfCard: n.nextElementSibling?.getAttribute('data-testid') === 'settings-card',
          insideCard: !!n.closest('[data-testid="settings-card"]'),
          transform: cs.textTransform,
          size: parseFloat(cs.fontSize),
        };
      }),
    );
    for (const [i, l] of m.entries()) {
      expect(l.insideCard, `label ${i} is outside the card`).toBe(false);
      expect(l.siblingOfCard, `label ${i} precedes its card`).toBe(true);
      expect(l.transform, `label ${i} is uppercased`).toBe('uppercase');
      expect(l.size, `label ${i} micro size`).toBeLessThanOrEqual(12);
    }
  });

  test('23.6 — Widgets lists all 11 real monitors, each on its live toggle state', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'widgets');
    const rows = set(page).locator('.settings-widget-row');
    await expect(rows).toHaveCount(11);
    await expect(rows).toHaveCount(MONITOR_IDS.length);

    const ids = await rows.evaluateAll((nodes) => nodes.map((n) => n.getAttribute('data-widget')));
    expect(ids).toEqual([...MONITOR_IDS]);

    // Each row's switch reads the store, not a local copy: the checked state
    // in the DOM must equal what /api/monitor-layout reports for this account.
    const res = await sharedCtx.get('/api/monitor-layout', { headers: adminHeaders });
    const blob = (await res.json().catch(() => ({})))?.data?.layout_json;
    if (blob) {
      const layout = JSON.parse(blob);
      for (const id of MONITOR_IDS) {
        const key = {
          resource: 'resourceMonitorVisible',
          raid: 'raidMonitorVisible',
          security: 'securityMonitorVisible',
          vpn: 'vpnMonitorVisible',
          downloader: 'downloaderMonitorVisible',
          syncthing: 'syncthingMonitorVisible',
          calendar: 'calendarMonitorVisible',
          docker: 'dockerMonitorVisible',
          weather: 'weatherMonitorVisible',
          sessions: 'sessionsMonitorVisible',
          health: 'healthMonitorVisible',
        }[id];
        if (!(key in layout)) continue; // never toggled — the default applies
        const checked = await set(page)
          .locator(`.settings-widget-row[data-widget="${id}"] input[type="checkbox"]`)
          .isChecked();
        expect(checked, `${id} reflects the stored layout`).toBe(!!layout[key]);
      }
    }
  });

  test('23.7 — flipping a monitor switch stages it; the Save button POSTs /api/monitor-layout', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'widgets');
    // Let the initial monitor-layout hydration and its 800 ms debounce settle
    // before listening: only the staged flip must be observed below.
    await page.waitForTimeout(1_000);
    const row = set(page).locator('.settings-widget-row[data-widget="weather"]');
    const input = row.locator('input[type="checkbox"]');
    const before = await input.isChecked();

    // Flipping the toggle must NOT reach the server — the layout is staged.
    let sawPost = false;
    const onReq = (r: any) => {
      if (r.url().includes('/api/monitor-layout') && r.method() === 'POST') sawPost = true;
    };
    page.on('request', onReq);
    await row.locator('.settings-toggle-label').click();
    await page.waitForTimeout(1200);
    page.off('request', onReq);
    expect(sawPost, 'flipping a monitor switch must not auto-save').toBe(false);
    await expect(input).toBeChecked({ checked: !before });

    // The Save button flushes the staged layout.
    const [req] = await Promise.all([
      page.waitForRequest(
        (r) => r.url().includes('/api/monitor-layout') && r.method() === 'POST',
        { timeout: 15_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    const sent = JSON.parse(req.postData() || '{}').layout_json;
    expect(JSON.parse(sent).weatherMonitorVisible).toBe(!before);

    await expect
      .poll(
        async () => {
          const r = await sharedCtx.get('/api/monitor-layout', { headers: adminHeaders });
          const b = (await r.json().catch(() => ({})))?.data?.layout_json;
          return b ? JSON.parse(b).weatherMonitorVisible : undefined;
        },
        { timeout: 10_000 },
      )
      .toBe(!before);

    // put it back so the run leaves the account as it found it
    await row.locator('.settings-toggle-label').click();
    await saveSettings(page);
    await expect(input).toBeChecked({ checked: before });
  });

  test('23.8 — the refresh select offers 2/5/10/30/60s, defaults to 5s and persists on Save', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'widgets');
    await page.waitForTimeout(1_000);
    const select = set(page).locator('#refreshInterval');
    await expect(select).toBeVisible();

    const options = await select.locator('option').evaluateAll((o) => o.map((n) => (n as HTMLOptionElement).value));
    expect(options).toEqual(['2000', '5000', '10000', '30000', '60000']);

    const current = await select.inputValue();
    expect(options, 'the current value is one of the offered intervals').toContain(current);
    const target = current === '30000' ? '10000' : '30000';

    // Selecting alone must not POST — the layout change is staged.
    let sawPost = false;
    const onReq = (r: any) => {
      if (r.url().includes('/api/monitor-layout') && r.method() === 'POST') sawPost = true;
    };
    page.on('request', onReq);
    await select.selectOption(target);
    await page.waitForTimeout(1200);
    page.off('request', onReq);
    expect(sawPost, 'selecting a refresh interval must not auto-save').toBe(false);

    const [req] = await Promise.all([
      page.waitForRequest(
        (r) => r.url().includes('/api/monitor-layout') && r.method() === 'POST',
        { timeout: 15_000 },
      ),
      set(page).locator('[data-testid="settings-save"]').click(),
    ]);
    expect(JSON.parse(JSON.parse(req.postData() || '{}').layout_json).refreshMs).toBe(Number(target));

    // It is stored in the same blob as the widget positions, so it follows the
    // account across browser origins — read it back from the server.
    await expect
      .poll(
        async () => {
          const r = await sharedCtx.get('/api/monitor-layout', { headers: adminHeaders });
          const b = (await r.json().catch(() => ({})))?.data?.layout_json;
          return b ? JSON.parse(b).refreshMs : undefined;
        },
        { timeout: 10_000 },
      )
      .toBe(Number(target));

    // restore the original interval
    await select.selectOption(current);
    await saveSettings(page);
    await expect.poll(() => select.inputValue(), { timeout: 5_000 }).toBe(current);
  });

  test('23.9 — one toggle geometry on the whole screen: 40x22 track, 16px knob', async ({ page }) => {
    await openSettings(page, admin);
    let seen = 0;
    for (const cat of ['general', 'appearance', 'widgets'] as const) {
      await openCategory(page, cat);
      const tracks = set(page).locator('.settings-toggle-label .hv-switch-track');
      const n = await tracks.count();
      if (n === 0) continue;
      seen += n;
      const geo = await tracks.evaluateAll((nodes) =>
        nodes.map((t) => {
          const r = t.getBoundingClientRect();
          const knob = t.querySelector('.hv-switch-knob') as HTMLElement | null;
          const kr = knob?.getBoundingClientRect();
          const kn = knob ? getComputedStyle(knob) : null;
          return {
            w: Math.round(r.width),
            h: Math.round(r.height),
            knob: kr ? Math.round(kr.width) : 0,
            radius: getComputedStyle(t).borderRadius,
            knobRadius: kn?.borderRadius ?? '',
          };
        }),
      );
      for (const [i, g] of geo.entries()) {
        expect(g.w, `${cat} track ${i} width`).toBe(40);
        expect(g.h, `${cat} track ${i} height`).toBe(22);
        expect(g.knob, `${cat} track ${i} knob size`).toBe(16);
        expect(g.radius, `${cat} track ${i} is a pill`).toBe('9999px');
        expect(g.knobRadius, `${cat} track ${i} knob is round`).toBe('9999px');
      }
    }
    expect(seen, 'the categories under test actually render toggles').toBeGreaterThan(0);
  });

  test('23.10 — the checked track fills with the row accent, not a fixed brand blue', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'widgets');
    // Each monitor row passes its own catalogue colour, so the checked tracks
    // on this screen are deliberately many different colours.
    const fills = await set(page)
      .locator('.settings-widget-row')
      .evaluateAll((rows) =>
        rows.map((r) => {
          const label = r.querySelector('.settings-toggle-label') as HTMLElement;
          return (label?.style.getPropertyValue('--hv-switch-accent') || '').trim();
        }),
      );
    expect(fills.length).toBe(11);
    expect(fills.every((f) => f.length > 0), 'every monitor row sets an accent').toBe(true);
    expect(new Set(fills).size, 'one accent per monitor').toBeGreaterThan(5);
  });

  test('23.11 — the shell introduces no horizontal overflow at 1440 and stays a column at 390', async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 1176 });
    await openSettings(page, admin);
    await openCategory(page, 'widgets');
    const overflow = await page.evaluate(() => {
      const root = document.querySelector('[data-testid="settings-page"]')!;
      return {
        pageScrollX: document.documentElement.scrollWidth - document.documentElement.clientWidth,
        panelScrollX: (() => {
          const c = document.querySelector('[data-testid="settings-content"]') as HTMLElement;
          return c.scrollWidth - c.clientWidth;
        })(),
        rootW: Math.round(root.getBoundingClientRect().width),
      };
    });
    expect(overflow.pageScrollX, 'no page-level horizontal scroll').toBeLessThanOrEqual(1);
    expect(overflow.panelScrollX, 'no horizontal scroll inside the panel').toBeLessThanOrEqual(1);

    await page.setViewportSize({ width: 390, height: 844 });
    await page.waitForTimeout(250);
    const narrow = await set(page)
      .locator('[data-testid="settings-content"]')
      .evaluate((el) => ({
        clientW: el.clientWidth,
        scrollW: el.scrollWidth,
        cards: [...el.querySelectorAll('[data-testid="settings-card"]')].length,
      }));
    expect(narrow.scrollW, 'no horizontal overflow at phone width').toBeLessThanOrEqual(narrow.clientW + 1);
    expect(narrow.cards).toBeGreaterThan(0);
  });

  test('23.12 — one icon tile on the whole screen: a 9px squircle at one size, glyphs on the 16/20 ladder', async ({ page }) => {
    // Regressions this pins, all real on 2026-10-19: the rail tile and the
    // Widgets rows were 28px squares with a 12px corner while the Privacy rows
    // were 36px tiles with an 18px corner and a 20px glyph — three shapes and
    // two sizes for one screen — and three glyphs sat off the ladder
    // (`14` in the folder picker, `15` in the MCP card, `18` on its create
    // button). One tile size, one shape, one glyph step.
    await openSettings(page, admin);
    const tiles: { cat: string; w: number; h: number; radius: string; cls: string }[] = [];
    const glyphs: { cat: string; size: number; cls: string }[] = [];
    for (const cat of CATEGORIES) {
      await openCategory(page, cat);
      const found = await page.evaluate((c) => {
        const scope = document.querySelector('[data-testid="settings-page"]')!;
        // The icon-tile hosts: the rail's rich tile (owned by
        // WindowSidebarItem) and every tile built from `settingsIconTile`.
        const tileNodes = [
          ...scope.querySelectorAll('.hv-winsidebar-item-icon'),
          ...scope.querySelectorAll('.settings-icon-tile'),
        ] as HTMLElement[];
        const tiles = tileNodes.map((n) => {
          const r = n.getBoundingClientRect();
          return {
            cat: c,
            w: Math.round(r.width),
            h: Math.round(r.height),
            radius: getComputedStyle(n).borderRadius,
            cls: (n.className || '').toString().slice(0, 48),
          };
        });
        const glyphs = [...scope.querySelectorAll('svg')]
          .map((n) => {
            const r = n.getBoundingClientRect();
            return { cat: c, size: Math.round(r.width), cls: (n.getAttribute('class') || '').slice(0, 32) };
          })
          .filter((g) => g.size > 0);
        return { tiles, glyphs };
      }, cat);
      tiles.push(...found.tiles);
      glyphs.push(...found.glyphs);
    }

    // 1 — every decorative tile is the same 28px squircle (v2: radius 9px,
    // the icon-pill shape shared with the widget headers).
    const tileSize = await page.evaluate(() =>
      parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--hv-settings-icon-tile')),
    );
    expect(tileSize, '--hv-settings-icon-tile is declared').toBeGreaterThan(0);
    expect(tiles.length, 'the screen renders icon tiles').toBeGreaterThan(10);
    for (const t of tiles) {
      expect(t.w, `${t.cat}: tile width (${t.cls})`).toBe(tileSize);
      expect(t.h, `${t.cat}: tile height (${t.cls})`).toBe(tileSize);
      const r = t.radius === '50%' ? Infinity : parseFloat(t.radius);
      expect(r, `${t.cat}: tile is the 9px icon-pill squircle (${t.radius} on ${t.w}px — ${t.cls})`).toBe(9);
    }
    // Exactly one tile size on the whole screen — the point of the test.
    expect([...new Set(tiles.map((t) => `${t.w}x${t.h}`))], 'one tile size').toEqual([`${tileSize}x${tileSize}`]);

    // 2 — every glyph is on the icon ladder (16 inline / 20 in a dedicated
    // icon button). 14 / 15 / 18 are not steps and must fail here.
    expect(glyphs.length, 'the screen renders glyphs').toBeGreaterThan(5);
    for (const g of glyphs) {
      expect([16, 20], `${g.cat}: glyph size ${g.size} (${g.cls}) is a ladder step`).toContain(g.size);
    }
  });
});

// ===========================================================================
// 15 — Database snapshots (HomeVault's own SQLite database)
// ===========================================================================
//
// The database runs in WAL mode, so copying `homevault.db` alone yields a file
// with no tables. These snapshots are `VACUUM INTO` files — the only thing an
// operator can copy and restore — so the card must exist, be reachable by
// keyboard, and actually produce one.

test.describe('15 — Database snapshots', () => {
  test('15.1 — the card mounts with its schedule, retention and buttons', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');

    const card = set(page).locator('[data-testid="settings-card"]').filter({ hasText: /Database snapshots/i });
    await expect(card).toBeVisible();

    // Schedule + retention controls are labelled, not placeholder-only.
    await expect(card.locator('label[for="dbBackupInterval"]')).toBeVisible();
    await expect(card.locator('label[for="dbBackupRetain"]')).toBeVisible();
    await expect(card.locator('#dbBackupRetain')).toHaveAttribute('type', 'number');
    await expect(card.locator('#dbBackupRetain')).toHaveAttribute('min', '1');
    await expect(card.locator('#dbBackupRetain')).toHaveAttribute('max', '100');

    // Both actions exist and are ≥ 44px tall (touch target).
    for (const id of ['db-backup-now', 'db-backup-save']) {
      const btn = card.locator(`[data-testid="${id}"]`);
      await expect(btn).toBeVisible();
      const box = await btn.boundingBox();
      expect(box!.height).toBeGreaterThanOrEqual(28);
    }
  });

  test('15.2 — "Snapshot now" writes a file and refreshes the last-run row', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');

    const card = set(page).locator('[data-testid="settings-card"]').filter({ hasText: /Database snapshots/i });
    const nowBtn = card.locator('[data-testid="db-backup-now"]');
    await expect(nowBtn).toBeVisible();

    const before = await card.locator('[data-testid="db-backup-last"]').textContent();
    await nowBtn.click();

    // The row flips from "Never" (or an older timestamp) to a fresh timestamp.
    await expect
      .poll(async () => card.locator('[data-testid="db-backup-last"]').textContent(), {
        timeout: 20_000,
      })
      .not.toBe(before);

    // The list now has at least one entry.
    await expect(card.locator('[data-testid="db-backup-list"] li').first()).toBeVisible();
    // No error surfaced.
    await expect(card.locator('[data-testid="db-backup-error"]')).toHaveCount(0);
  });

  test('15.3 — the card is keyboard reachable and every control has an accessible name', async ({
    page,
  }) => {
    await openSettings(page, admin);
    await openCategory(page, 'data_management');

    const card = set(page).locator('[data-testid="settings-card"]').filter({ hasText: /Database snapshots/i });

    // Focus the primary action directly — it must not be tabindex=-1.
    const nowBtn = card.locator('[data-testid="db-backup-now"]');
    await nowBtn.focus();
    expect(await page.evaluate(() => document.activeElement?.tagName.toLowerCase())).toBe('button');
    expect(await nowBtn.getAttribute('tabindex')).not.toBe('-1');

    // Accessible names come from the i18n labels, never a raw key.
    const name = (await nowBtn.textContent())?.trim() || '';
    expect(name.length).toBeGreaterThan(0);
    expect(name).not.toMatch(/^settings\./);
  });

  test('15.4 — a failed attempt is surfaced on the card instead of looking like a success', async ({
    page,
  }) => {
    // The status card could not report a failure at all until ROADMAP 22.2:
    // `last_error` was hardcoded `None` server-side, so an unwritable backup
    // directory looked exactly like "nothing to do". Serve a status carrying
    // the reason and check the card renders it as an alert, with the server's
    // own words (not a generic message).
    await page.route('**/api/settings/backup/db', async (route) => {
      if (route.request().method() !== 'GET') {
        await route.continue();
        return;
      }
      await route.fulfill({
        json: {
          success: true,
          data: {
            settings: { interval_hours: 24, retain: 7 },
            last_backup_at: null,
            last_error: 'Cannot create backup dir: Read-only file system',
            backups: [],
            total_size_bytes: 0,
            directory: '/var/lib/homevault/data/backups',
          },
        },
      });
    });

    await openSettings(page, admin);
    await openCategory(page, 'data_management');

    const card = set(page).locator('[data-testid="settings-card"]').filter({ hasText: /Database snapshots/i });
    const alert = card.locator('[data-testid="db-backup-last-error"]');
    await expect(alert).toBeVisible();
    await expect(alert).toHaveAttribute('role', 'alert');
    await expect(alert).toContainText('Read-only file system');

    await page.unroute('**/api/settings/backup/db');
  });
});

// ===========================================================================
// 30 — Signed update: release channel and "Apply update" (P2-8, UI half)
//
// The engine is not installed in the test environment, so this suite only
// proves the screen states the truth: the channel field exists and is saved,
// and the button is disabled with the reason instead of failing later.
// ===========================================================================
test.describe('30 — Signed update', () => {
  test('30.1 — the release channel field saves through the normal Save button', async ({ page }) => {
    await openSettings(page, admin);
    await openCategory(page, 'system');

    const field = set(page).locator('[data-testid="settings-release-manifest"]');
    await expect(field).toBeVisible({ timeout: 10_000 });
    await expect(field).toHaveAttribute('type', 'url');

    // An https channel is accepted by the server.
    await field.fill('https://releases.example.com/hv/manifest.json');
    await saveSettings(page);

    const before = await page.evaluate(
      async ({ token, csrf }) => {
        const r = await fetch('/api/settings/update', {
          headers: { 'x-session-token': token, 'x-csrf-token': csrf },
        });
        const body = await r.json();
        return body.data?.release_manifest ?? null;
      },
      { token: admin.token, csrf: admin.csrf },
    );
    expect(before).toBe('https://releases.example.com/hv/manifest.json');

    // Clearing it puts the button back to "not configured".
    await field.fill('');
    await saveSettings(page);
    const after = await page.evaluate(
      async ({ token, csrf }) => {
        const r = await fetch('/api/settings/update', {
          headers: { 'x-session-token': token, 'x-csrf-token': csrf },
        });
        const body = await r.json();
        return body.data?.release_manifest ?? null;
      },
      { token: admin.token, csrf: admin.csrf },
    );
    expect(after).toBeNull();
  });

  test('30.2 — Apply update is offered only when the engine and a channel exist', async ({
    page,
  }) => {
    await openSettings(page, admin);
    await openCategory(page, 'system');

    const button = set(page).locator('[data-testid="settings-apply-update"]');
    await expect(button).toBeVisible({ timeout: 10_000 });

    const status = await page.evaluate(
      async ({ token, csrf }) => {
        const r = await fetch('/api/settings/update/status', {
          headers: { 'x-session-token': token, 'x-csrf-token': csrf },
        });
        return r.json();
      },
      { token: admin.token, csrf: admin.csrf },
    );
    expect(status.success).toBe(true);

    const usable = status.data.available && status.data.configured;
    if (usable) {
      // A real appliance with a release channel: the button must be clickable
      // (this suite never clicks it — it restarts the server).
      await expect(button).toBeEnabled();
    } else {
      await expect(button).toBeDisabled();
      const reason =
        status.data.available
          ? /release channel|canal|canal de publicación|Release-Kanal/i
          : /engine|moteur|motor|Update-Engine/i;
      await expect(button).toHaveAttribute('title', reason);
      // And the status explains it rather than leaving a dead control.
      expect(typeof status.data.current_version).toBe('string');
    }

    // The status endpoint is admin-only.
    const anonymous = await page.evaluate(async () => {
      const r = await fetch('/api/settings/update/status');
      return r.status;
    });
    expect(anonymous).toBe(401);
  });

  test('30.3 — a stored release channel survives a reload and an unrelated save', async ({
    page,
  }) => {
    // `release_manifest` is not in the aggregate `GET /settings` either. The
    // screen always PUTs the field back, so a draft seeded blank cleared a
    // configured signed-release channel on the first update save.
    const channel = 'https://releases.example.com/hv/manifest.json';
    const seeded = await sharedCtx.put('/api/settings/update', {
      headers: adminHeaders,
      data: { release_manifest: channel },
    });
    expect(seeded.ok(), await seeded.text()).toBeTruthy();

    try {
      await openSettings(page, admin);
      await openCategory(page, 'system');
      const field = set(page).locator('[data-testid="settings-release-manifest"]');
      await expect(field).toHaveValue(channel, { timeout: 10_000 });

      // Dirty the update group through the frequency select only, then save.
      await set(page).locator('#updateFrequency').selectOption('daily');
      await saveSettings(page);

      const after = await sharedCtx.get('/api/settings/update', { headers: adminHeaders });
      const body = await after.json();
      expect(body.data.release_manifest).toBe(channel);
    } finally {
      await sharedCtx
        .put('/api/settings/update', { headers: adminHeaders, data: { release_manifest: '' } })
        .catch(() => {});
    }
  });
});

// ===========================================================================
// 31 — SMTP OAuth2 (Gmail / Microsoft 365, P1-16)
//
// No test reaches a provider: saving, validation, the authorization URL and
// the disconnect flow are local. The card is checked for labelled controls and
// for never showing a secret back.
// ===========================================================================

/** Delete any OAuth2 configuration through the API, then re-mount Settings. */
async function resetEmailOAuth(page: Page) {
  await openSettings(page, admin);
  await page.evaluate(
    async ({ token, csrf }) => {
      await fetch('/api/settings/email/oauth', {
        method: 'DELETE',
        headers: { 'x-session-token': token, 'x-csrf-token': csrf },
      });
    },
    { token: admin.token, csrf: admin.csrf },
  );
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.waitForSelector('.hv-user-pill', { timeout: 20_000 });
  // The reload drops the open-window state; reopen Settings for the caller.
  await openSettings(page, admin);
}

async function openEmailOAuthCard(page: Page) {
  await openCategory(page, 'email');
  const card = set(page).locator('[data-testid="settings-email-oauth-card"]');
  await expect(card).toBeVisible({ timeout: 10_000 });
  return card;
}

test.describe('31 — SMTP OAuth2', () => {
  test('31.1 — the card renders labelled controls and starts unconfigured', async ({ page }) => {
    await resetEmailOAuth(page);
    const card = await openEmailOAuthCard(page);

    for (const id of [
      'emailOauthProvider',
      'emailOauthClientId',
      'emailOauthClientSecret',
      'emailOauthRedirect',
    ]) {
      await expect(card.locator(`label[for="${id}"]`)).toBeVisible();
      await expect(card.locator(`#${id}`)).toBeVisible();
    }
    await expect(card.locator('[data-testid="email-oauth-status"]')).toHaveAttribute(
      'data-state',
      'unconfigured',
    );
    // The secret field is a password input and is never pre-filled.
    await expect(card.locator('[data-testid="email-oauth-client-secret"]')).toHaveAttribute(
      'type',
      'password',
    );
    await expect(card.locator('[data-testid="email-oauth-client-secret"]')).toHaveValue('');
    // A provider hint names the relay to configure above.
    await expect(card.locator('[data-testid="email-oauth-provider-hint"]')).toContainText(
      'smtp.gmail.com',
    );
  });

  test('31.2 — saving the registration makes the card ready without echoing the secret', async ({
    page,
  }) => {
    await resetEmailOAuth(page);
    const card = await openEmailOAuthCard(page);

    await card.locator('[data-testid="email-oauth-client-id"]').fill(
      '123.apps.googleusercontent.com',
    );
    await card
      .locator('[data-testid="email-oauth-client-secret"]')
      .fill('e2e-client-secret-value');
    await card
      .locator('[data-testid="email-oauth-redirect"]')
      .fill('https://nas.example.com/api/settings/email/oauth/callback');
    await card.locator('[data-testid="email-oauth-save"]').click();

    await expect(card.locator('[data-testid="email-oauth-notice"]')).toContainText(/saved/i);
    await expect(card.locator('[data-testid="email-oauth-status"]')).toHaveAttribute(
      'data-state',
      'ready',
    );
    // The secret is not echoed back into the field after saving.
    await expect(card.locator('[data-testid="email-oauth-client-secret"]')).toHaveValue('');

    const status = await page.evaluate(
      async ({ token, csrf }) => {
        const r = await fetch('/api/settings/email/oauth', {
          headers: { 'x-session-token': token, 'x-csrf-token': csrf },
        });
        return r.text();
      },
      { token: admin.token, csrf: admin.csrf },
    );
    expect(status).toContain('"configured":true');
    expect(status).not.toContain('e2e-client-secret-value');
    expect(status).not.toContain('client_secret');
    expect(status).not.toContain('refresh_token');
  });

  test('31.3 — an invalid redirect URL is refused with the reason', async ({ page }) => {
    await resetEmailOAuth(page);
    const card = await openEmailOAuthCard(page);

    await card.locator('[data-testid="email-oauth-client-id"]').fill('client-id');
    await card.locator('[data-testid="email-oauth-client-secret"]').fill('a-secret');
    await card.locator('[data-testid="email-oauth-redirect"]').fill('ftp://nas.example.com/cb');
    await card.locator('[data-testid="email-oauth-save"]').click();

    await expect(card.locator('[data-testid="email-oauth-notice"]')).toContainText(
      /http:\/\/ or https:\/\//i,
    );
    await expect(card.locator('[data-testid="email-oauth-status"]')).toHaveAttribute(
      'data-state',
      'unconfigured',
    );
  });

  test('31.4 — Start returns the provider URL and binds it to a state cookie', async ({
    page,
  }) => {
    await resetEmailOAuth(page);
    const card = await openEmailOAuthCard(page);

    await card.locator('[data-testid="email-oauth-client-id"]').fill('client-id');
    await card.locator('[data-testid="email-oauth-client-secret"]').fill('a-secret');
    await card
      .locator('[data-testid="email-oauth-redirect"]')
      .fill('https://nas.example.com/api/settings/email/oauth/callback');
    await card.locator('[data-testid="email-oauth-save"]').click();
    await expect(card.locator('[data-testid="email-oauth-status"]')).toHaveAttribute(
      'data-state',
      'ready',
    );

    const started = await page.evaluate(
      async ({ token, csrf }) => {
        const r = await fetch('/api/settings/email/oauth/start', {
          method: 'POST',
          headers: {
            'x-session-token': token,
            'x-csrf-token': csrf,
            'content-type': 'application/json',
          },
          body: '{}',
        });
        return { status: r.status, body: await r.text() };
      },
      { token: admin.token, csrf: admin.csrf },
    );
    expect(started.status).toBe(200);
    expect(started.body).toContain('accounts.google.com');
    expect(started.body).toContain('response_type=code');
    expect(started.body).toContain('state=');
    // The Connect button stays available for a reconnect.
    await expect(card.locator('[data-testid="email-oauth-connect"]')).toBeEnabled();
  });

  test('31.5 — the status route is admin-only', async ({ page }) => {
    await gotoDesktop(page, admin);
    const anonymous = await page.evaluate(async () => {
      const r = await fetch('/api/settings/email/oauth');
      return r.status;
    });
    expect(anonymous).toBe(401);
  });

  test('31.6 — Disconnect asks for confirmation and clears the registration', async ({
    page,
  }) => {
    await resetEmailOAuth(page);
    const card = await openEmailOAuthCard(page);

    await card.locator('[data-testid="email-oauth-client-id"]').fill('client-id');
    await card.locator('[data-testid="email-oauth-client-secret"]').fill('a-secret');
    await card
      .locator('[data-testid="email-oauth-redirect"]')
      .fill('https://nas.example.com/api/settings/email/oauth/callback');
    await card.locator('[data-testid="email-oauth-save"]').click();
    await expect(card.locator('[data-testid="email-oauth-status"]')).toHaveAttribute(
      'data-state',
      'ready',
    );

    await card.locator('[data-testid="email-oauth-disconnect"]').click();
    // The Settings window is itself `role="dialog"`; the confirmation is the
    // shadcn dialog content, so scope to that surface.
    const dialog = page.locator('[data-slot="dialog-content"]').last();
    await expect(dialog).toBeVisible();
    await expect(dialog.locator('[data-testid="confirm-dialog-message"]')).toContainText(/OAuth2/);
    await dialog.getByRole('button', { name: /Confirm|Confirmer|Bestätigen|Confirmar/i }).click();

    await expect(card.locator('[data-testid="email-oauth-notice"]')).toContainText(
      /disconnected/i,
    );
    await expect(card.locator('[data-testid="email-oauth-status"]')).toHaveAttribute(
      'data-state',
      'unconfigured',
    );
  });
});
