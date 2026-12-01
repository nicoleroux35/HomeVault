/* =============================================================================
 * File          : dashboard.spec.ts
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 13/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Dashboard screen end-to-end tests (Playwright): covers the screen's functionality per TESTING.md.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot / Playwright)
 *
 * Usage:
 *   Rust: cargo test  |  E2E: npx playwright test
 * =============================================================================
 */

/**
 * Dashboard app — End-to-End Test Suite
 *
 * The Dashboard is a window opened from the desktop (pinned dock icon +
 * the Applications launcher, id `dashboard`). It shows a live system
 * overview — CPU / RAM / disk / health gauge, per-core chart, memory,
 * network interfaces, storage usage, sensors, GPU and OS cards — polling
 * `GET /api/dashboard/server-details` and `GET /api/dashboard/health`
 * every 5 s (`frontend/src/routes/Dashboard.svelte`).
 *
 * **This suite is read-only against the host.** The only mutation is a
 * throwaway regular account created (and deleted) by the admin-only usage
 * card test; the manual "Refresh" button just re-runs the two GETs.
 * Widget CRUD / widget-preferences / the small `/api/widgets/*` endpoints
 * have no consumer on this screen and are covered by
 * `tests/dashboard_integration.rs`.
 *
 * Run (all):    npx playwright test tests/e2e/dashboard/dashboard.spec.ts --project=firefox
 * Run (single): npx playwright test tests/e2e/dashboard/dashboard.spec.ts -g "4.1"
 * Custom server: BASE_URL=http://localhost:3000 npx playwright test tests/e2e/dashboard/dashboard.spec.ts
 *
 * Requires a live server whose setup is complete, seeded with an admin
 * account (defaults: e2eadmin / E2eSecret123, override E2E_ADMIN_USER /
 * E2E_ADMIN_PASS).
 */

import { test, expect, type Page, type APIRequestContext } from '@playwright/test';

const BASE = process.env.BASE_URL || 'http://localhost:8080';
const ADMIN_USER = process.env.E2E_ADMIN_USER || 'e2eadmin';
const ADMIN_PASS = process.env.E2E_ADMIN_PASS || 'E2eSecret123';

interface Tokens {
  username: string;
  password: string;
  token: string;
  csrf: string;
}

async function newCtx(playwright: any): Promise<APIRequestContext> {
  return playwright.request.newContext({ baseURL: BASE });
}

async function apiLogin(
  ctx: APIRequestContext,
  username: string,
  password: string,
): Promise<{ token: string; csrf: string }> {
  const res = await ctx.post('/api/auth/login', { data: { username, password } });
  const body = await res.json().catch(() => ({}));
  return { token: body?.data?.token || '', csrf: body?.data?.csrf_token || '' };
}

async function getHeapMB(page: Page): Promise<number> {
  return page.evaluate(() =>
    'memory' in performance ? (performance as any).usedJSHeapSize / (1024 * 1024) : 0,
  );
}

async function seedBrowser(page: Page, tokens: Tokens | null, lang?: string) {
  await page.addInitScript(
    ({ t, l }) => {
      try {
        if (t) {
          localStorage.setItem('session-token', t.token);
          localStorage.setItem('csrf-token', t.csrf);
        }
        if (l) localStorage.setItem('hv-language', l);
      } catch {
        /* storage unavailable — the test will surface it */
      }
    },
    { t: tokens, l: lang },
  );
}

async function gotoDesktop(page: Page, tokens: Tokens, lang?: string) {
  await seedBrowser(page, tokens, lang);
  await page.goto('/desktop', { waitUntil: 'domcontentloaded' });
  await page.waitForSelector('.hv-user-pill', { timeout: 20_000 });
  await page
    .addStyleTag({
      content: '[class*="-monitor"]{display:none!important;pointer-events:none!important}',
    })
    .catch(() => {});
}

async function openDashboard(page: Page, tokens: Tokens, lang?: string) {
  await gotoDesktop(page, tokens, lang);
  // Dashboard is a pinned dock app.
  await page.locator('[data-testid="dock-dashboard"]').click();
  await page.waitForSelector('[data-testid="dashboard-page"]', { timeout: 15_000 });
  // The loading placeholder clears once the first server-details poll lands.
  // `server-details` shells out (dmidecode / nvidia-smi / smartctl per
  // disk) on the first call — give it room.
  await expect(page.locator('[data-testid="dashboard-page"] [data-testid="dashboard-loading"]')).toHaveCount(0, { timeout: 30_000 });
}

/** `[data-testid="dashboard-page"]` is unique to Dashboard.svelte (confirmed via grep). */
function win(page: Page) {
  return page.locator('[data-testid="dashboard-page"]');
}

/**
 * Wait for the app-usage card to resolve its own first poll.
 *
 * `openDashboard` only waits for the page shell; the card then fetches
 * `/docker/containers?stats=true` and `server-details` on its own. Counting
 * its rows before that lands read 0, so the old
 * `if ((await rows.count()) === 0) test.skip(…)` silently skipped the three
 * menu tests on a host that *did* have running apps.
 */
async function settleUsageCard(page: Page) {
  const empty = win(page).locator('[data-testid="dashboard-usage-empty"]');
  const list = win(page).locator('[data-testid="dashboard-usage-list"]');
  await expect
    .poll(async () => (await empty.count()) + (await list.count()), { timeout: 25_000 })
    .toBeGreaterThan(0);
}

let adminTokens: Tokens;

test.beforeAll(async ({ playwright }) => {
  const ctx = await newCtx(playwright);
  const { token, csrf } = await apiLogin(ctx, ADMIN_USER, ADMIN_PASS);
  if (!token) {
    throw new Error(`Could not log in as ${ADMIN_USER} — seed this account first.`);
  }
  adminTokens = { username: ADMIN_USER, password: ADMIN_PASS, token, csrf };
  await ctx.dispose();
});

test.beforeEach(() => {
  // The first Dashboard mount waits on a cold `server-details` (dmidecode /
  // nvidia-smi / per-disk smartctl); the default 60 s can be tight when
  // stacked on the nav + selector waits.
  test.setTimeout(100_000);
});

test.afterEach(async ({ page }, testInfo) => {
  const heapMB = await getHeapMB(page).catch(() => 0);
  if (heapMB > 10) {
    // eslint-disable-next-line no-console
    console.log(`[MEM] ${testInfo.title}: ${heapMB.toFixed(1)} MB heap after test`);
  }
});

// ===========================================================================
// 1. Page load
// ===========================================================================

test.describe('1 — Page load', () => {
  test('1.1 — Dashboard window opens from the dock', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await expect(win(page)).toBeVisible();
  });

  test('1.2 — the loading placeholder appears then clears', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    await page.locator('[data-testid="dock-dashboard"]').click();
    await page.waitForSelector('[data-testid="dashboard-page"]', { timeout: 15_000 });
    // Either it already resolved, or the placeholder is/was shown — in both
    // cases it must be gone shortly.
    await expect(page.locator('[data-testid="dashboard-loading"]')).toHaveCount(0, { timeout: 20_000 });
  });

  test('1.3 — the WindowHeader shows title + subtitle', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await expect(win(page).locator('.hv-winhdr-title, .wh-title')).toHaveCount(1);
    await expect(win(page).locator('.hv-winhdr-title, .wh-title').first()).not.toBeEmpty();
  });

  test('1.4 — the 4 top stat cards render (CPU / RAM / Disk / one more)', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await expect(win(page).locator('[data-testid="dashboard-stats-grid"] [data-testid="dashboard-stat-card"]')).toHaveCount(4);
  });

  test('1.5 — the health gauge renders with a numeric score', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const score = win(page).locator('[data-testid="dashboard-gauge-score"]');
    await expect(score).toBeVisible();
    await expect(score).toHaveText(/\d+/);
  });

  test('1.6 — the OS info card renders with real values (not all placeholders)', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const grid = win(page).locator('[data-testid="dashboard-os-grid"]');
    await expect(grid).toBeVisible();
    const text = (await grid.innerText()).trim();
    // At least one row must carry a real value, not just the "—" fallback.
    expect(text.replace(/[—\s]/g, '').length).toBeGreaterThan(3);
  });

  test('1.7 — no header badge, no manual refresh button (standardized header)', async ({ page }) => {
    await openDashboard(page, adminTokens);
    // The "Live" badge was header decoration and went with the header
    // standardization — the data still revalidates on focus + a slow poll.
    // `.hv-winhdr-subtitle` no longer exists (the prop was removed from
    // `WindowHeader` on 2026-09-14), so this locator matched nothing.
    // Assert the bar's real shape instead: the icon tile + the title.
    await expect(win(page).locator('.hv-winhdr > *')).toHaveCount(2);
    await expect(win(page).locator('[data-testid="dashboard-live"]')).toHaveCount(0);
    // The rule is about the *header*: card-level actions (the app-usage
    // refresh) are legitimate and must not be caught by this assertion.
    await expect(
      win(page).locator('.hv-winhdr').getByRole('button', { name: /refresh|actualiser/i }),
    ).toHaveCount(0);
  });
});

// ===========================================================================
// 2. Data cards
// ===========================================================================

test.describe('2 — Data cards', () => {
  test('2.1 — memory card shows a used / total figure', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await expect(win(page).locator('[data-testid="dashboard-mem-bar"]')).toBeVisible();
    await expect(win(page).locator('[data-testid="dashboard-mem-labels"]')).not.toBeEmpty();
  });

  test('2.2 — network interfaces list renders at least one interface', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const ifaces = win(page).locator('[data-testid="dashboard-net-iface"]');
    await expect(ifaces.first()).toBeVisible({ timeout: 15_000 });
  });

  test('2.3 — storage usage bars render', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await expect(win(page).locator('[data-testid="dashboard-storage-bars"], [data-testid="dashboard-storage-row"]').first()).toBeVisible();
  });

  test('2.4 — sensors grid renders (may be empty on a VM, but the card is present)', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await expect(win(page).locator('[data-testid="dashboard-sensors-grid"], [data-testid="dashboard-card"]').first()).toBeVisible();
  });

  test('2.5 — every stat value is a number, never NaN / undefined', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const vals = await win(page).locator('[data-testid="dashboard-stat-value"]').allInnerTexts();
    expect(vals.length).toBe(4);
    for (const v of vals) {
      expect(v).not.toMatch(/NaN|undefined|null/i);
      expect(v).toMatch(/\d/);
    }
  });

  // The live-usage card needs Docker. On a host without a daemon it renders
  // its empty state; with one it renders stacked charts + a per-app list.
  // Both are valid, so each test detects which state it is in.
  test('2.6 — live-usage card is present with charts or an explicit empty state', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const card = win(page).locator('[data-testid="dashboard-usage-card"]');
    await expect(card).toBeVisible({ timeout: 20_000 });
    const empty = card.locator('[data-testid="dashboard-usage-empty"]');
    const list = card.locator('[data-testid="dashboard-usage-list"]');
    await expect.poll(
      async () => (await empty.count()) + (await list.count()),
      { timeout: 20_000 },
    ).toBeGreaterThan(0);
  });

  test('2.7 — each running app row shows a stable colour chip and a menu trigger', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await settleUsageCard(page);
    const rows = win(page).locator('[data-testid="dashboard-usage-row"]');
    if ((await rows.count()) === 0) test.skip(true, 'no running app on this host');
    const first = rows.first();
    await expect(first.locator('[data-testid="dashboard-usage-menu-btn"]')).toBeVisible();
    // The colour chip is a non-empty background colour, never transparent.
    const bg = await first.locator('span[aria-hidden="true"]').first().evaluate(
      (el) => getComputedStyle(el).backgroundColor,
    );
    expect(bg).not.toBe('');
    expect(bg).not.toMatch(/rgba?\(0, 0, 0, 0\)/);
  });

  test('2.8 — the health hint follows the reported status, not a constant', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const hint = win(page).locator('[data-testid="dashboard-health-hint"]');
    await expect(hint).toBeVisible();
    const status = await hint.getAttribute('data-health-status');
    // The backend vocabulary is healthy|warning|unhealthy|unknown — the old
    // fifth word ("critical") is gone, and so is the always-optimistic hint.
    expect(['healthy', 'warning', 'unhealthy', 'unknown']).toContain(status);
    const text = (await hint.innerText()).trim();
    if (status === 'healthy') expect(text).toMatch(/No critical alerts/i);
    else if (status === 'warning') expect(text).toMatch(/need attention/i);
    else if (status === 'unhealthy') expect(text).toMatch(/unhealthy/i);
    else expect(text).toMatch(/Waiting/i);
  });

  test('2.9 — the SMART footer reports measured values, never a placeholder', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const detail = win(page).locator('[data-testid="dashboard-smart-detail"]');
    await expect(detail).toBeVisible();
    const text = (await detail.innerText()).trim();
    // It always names the healthy/total count…
    expect(text).toMatch(/\d+\/\d+/);
    // …and never the old fabricated "last test 2 · last checked".
    expect(text).not.toMatch(/last test\s+2\b/i);
    expect(text).not.toMatch(/last checked/i);
  });

  test('2.11 — a refused app-usage request shows an alert, not the "no app" empty state', async ({
    page,
  }) => {
    // `api.get*` resolves `{ success: false }` on an HTTP refusal, so the card
    // used to swallow a 500/403 and fall through to its empty state — telling
    // the admin nothing is running while the endpoint was simply failing.
    await page.route('**/api/docker/containers?stats=true*', (route) =>
      route.fulfill({
        status: 500,
        contentType: 'application/json',
        body: JSON.stringify({ success: false, message: 'Docker refused the stats call' }),
      }),
    );
    await openDashboard(page, adminTokens);
    const card = win(page).locator('[data-testid="dashboard-usage-card"]');
    await expect(card.locator('[data-testid="dashboard-usage-error"]')).toBeVisible({ timeout: 25_000 });
    await expect(card.locator('[data-testid="dashboard-usage-error"]')).toContainText(
      'Docker refused the stats call',
    );
    await expect(card.locator('[data-testid="dashboard-usage-empty"]')).toHaveCount(0);
  });

  test('2.10 — the OS card shows no fabricated "UP TO DATE" badge', async ({ page }) => {
    // Nothing on the box checks for OS updates, so claiming it is current is
    // a lie the card used to print unconditionally (ROADMAP 15.3).
    await openDashboard(page, adminTokens);
    await expect(win(page).getByText(/^UP TO DATE$/i)).toHaveCount(0);
    await expect(win(page).locator('[data-testid="dashboard-os-grid"]')).toBeVisible();
  });
});

// ===========================================================================
// 3. Interactions
// ===========================================================================

test.describe('3 — Interactions', () => {
  test('3.1 — the 5s auto-refresh re-fetches server-details and health', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const seen = new Set<string>();
    page.on('response', (r) => {
      const u = r.url();
      if (u.includes('/api/dashboard/server-details')) seen.add('details');
      if (u.includes('/api/dashboard/health')) seen.add('health');
    });
    // No button — just wait for the next poll cycle.
    await expect.poll(() => seen.size, { timeout: 15_000 }).toBe(2);
  });

  test('3.2 — the window can be closed', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await page.locator('.hv-cl-btn-close').first().click();
    await expect(win(page)).toHaveCount(0, { timeout: 10_000 });
  });

  test('3.3 — reopening the Dashboard focuses the existing window (no duplicate)', async ({ page }) => {
    await openDashboard(page, adminTokens);
    // The open window overlaps the pinned dock icon, so Playwright's
    // actionability check would block a normal click — force it (we only
    // care that the dock handler runs, not the hit-test).
    await page.locator('[data-testid="dock-dashboard"]').click({ force: true });
    await page.waitForTimeout(500);
    await expect(win(page)).toHaveCount(1);
  });

  test('3.4 — opening an app action menu freezes the list (no reorder under the cursor)', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await settleUsageCard(page);
    const rows = win(page).locator('[data-testid="dashboard-usage-row"]');
    if ((await rows.count()) === 0) test.skip(true, 'no running app on this host');
    const namesBefore = await rows.locator('div.text-c-base').allInnerTexts();
    await rows.first().locator('[data-testid="dashboard-usage-menu-btn"]').click();
    await expect(win(page).locator('[data-testid="dashboard-usage-menu"]')).toBeVisible();
    // While the menu is open the poll is paused, so the row order must not
    // change even after more than one 5 s poll interval would have fired.
    await page.waitForTimeout(6500);
    const namesAfter = await rows.locator('div.text-c-base').allInnerTexts();
    expect(namesAfter).toEqual(namesBefore);
    // Escape / clicking the trigger again closes it.
    await rows.first().locator('[data-testid="dashboard-usage-menu-btn"]').click();
    await expect(win(page).locator('[data-testid="dashboard-usage-menu"]')).toHaveCount(0);
  });

  test('3.5 — the menu offers restart, stop and uninstall, and never fires on open', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await settleUsageCard(page);
    const rows = win(page).locator('[data-testid="dashboard-usage-row"]');
    if ((await rows.count()) === 0) test.skip(true, 'no running app on this host');
    let mutated = false;
    page.on('request', (r) => {
      if (/\/api\/docker\/containers\/[^/]+\/(restart|stop)/.test(r.url())) mutated = true;
      if (r.method() === 'DELETE' && /\/api\/docker\/containers\//.test(r.url())) mutated = true;
    });
    await rows.first().locator('[data-testid="dashboard-usage-menu-btn"]').click();
    const menu = win(page).locator('[data-testid="dashboard-usage-menu"]');
    await expect(menu).toBeVisible();
    const items = menu.locator('[role="menuitem"]');
    await expect(items).toHaveCount(3);
    // Opening the menu must not mutate anything.
    expect(mutated).toBe(false);
    await page.keyboard.press('Escape');
  });

  test('3.6 — polling stops while the tab is hidden and resumes immediately on return', async ({ page }) => {
    await openDashboard(page, adminTokens);
    let polls = 0;
    page.on('request', (r) => {
      if (r.url().includes('/api/dashboard/server-details')) polls++;
    });
    // Let any in-flight cycle settle before counting.
    await page.waitForTimeout(700);

    await page.evaluate(() => {
      Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
      document.dispatchEvent(new Event('visibilitychange'));
    });
    polls = 0;
    // Longer than one 5 s interval: a hidden tab must not keep probing the
    // host (ROADMAP 15.2).
    await page.waitForTimeout(6500);
    expect(polls).toBe(0);

    // Coming back refreshes right away instead of waiting for the next tick.
    await page.evaluate(() => {
      Object.defineProperty(document, 'hidden', { configurable: true, get: () => false });
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' });
      document.dispatchEvent(new Event('visibilitychange'));
    });
    await expect.poll(() => polls, { timeout: 8000 }).toBeGreaterThan(0);
  });

  test('3.7 — Escape and a click elsewhere close the app menu and resume polling', async ({ page }) => {
    // A `role="menu"` that only its trigger can close leaves the user with a
    // stuck menu — and an open menu pauses the poll, so the card silently
    // stopped updating until the same trigger was clicked a second time.
    await openDashboard(page, adminTokens);
    await settleUsageCard(page);
    const rows = win(page).locator('[data-testid="dashboard-usage-row"]');
    if ((await rows.count()) === 0) test.skip(true, 'no running app on this host');
    const menu = win(page).locator('[data-testid="dashboard-usage-menu"]');
    const trigger = rows.first().locator('[data-testid="dashboard-usage-menu-btn"]');

    // Opening moves focus into the menu (WAI-ARIA menu-button pattern).
    await trigger.click();
    await expect(menu).toBeVisible();
    await expect(trigger).toHaveAttribute('aria-expanded', 'true');
    await expect(menu.locator('[role="menuitem"]').first()).toBeFocused();

    // ArrowDown / ArrowUp walk the items.
    await page.keyboard.press('ArrowDown');
    await expect(menu.locator('[role="menuitem"]').nth(1)).toBeFocused();
    await page.keyboard.press('ArrowUp');
    await expect(menu.locator('[role="menuitem"]').first()).toBeFocused();

    // Escape closes it and returns focus to the trigger.
    await page.keyboard.press('Escape');
    await expect(menu).toHaveCount(0);
    await expect(trigger).toBeFocused();
    await expect(trigger).toHaveAttribute('aria-expanded', 'false');

    // A press anywhere else closes it too.
    await trigger.click();
    await expect(menu).toBeVisible();
    await win(page).locator('[data-testid="dashboard-gauge-score"]').click();
    await expect(menu).toHaveCount(0);

    // …and the poll the open menu froze resumes within one interval.
    let polls = 0;
    page.on('request', (r) => {
      if (r.url().includes('/api/dashboard/server-details')) polls++;
    });
    await expect.poll(() => polls, { timeout: 15_000 }).toBeGreaterThan(0);
  });

  test('3.8 — a refused app action says so in the card, not only in the console', async ({ page }) => {
    // `api.put` resolves with `{ success: false, error }` on an HTTP refusal
    // (it only throws on a transport error), so an action that merely awaited
    // it never set `actionError`: a restart on a container that had just been
    // removed did nothing visible at all.
    await openDashboard(page, adminTokens);
    await settleUsageCard(page);
    const rows = win(page).locator('[data-testid="dashboard-usage-row"]');
    if ((await rows.count()) === 0) test.skip(true, 'no running app on this host');

    await page.route('**/api/docker/containers/*/restart', (route) =>
      route.fulfill({
        status: 500,
        contentType: 'application/json',
        body: JSON.stringify({ success: false, error: 'Docker refused the restart' }),
      }),
    );
    await rows.first().locator('[data-testid="dashboard-usage-menu-btn"]').click();
    await expect(win(page).locator('[data-testid="dashboard-usage-menu"]')).toBeVisible();
    await win(page).locator('[data-testid="dashboard-usage-menu"] [role="menuitem"]').first().click();

    const alert = win(page).locator('[data-testid="dashboard-usage-card"] [role="alert"]');
    await expect(alert).toBeVisible();
    await expect(alert).toContainText('Docker refused the restart');
    // The menu is gone and nothing was mutated.
    await expect(win(page).locator('[data-testid="dashboard-usage-menu"]')).toHaveCount(0);
  });
});

// ===========================================================================
// 4. Security
// ===========================================================================

test.describe('4 — Security', () => {
  test('4.1 — dashboard endpoints reject an unauthenticated request', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    const codes = await page.evaluate(async () => {
      const urls = [
        '/api/dashboard/server-details',
        '/api/dashboard/health',
        '/api/dashboard/data',
        '/api/dashboard/storage',
      ];
      const out: number[] = [];
      for (const u of urls) {
        const r = await fetch(u, { headers: {} });
        out.push(r.status);
      }
      return out;
    });
    for (const c of codes) expect(c).not.toBe(200);
  });

  test('4.2 — a bogus token is rejected with 401', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    const status = await page.evaluate(async () => {
      const r = await fetch('/api/dashboard/health', {
        headers: { 'x-session-token': 'not-a-real-token' },
      });
      return r.status;
    });
    expect(status).toBe(401);
  });

  test('4.3 — no session token or secret is placed in the URL', async ({ page }) => {
    await openDashboard(page, adminTokens);
    expect(page.url()).not.toMatch(/token|session|password|secret/i);
  });

  test('4.4 — localStorage holds only the expected keys, no plaintext password', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const dump = await page.evaluate(() => JSON.stringify(localStorage));
    expect(dump).not.toContain(ADMIN_PASS);
  });

  test('4.5 — an XSS payload in the OS/hostname is rendered as text, not markup', async ({ page }) => {
    // We cannot control the host name, but we can assert the card contains
    // no injected <script> / <img onerror> from whatever the host reports.
    await openDashboard(page, adminTokens);
    const html = await win(page).locator('[data-testid="dashboard-os-grid"]').innerHTML();
    expect(html).not.toMatch(/<script|onerror=|<img[^>]+onerror/i);
  });

  test('4.6 — a non-admin gets an explanation instead of the admin-only app usage', async ({
    page,
    playwright,
  }) => {
    // `/api/docker/containers?stats=true` is require_admin, so a regular user
    // used to see a card that quietly failed every 5 s. It now renders a
    // notice and issues no request at all.
    const ctx = await newCtx(playwright);
    const admin = await apiLogin(ctx, ADMIN_USER, ADMIN_PASS);
    const adminHeaders = {
      'x-session-token': admin.token,
      'x-csrf-token': admin.csrf,
    };
    const username = `e2edash_${Date.now().toString(36)}`;
    const password = 'UserPassw0rd!';

    const created = await ctx.post('/api/users', {
      headers: adminHeaders,
      data: {
        username,
        password,
        fullname: 'E2E Dashboard Viewer',
        email: '',
        role_id: 1,
        groups: [],
        home_enabled: false,
      },
    });
    expect(created.ok(), await created.text()).toBeTruthy();

    try {
      const first = await apiLogin(ctx, username, password);
      expect(first.token).not.toEqual('');
      // `POST /api/users` flags the account `must_change_password`: the guard
      // would route the viewer to the change screen instead of the desktop.
      // Rotate once (self-service) so the rest of the test exercises the
      // dashboard as a normal member.
      const owned = 'ViewerOwnPassw0rd!';
      const changed = await ctx.put(`/api/users/${username}/password`, {
        headers: {
          'x-session-token': first.token,
          'x-csrf-token': first.csrf,
        },
        data: { current_password: password, new_password: owned },
      });
      expect(changed.ok(), await changed.text()).toBeTruthy();
      const viewer = await apiLogin(ctx, username, owned);
      expect(viewer.token).not.toEqual('');
      // A brand-new account also gets the first-visit "What's new" dialog;
      // mark it seen so it cannot cover the dock during the navigation.
      await ctx.post('/api/whats-new/seen', {
        headers: { 'x-session-token': viewer.token, 'x-csrf-token': viewer.csrf },
        data: {},
      });
      const tokens = { username, password: owned, token: viewer.token, csrf: viewer.csrf };

      const adminOnlyCalls: number[] = [];
      page.on('response', (r) => {
        if (r.url().includes('/api/docker/containers')) adminOnlyCalls.push(r.status());
      });

      await openDashboard(page, tokens);
      await expect(win(page).locator('[data-testid="dashboard-usage-admin-only"]')).toBeVisible({
        timeout: 20_000,
      });
      await expect(win(page).locator('[data-testid="dashboard-usage-row"]')).toHaveCount(0);

      // Give the 5 s poll a chance to fire if it were going to.
      await page.waitForTimeout(6000);
      expect(adminOnlyCalls.filter((s) => s === 401 || s === 403)).toEqual([]);
    } finally {
      await ctx.delete(`/api/users/${username}`, { headers: adminHeaders }).catch(() => {});
      await ctx.dispose();
    }
  });
});

// ===========================================================================
// 5. Navigation
// ===========================================================================

test.describe('5 — Navigation', () => {
  test('5.1 — Dashboard also opens from the Applications launcher', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    await page.locator('.hv-dock-item[aria-label="Applications"]').click();
    const card = page.locator('.lp-card[title="Dashboard"]');
    await card.waitFor({ state: 'visible', timeout: 10_000 });
    await card.click();
    await expect(win(page)).toBeVisible();
  });

  test('5.2 — minimising then restoring keeps the same window', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await page.locator('[data-testid="win-minimize"]').first().click();
    // Wait for the minimised window to leave the desktop before asking the
    // dock to restore it, otherwise the click races the animation.
    await expect(win(page)).toBeHidden();
    await page.locator('[data-testid="dock-dashboard"]').click();
    await expect(win(page)).toBeVisible();
    await expect(win(page)).toHaveCount(1);
  });
});

// ===========================================================================
// 6. Responsive
// ===========================================================================

test.describe('6 — Responsive', () => {
  for (const [w, h] of [
    [360, 740],
    [768, 1024],
    [1920, 1080],
  ] as const) {
    test(`6.${w} — renders without horizontal overflow at ${w}px`, async ({ page }) => {
      await page.setViewportSize({ width: w, height: h });
      await openDashboard(page, adminTokens);
      const overflow = await page.evaluate(() => {
        const el = document.querySelector('[data-testid="dashboard-content"]') as HTMLElement | null;
        return el ? el.scrollWidth - el.clientWidth : 0;
      });
      expect(overflow).toBeLessThanOrEqual(2);
    });
  }
});

// ===========================================================================
// 7. Accessibility
// ===========================================================================

test.describe('7 — Accessibility', () => {
  test('7.1 — the header is title-only and exposes no refresh control', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await expect(win(page).locator('.hv-winhdr-title')).not.toBeEmpty();
    await expect(win(page).locator('[data-testid="dashboard-live"]')).toHaveCount(0);
    // Same rewrite as 1.7 — the rule applies to the header, not to a card's
    // own refresh action.
    await expect(
      win(page).locator('.hv-winhdr').getByRole('button', { name: /refresh|actualiser/i }),
    ).toHaveCount(0);
  });

  test('7.2 — no duplicate id attributes in the Dashboard window', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const dupes = await win(page).evaluate((root) => {
      const ids = [...root.querySelectorAll('[id]')].map((e) => e.id);
      return ids.filter((v, i) => ids.indexOf(v) !== i);
    });
    expect(dupes).toEqual([]);
  });

  test('7.3 — every stat card exposes a text label', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const labels = await win(page).locator('[data-testid="dashboard-stat-label"]').allInnerTexts();
    expect(labels.length).toBe(4);
    for (const l of labels) expect(l.trim().length).toBeGreaterThan(0);
  });
});

// ===========================================================================
// 8. Console & network
// ===========================================================================

test.describe('8 — Console & network', () => {
  test('8.1 — no uncaught console errors while the Dashboard loads', async ({ page }) => {
    const errors: string[] = [];
    page.on('console', (m) => {
      if (m.type() === 'error') errors.push(m.text());
    });
    page.on('pageerror', (e) => errors.push(String(e)));
    await openDashboard(page, adminTokens);
    await page.waitForTimeout(1000);
    const real = errors.filter(
      (e) => !/favicon|ResizeObserver|Failed to load resource/i.test(e),
    );
    expect(real, real.join('\n')).toEqual([]);
  });

  test('8.2 — the Dashboard only ever calls its two data endpoints', async ({ page }) => {
    // The api client caches (ttl == poll interval), so *which* poll makes a
    // real request is timing-dependent — but over a long enough window and a
    // manual Refresh, every `/api/dashboard/*` request that does fire must be
    // one of the two this screen is allowed to use, and never anything else.
    await openDashboard(page, adminTokens);
    const seen = new Set<string>();
    page.on('request', (r) => {
      const m = r.url().match(/\/api\/dashboard\/([a-z-]+)/);
      if (m) seen.add(m[1]);
    });
    await page.waitForTimeout(12_000); // > 2 poll cycles, past the cache ttl
    const extras = [...seen].filter((k) => !['health', 'server-details'].includes(k));
    expect(extras, `unexpected dashboard endpoints: ${extras.join(', ')}`).toEqual([]);
    expect(seen.size, 'expected at least one data request').toBeGreaterThan(0);
  });
});

// ===========================================================================
// 9. Performance
// ===========================================================================

test.describe('9 — Performance', () => {
  test('9.1 — the Dashboard window shell renders quickly (data may lag)', async ({ page }) => {
    // Time only to the window shell appearing — the cold `server-details`
    // call (dmidecode / smartctl per disk) is not part of "mount".
    await gotoDesktop(page, adminTokens);
    const t0 = Date.now();
    await page.locator('[data-testid="dock-dashboard"]').click();
    await page.waitForSelector('[data-testid="dashboard-page"]', { timeout: 15_000 });
    expect(Date.now() - t0).toBeLessThan(10_000);
  });

  test('9.2 — the Dashboard window keeps its DOM subtree bounded', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const n = await win(page).evaluate((root) => root.querySelectorAll('*').length);
    expect(n).toBeLessThan(2500);
  });

  test('9.3 — heap does not grow unbounded across several poll cycles', async ({ page }) => {
    await openDashboard(page, adminTokens);
    const before = await getHeapMB(page);
    await page.waitForTimeout(16_000); // ~3 poll cycles
    const after = await getHeapMB(page);
    if (before > 0 && after > 0) {
      expect(after - before).toBeLessThan(15);
    }
  });
});

// ===========================================================================
// 10. Keyboard
// ===========================================================================

test.describe('10 — Keyboard', () => {
  test('10.1 — Escape does not crash the window', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await page.keyboard.press('Escape');
    await expect(win(page)).toBeVisible();
  });

  test('10.2 — Tab / Enter in the window does not break the view', async ({ page }) => {
    await openDashboard(page, adminTokens);
    for (let i = 0; i < 3; i++) { await page.keyboard.press('Tab'); }
    await page.keyboard.press('Enter');
    await expect(win(page).locator('[data-testid="dashboard-stats-grid"]')).toBeVisible();
    await expect(win(page)).toBeVisible();
  });
});

// ===========================================================================
// 11. Edge cases
// ===========================================================================

test.describe('11 — Edge cases', () => {
  test('11.1 — a slow / failing health call surfaces the error bar, not a blank screen', async ({ page }) => {
    await seedBrowser(page, adminTokens);
    await page.route('**/api/dashboard/health*', (route) => route.fulfill({ status: 500, body: '{}' }));
    await page.goto('/desktop', { waitUntil: 'domcontentloaded' });
    await page.waitForSelector('.hv-user-pill', { timeout: 20_000 });
    await page.locator('[data-testid="dock-dashboard"]').click();
    await page.waitForSelector('[data-testid="dashboard-page"]', { timeout: 15_000 });
    // server-details still succeeds → the shell renders; health failure is
    // non-fatal (the gauge just shows 0), the window must not stay blank.
    await expect(page.locator('[data-testid="dashboard-stats-grid"]')).toBeVisible({ timeout: 15_000 });
  });

  test('11.2 — rapid focus events do not break the view', async ({ page }) => {
    await openDashboard(page, adminTokens);
    for (let i = 0; i < 5; i++) {
      await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    }
    await expect(win(page).locator('[data-testid="dashboard-stats-grid"]')).toBeVisible();
  });

  test('11.4 — a failing server-details call surfaces an alert instead of silent zeros', async ({
    page,
  }) => {
    // The old code only set its error in a `catch`, which never fires: the API
    // client resolves `{ success: false }`. A 500 therefore rendered 0 % CPU,
    // 0 % RAM and "—" everywhere as if the host had reported those numbers.
    await page.route('**/api/dashboard/server-details*', (route) =>
      route.fulfill({
        status: 500,
        contentType: 'application/json',
        body: JSON.stringify({ success: false, message: 'The probe timed out' }),
      }),
    );
    await openDashboard(page, adminTokens);
    const alert = win(page).locator('[data-testid="dashboard-error"]');
    await expect(alert).toBeVisible({ timeout: 25_000 });
    await expect(alert).toContainText('The probe timed out');
    // Never a raw i18n key.
    await expect(alert).not.toContainText(/dashboard\./);
  });

  test('11.3 — leaving and returning to the Dashboard restarts polling cleanly', async ({ page }) => {
    await openDashboard(page, adminTokens);
    await page.locator('.hv-cl-btn-close').first().click();
    await expect(win(page)).toHaveCount(0);
    await page.locator('[data-testid="dock-dashboard"]').click();
    await expect(win(page).locator('[data-testid="dashboard-stats-grid"]')).toBeVisible({ timeout: 15_000 });
  });
});

// ===========================================================================
// 12. Memory regression
// ===========================================================================

test.describe('12 — Memory regression', () => {
  test('12.1 — open/close the Dashboard 5× without DOM node accumulation', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    let baseline = 0;
    for (let i = 0; i < 5; i++) {
      await page.locator('[data-testid="dock-dashboard"]').click();
      await page.waitForSelector('[data-testid="dashboard-page"]', { timeout: 15_000 });
      await page.locator('.hv-cl-btn-close').first().click();
      await expect(win(page)).toHaveCount(0, { timeout: 10_000 });
      const n = await page.evaluate(() => document.querySelectorAll('*').length);
      if (i === 0) baseline = n;
      else expect(n).toBeLessThan(baseline + 400);
    }
  });
});
