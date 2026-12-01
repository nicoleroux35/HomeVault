/* =============================================================================
 * File          : journal.spec.ts
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 28/09/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Journal screen end-to-end tests (Playwright): covers the screen's functionality per TESTING.md.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot / Playwright)
 *
 * Usage:
 *   Rust: cargo test  |  E2E: npx playwright test
 * =============================================================================
 */

/**
 * System Journal app — End-to-End Test Suite
 *
 * The System Journal is a window opened from the desktop's Applications
 * launcher (id `journal`, "System Journal" tile). It aggregates HomeVault's
 * own rotating application log (source `app`), the systemd journal
 * (`system`, via `sudo journalctl`) and a few `/var/log` text files, with
 * source / unit / priority / free-text filters, an auto-cleanup preference,
 * and a destructive "Clear" of the `app` logs.
 *
 * **This suite never clears the real application logs and never leaves the
 * auto-cleanup preference changed** — the Clear flow is only exercised as
 * far as opening + cancelling its confirmation modal, and the cleanup
 * modal reads the current value and restores it if a test changes it.
 * Everything else (source list, entry list, filters) is read-only and
 * safe to drive for real. Backend auth guards are checked by direct
 * `fetch`, mirroring `tests/journal_integration.rs`.
 *
 * Run (all):    npx playwright test tests/e2e/journal/journal.spec.ts --project=firefox
 * Run (single): npx playwright test tests/e2e/journal/journal.spec.ts -g "4.1"
 * Custom server: BASE_URL=http://localhost:3000 npx playwright test tests/e2e/journal/journal.spec.ts
 *
 * Requires a live server whose setup is complete, seeded with an admin
 * account (defaults: e2eadmin / E2eSecret123, override E2E_ADMIN_USER /
 * E2E_ADMIN_PASS).
 */

import { test, expect, type Page, type APIRequestContext } from '@playwright/test';
import { dismissWhatsNew, waitForDockSettled } from '../desktopReady';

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
  await dismissWhatsNew(page);
  await page.waitForSelector('.hv-user-pill', { timeout: 20_000 });
  await waitForDockSettled(page);
  await page
    .addStyleTag({
      content: '[class*="-monitor"]{display:none!important;pointer-events:none!important}',
    })
    .catch(() => {});
}

async function openJournal(page: Page, tokens: Tokens, lang?: string) {
  await gotoDesktop(page, tokens, lang);
  await page.locator('.hv-dock-item[aria-label="Applications"]').click();
  const card = page.locator('.lp-card[title="System Journal"]');
  await card.waitFor({ state: 'visible', timeout: 10_000 });
  await card.click();
  await page.waitForSelector('[data-testid="journal-page"]', { timeout: 15_000 });
  // The first entry list resolves (reading the `app` log file is fast).
  await expect(page.locator('[data-testid="journal-page"] [data-testid="journal-loading"]')).toHaveCount(0, { timeout: 20_000 });
}

/** `[data-testid="journal-page"]` is unique to Journal.svelte (confirmed via grep). */
function win(page: Page) {
  return page.locator('[data-testid="journal-page"]');
}

let adminTokens: Tokens;

test.beforeAll(async ({ playwright }) => {
  const ctx = await newCtx(playwright);
  const { token, csrf } = await apiLogin(ctx, ADMIN_USER, ADMIN_PASS);
  if (!token) throw new Error(`Could not log in as ${ADMIN_USER} — seed this account first.`);
  adminTokens = { username: ADMIN_USER, password: ADMIN_PASS, token, csrf };
  await ctx.dispose();
});

test.afterEach(async ({ page }, testInfo) => {
  const heapMB = await getHeapMB(page).catch(() => 0);
  if (heapMB > 10) {
    // eslint-disable-next-line no-console
    console.log(`[MEM] ${testInfo.title}: ${heapMB.toFixed(1)} MB heap`);
  }
});

// ===========================================================================
// 1. Page load
// ===========================================================================

test.describe('1 — Page load', () => {
  test('1.1 — Journal window opens from the launcher', async ({ page }) => {
    await openJournal(page, adminTokens);
    await expect(win(page)).toBeVisible();
  });

  test('1.2 — header shows the title only (standardized header)', async ({ page }) => {
    await openJournal(page, adminTokens);
    await expect(win(page).locator('.hv-winhdr-title')).not.toBeEmpty();
    // `.hv-winhdr-subtitle` no longer exists (the prop was removed from
    // `WindowHeader` on 2026-09-14), so this locator matched nothing.
    // Assert the bar's real shape instead: the icon tile + the title.
    await expect(win(page).locator('.hv-winhdr > *')).toHaveCount(2);
  });

  test('1.3 — the toolbar renders the source select and the search field', async ({ page }) => {
    await openJournal(page, adminTokens);
    await expect(win(page).locator('#jr-source')).toBeVisible();
    await expect(win(page).locator('#jr-search')).toBeVisible();
    await expect(win(page).locator('[data-testid="journal-apply"]')).toBeVisible();
  });

  test('1.4 — the entry list resolves to entries or a clean empty state', async ({ page }) => {
    await openJournal(page, adminTokens);
    const list = win(page).locator('[data-testid="journal-list"]');
    await expect(list).toBeVisible();
    const entries = await list.locator('[data-testid="journal-entry"]').count();
    const empty = await list.locator('[data-testid="journal-empty"]').count();
    expect(entries + empty).toBeGreaterThan(0);
  });

  test('1.5 — the footer shows an entry count', async ({ page }) => {
    await openJournal(page, adminTokens);
    await expect(win(page).locator('[data-testid="journal-foot"]')).toHaveText(/\d+/);
  });

  test('1.6 — auto-refresh sits in the toolbar with the filters, never in the header bar', async ({
    page,
  }) => {
    await openJournal(page, adminTokens);
    // The bar is [APP ICON][WINDOW TITLE] + the window-control trio owned by the
    // frame: the page puts no control of its own inside `.hv-winhdr`.
    await expect(win(page).locator('.hv-winhdr button, .hv-winhdr input')).toHaveCount(0);
    await expect(win(page).locator('.hv-winhdr [data-testid="journal-autorefresh"]')).toHaveCount(0);

    const toggle = win(page).locator('.hv-wintoolbar [data-testid="journal-autorefresh"] input');
    await expect(toggle).toBeVisible();
    await expect(toggle).not.toBeChecked();
    await toggle.click();
    await expect(toggle).toBeChecked();
  });
});

// ===========================================================================
// 2. Source selector
// ===========================================================================

test.describe('2 — Source selector', () => {
  test('2.1 — the source select lists at least "app" and "system"', async ({ page }) => {
    await openJournal(page, adminTokens);
    const values = await win(page).locator('#jr-source option').evaluateAll((opts) =>
      opts.map((o) => (o as HTMLOptionElement).value),
    );
    expect(values).toContain('app');
    expect(values).toContain('system');
  });

  test('2.2 — switching to "system" reveals the unit + priority filters', async ({ page }) => {
    await openJournal(page, adminTokens);
    await expect(win(page).locator('#jr-unit')).toHaveCount(0);
    await win(page).locator('#jr-source').selectOption('system');
    await expect(win(page).locator('#jr-unit')).toBeVisible();
    await expect(win(page).locator('#jr-prio')).toBeVisible();
  });

  test('2.3 — switching back to "app" hides the unit + priority filters', async ({ page }) => {
    await openJournal(page, adminTokens);
    await win(page).locator('#jr-source').selectOption('system');
    await expect(win(page).locator('#jr-unit')).toBeVisible();
    await win(page).locator('#jr-source').selectOption('app');
    await expect(win(page).locator('#jr-unit')).toHaveCount(0);
  });

  test('2.4 — the audit source is selectable and its entries request answers', async ({ page }) => {
    await openJournal(page, adminTokens);
    const values = await win(page).locator('#jr-source option').evaluateAll((opts) =>
      opts.map((o) => (o as HTMLOptionElement).value),
    );
    expect(values).toContain('audit');

    const [request] = await Promise.all([
      page.waitForRequest(
        (r) => r.url().includes('/api/journal/entries') && r.url().includes('source=audit'),
        { timeout: 15_000 },
      ),
      (async () => {
        await win(page).locator('#jr-source').selectOption('audit');
        await win(page).locator('[data-testid="journal-apply"]').click();
      })(),
    ]);
    const response = await request.response();
    expect(response?.status()).toBe(200);
    // The audit source has no systemd unit/priority filter.
    await expect(win(page).locator('#jr-unit')).toHaveCount(0);
  });
});

// ===========================================================================
// 3. Filters
// ===========================================================================

test.describe('3 — Filters', () => {
  test('3.1 — Apply re-queries the entries endpoint with the search term', async ({ page }) => {
    await openJournal(page, adminTokens);
    let queried = '';
    page.on('request', (r) => {
      const m = r.url().match(/\/api\/journal\/entries\?([^#]*)/);
      if (m) queried = m[1];
    });
    await win(page).locator('#jr-search').fill('homevault');
    await win(page).locator('[data-testid="journal-apply"]').click();
    await expect.poll(() => queried, { timeout: 8000 }).toContain('search=homevault');
  });

  test('3.1b — Export downloads the current filtered view as CSV', async ({ page }) => {
    await openJournal(page, adminTokens);
    await win(page).locator('#jr-search').fill('homevault');
    const [request] = await Promise.all([
      page.waitForRequest((r) => r.url().includes('/api/journal/export'), { timeout: 15_000 }),
      win(page).locator('[data-testid="journal-export"]').click(),
    ]);
    expect(request.url()).toContain('format=csv');
    expect(request.url()).toContain('search=homevault');
  });

  /**
   * The bug this pins (live, 2026-11-28): `JournalExportQuery` flattens
   * `JournalQuery`, and `serde_urlencoded` buffers a flattened map as strings —
   * so the numeric filters (`priority`, `limit`, `offset`) could not be read
   * from the query string and the endpoint answered the framework's generic
   * `400 The request is not valid.`.
   *
   * `Journal.svelte`'s Export button sends `priority` for the System (journald)
   * source, so **exporting the system journal always failed**, and the failure
   * surfaced only as the generic `journal.export_failed` sentence — no filter
   * was named, so there was nothing to fix from the screen. `3.1b` above could
   * not catch it: it only asserts the request URL.
   *
   * Asserted on the `app` source on purpose. The `system` source is refused
   * with `400 "The journal could not be read: …"` on an unprivileged E2E
   * server, **with or without** the numeric filters — that is the documented
   * host-permission degradation, not this bug, and asserting a `200` there
   * would make the test depend on passwordless sudo. What must hold on every
   * host is that the numeric filters reach the read instead of being rejected
   * by the extractor: a filter refusal says "The request is not valid." and
   * names no field, so the two are distinguishable.
   */
  test('3.1c — the export accepts the numeric filters it documents', async ({ page }) => {
    await openJournal(page, adminTokens);
    // The system source is the one whose Export button sends `priority`; the
    // request shape is what regressed, so select it and inspect the request.
    await win(page).locator('#jr-source').selectOption('system');
    await win(page).locator('[data-testid="journal-apply"]').click();
    await expect(
      win(page).locator('[data-testid="journal-list"], [data-testid="journal-empty"], [data-testid="journal-error"]').first(),
    ).toBeVisible({ timeout: 20_000 });

    const systemExport = page.waitForResponse(
      (r) => r.url().includes('/api/journal/export') && r.url().includes('source=system'),
      { timeout: 20_000 },
    );
    await win(page).locator('[data-testid="journal-export"]').click();
    const systemResponse = await systemExport;
    expect(systemResponse.url()).toContain('priority=');
    // Whatever this host can do, the extractor must not be the reason it fails.
    const systemBody = await systemResponse.text().catch(() => '');
    expect(
      systemBody,
      'a documented numeric filter must never be refused by the extractor',
    ).not.toContain('The request is not valid.');

    // The filter acceptance itself, on a source every host can read.
    const status = await page.evaluate(async () => {
      const token = localStorage.getItem('session-token') || '';
      const r = await fetch('/api/journal/export?source=app&format=csv&priority=6&limit=50', {
        headers: { 'x-session-token': token },
      });
      return { status: r.status, body: (await r.text()).slice(0, 120) };
    });
    expect(status.status, status.body).toBe(200);
    expect(status.body).toContain('timestamp,unit,priority,pid,message');
  });

  test('3.2 — Enter in the search box triggers a query', async ({ page }) => {
    await openJournal(page, adminTokens);
    let hit = false;
    page.on('request', (r) => {
      if (/\/api\/journal\/entries\?.*search=abc/.test(r.url())) hit = true;
    });
    await win(page).locator('#jr-search').fill('abc');
    await win(page).locator('#jr-search').press('Enter');
    await expect.poll(() => hit, { timeout: 8000 }).toBe(true);
  });

  test('3.3 — a bounded search says so instead of showing a short list', async ({ page }) => {
    await openJournal(page, adminTokens);
    // The backend searches a bounded window (ROADMAP 20.2). When it fills up
    // it reports `meta.search_truncated`, and the screen must say that older
    // matches exist rather than presenting an unexplained short list.
    await page.route('**/api/journal/entries*', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          success: true,
          data: [
            {
              timestamp: '2026-07-17T10:00:00Z',
              unit: 'homevault::x',
              priority: 6,
              priority_text: 'info',
              pid: null,
              message: 'one match',
            },
          ],
          meta: { scanned: 200, limit: 10, search_truncated: true },
        }),
      });
    });
    await win(page).locator('#jr-search').fill('needle');
    await win(page).locator('[data-testid="journal-apply"]').click();
    await expect(page.locator('[data-testid="journal-search-truncated"]')).toBeVisible();
    await expect(win(page).locator('[data-testid="journal-list"]')).toBeVisible();
  });

  /**
   * The complement of 3.3, and the defect it did not cover: when the bounded
   * window filled up and *no* line in it matched, the screen showed the plain
   * empty state — "No log entries match the current filters." — which claims
   * the whole log was searched. Only the newest `limit × 20` lines were, so an
   * older match could exist and the operator was told there was none. The
   * empty state must name the bounded window too (live defect, 2026-11-29:
   * `source=auth&search=<never used term>` answered `data: []` with
   * `search_truncated: true` and the screen said "Nothing matches").
   */
  test('3.4 — an empty result from a bounded search names the window instead of claiming nothing matches', async ({ page }) => {
    await openJournal(page, adminTokens);
    await page.route('**/api/journal/entries*', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          success: true,
          data: [],
          meta: { scanned: 4000, limit: 200, search_truncated: true },
        }),
      });
    });
    await win(page).locator('#jr-search').fill('never-logged-term');
    await win(page).locator('[data-testid="journal-apply"]').click();

    const empty = page.locator('[data-testid="journal-empty"]');
    await expect(empty).toBeVisible();
    // The honest sentence, not the "nothing matches" one.
    await expect(empty).toContainText(/bounded window|older entries/i);
    await expect(win(page).locator('[data-testid="journal-list"]')).toHaveCount(0);
  });

  /**
   * The other half of the pair: a source whose whole content fits the scan
   * window has really been searched end to end, so its empty state must stay
   * the plain sentence — the bounded-window warning would be a lie there and
   * would teach the operator to distrust the honest one.
   */
  test('3.5 — an empty result from a fully scanned search keeps the plain "nothing matches" sentence', async ({ page }) => {
    await openJournal(page, adminTokens);
    await page.route('**/api/journal/entries*', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          success: true,
          data: [],
          meta: { scanned: 12, limit: 200, search_truncated: false },
        }),
      });
    });
    await win(page).locator('#jr-search').fill('never-logged-term');
    await win(page).locator('[data-testid="journal-apply"]').click();

    const empty = page.locator('[data-testid="journal-empty"]');
    await expect(empty).toBeVisible();
    await expect(empty).toContainText(/no log entries match/i);
    await expect(empty).not.toContainText(/bounded window/i);
  });
});

// ===========================================================================
// 4. Clear flow (never actually clears)
// ===========================================================================

test.describe('4 — Clear flow', () => {
  test('4.1 — the Clear button opens a confirmation modal that can be cancelled', async ({ page }) => {
    await openJournal(page, adminTokens);
    await page.locator('[data-testid="journal-clear"]').click();
    // The ui/dialog primitive's own `data-slot` — the window frame also
    // carries role="dialog", so match the modal root, not the role.
    const modal = page.locator('[data-slot="dialog-content"]');
    await expect(modal).toBeVisible({ timeout: 5000 });
    // Cancel — do NOT confirm (that wipes the real app logs).
    await modal.getByRole('button', { name: /cancel|annuler/i }).click();
    await expect(modal).toHaveCount(0, { timeout: 5000 });
  });

  test('4.2 — DELETE /api/journal/clear is admin-gated (checked without a token)', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    const status = await page.evaluate(async () => {
      const r = await fetch('/api/journal/clear', { method: 'DELETE' });
      return r.status;
    });
    expect(status).not.toBe(200); // no token → 400
  });
});

// ===========================================================================
// 5. Cleanup settings (reads current, restores any change)
// ===========================================================================

test.describe('5 — Cleanup settings', () => {
  test('5.1 — the settings modal shows the enable toggle + interval field', async ({ page }) => {
    await openJournal(page, adminTokens);
    await page.locator('[data-testid="journal-settings"]').click();
    await expect(page.locator('[data-testid="journal-cleanup-toggle"]')).toBeVisible({ timeout: 5000 });
    await expect(page.locator('#jr-cleanup-days')).toBeVisible();
    // Close without saving.
    await page.locator('[data-testid="journal-cleanup-toggle"]').press('Escape').catch(() => {});
    await page.keyboard.press('Escape');
  });

  test('5.2 — the interval field enforces a minimum of 1', async ({ page }) => {
    await openJournal(page, adminTokens);
    await page.locator('[data-testid="journal-settings"]').click();
    const field = page.locator('#jr-cleanup-days');
    await expect(field).toHaveAttribute('min', '1');
    await page.keyboard.press('Escape');
  });
});

// ===========================================================================
// 6. Navigation
// ===========================================================================

test.describe('6 — Navigation', () => {
  test('6.1 — the window can be closed and reopened', async ({ page }) => {
    await openJournal(page, adminTokens);
    await page.locator('.hv-cl-btn-close').first().click();
    await expect(win(page)).toHaveCount(0, { timeout: 10_000 });
    await page.locator('.hv-dock-item[aria-label="Applications"]').click();
    await page.locator('.lp-card[title="System Journal"]').click();
    await expect(win(page)).toBeVisible();
  });
});

// ===========================================================================
// 7. Responsive
// ===========================================================================

test.describe('7 — Responsive', () => {
  for (const [w, h] of [
    [320, 740],
    [360, 740],
    [768, 1024],
    [1920, 1080],
  ] as const) {
    test(`7.${w} — no horizontal overflow at ${w}px`, async ({ page }) => {
      await page.setViewportSize({ width: w, height: h });
      await openJournal(page, adminTokens);
      const overflow = await win(page).evaluate((el) => el.scrollWidth - el.clientWidth);
      expect(overflow).toBeLessThanOrEqual(2);
    });
  }

  /**
   * WCAG 2.2 §1.4.10 (reflow) asks for 320 CSS px, and the first viewport
   * that broke it was exactly that one: the window left the toolbar 286px of
   * content box, while the admin pair "Clear logs" + "Auto-cleanup" measures
   * 302px and neither cluster could wrap, so the last button's right edge
   * landed 12px outside the window (`scrollWidth - clientWidth = 12`). The
   * same button therefore had 12px of its 44px target clipped, and the page
   * scrolled sideways.
   */
  test('7.320 — the admin toolbar actions stay fully inside a 320px window', async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 740 });
    await openJournal(page, adminTokens);
    for (const testid of ['journal-clear', 'journal-settings']) {
      const btn = win(page).locator(`[data-testid="${testid}"]`);
      await expect(btn, testid).toBeVisible();
      const fits = await btn.evaluate((el) => {
        const page_ = el.closest('[data-testid="journal-page"]')!.getBoundingClientRect();
        const box = el.getBoundingClientRect();
        return box.right <= page_.right + 1 && box.left >= page_.left - 1;
      });
      expect(fits, `${testid} must not be clipped by the window`).toBe(true);
      // 44px is the accessibility baseline for a pointer target, and the
      // shared toolbar shape keeps 48 — assert the floor, not the exact value.
      const h = (await btn.boundingBox())!.height;
      expect(h, `${testid} target height`).toBeGreaterThanOrEqual(44);
    }
  });
});

// ===========================================================================
// 8. Accessibility
// ===========================================================================

test.describe('8 — Accessibility', () => {
  test('8.1 — the source select and search input have associated labels', async ({ page }) => {
    await openJournal(page, adminTokens);
    for (const id of ['jr-source', 'jr-search']) {
      const hasLabel = await page.locator(`label[for="${id}"]`).count();
      expect(hasLabel, id).toBeGreaterThan(0);
    }
  });

  test('8.2 — no duplicate id attributes in the Journal window', async ({ page }) => {
    await openJournal(page, adminTokens);
    const dupes = await win(page).evaluate((root) => {
      const ids = [...root.querySelectorAll('[id]')].map((e) => e.id);
      return ids.filter((v, i) => ids.indexOf(v) !== i);
    });
    expect(dupes).toEqual([]);
  });

  test('8.3 — a failed read is an error with a retry, never the empty state', async ({ page }) => {
    await openJournal(page, adminTokens);
    // A failed load used to render as "no log entries match the current
    // filters", which is indistinguishable from an empty log (ROADMAP 20's
    // "failed load rendered as the empty state").
    await page.route('**/api/journal/entries*', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ success: false, error: 'Permission denied: /data/logs' }),
      });
    });
    await win(page).locator('[data-testid="journal-apply"]').click();

    const err = page.locator('[data-testid="journal-error"]');
    await expect(err).toBeVisible();
    await expect(err).toContainText('Permission denied');
    await expect(page.locator('[data-testid="journal-empty"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="journal-retry"]')).toBeVisible();

    // Retry goes back to the real endpoint and the list returns.
    await page.unroute('**/api/journal/entries*');
    await page.locator('[data-testid="journal-retry"]').click();
    await expect(page.locator('[data-testid="journal-list"]')).toBeVisible();
  });
});

// ===========================================================================
// 9. Console & network
// ===========================================================================

test.describe('9 — Console & network', () => {
  test('9.1 — no uncaught console errors on load', async ({ page }) => {
    const errors: string[] = [];
    page.on('console', (m) => m.type() === 'error' && errors.push(m.text()));
    page.on('pageerror', (e) => errors.push(String(e)));
    await openJournal(page, adminTokens);
    await page.waitForTimeout(800);
    const real = errors.filter((e) => !/favicon|ResizeObserver|Failed to load resource/i.test(e));
    expect(real, real.join('\n')).toEqual([]);
  });

  test('9.2 — load calls only the three journal endpoints', async ({ page }) => {
    const seen = new Set<string>();
    page.on('request', (r) => {
      const m = r.url().match(/\/api\/journal\/([a-z-]+)/);
      if (m) seen.add(m[1]);
    });
    await openJournal(page, adminTokens);
    const extras = [...seen].filter(
      (k) => !['sources', 'entries', 'cleanup-settings'].includes(k),
    );
    expect(extras, `unexpected: ${extras.join(', ')}`).toEqual([]);
  });
});

// ===========================================================================
// 10. Security
// ===========================================================================

test.describe('10 — Security', () => {
  test('10.1 — every journal endpoint rejects an unauthenticated request', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    const codes = await page.evaluate(async () => {
      const gets = ['/api/journal/sources', '/api/journal/entries', '/api/journal/cleanup-settings'];
      const out: number[] = [];
      for (const u of gets) out.push((await fetch(u)).status);
      return out;
    });
    for (const c of codes) expect(c).not.toBe(200);
  });

  test('10.2 — a bogus token is rejected with 401 on the reads', async ({ page }) => {
    await gotoDesktop(page, adminTokens);
    const status = await page.evaluate(async () => {
      const r = await fetch('/api/journal/sources', { headers: { 'x-session-token': 'nope' } });
      return r.status;
    });
    expect(status).toBe(401);
  });

  test('10.3 — no token / secret ends up in the URL or localStorage', async ({ page }) => {
    await openJournal(page, adminTokens);
    expect(page.url()).not.toMatch(/token|password|secret/i);
    const dump = await page.evaluate(() => JSON.stringify(localStorage));
    expect(dump).not.toContain(ADMIN_PASS);
  });

  test('10.4 — a non-admin session cannot read host logs and is not offered the app', async ({
    page,
    playwright,
  }) => {
    const ctx = await newCtx(playwright);
    const adminHeaders = {
      'x-session-token': adminTokens.token,
      'x-csrf-token': adminTokens.csrf,
    };
    const uname = `jrviewer${Date.now().toString(36)}`;
    const created = await ctx.post('/api/users', {
      headers: adminHeaders,
      data: {
        username: uname,
        password: 'Viewer12345!',
        fullname: 'V',
        email: '',
        role_id: 1,
        groups: [],
        home_enabled: false,
      },
    });
    if (!created.ok()) {
      await ctx.dispose();
      test.skip(true, `could not create non-admin user (${created.status()})`);
      return;
    }
    try {
      // The account was created with an admin-chosen password, so the session
      // is gated by `password_change_guard` until the owner picks their own;
      // clear it first so the refusals below come from the journal gate and
      // not from the password gate.
      const first = await apiLogin(ctx, uname, 'Viewer12345!');
      const changed = await ctx.put(`/api/users/${uname}/password`, {
        headers: { 'x-session-token': first.token, 'x-csrf-token': first.csrf },
        data: { current_password: 'Viewer12345!', new_password: 'Viewer67890!' },
      });
      expect(changed.ok(), `password change (${changed.status()})`).toBe(true);
      const { token, csrf } = await apiLogin(ctx, uname, 'Viewer67890!');
      const h = { 'x-session-token': token, 'x-csrf-token': csrf };

      // `/var/log/auth.log` lists every account name, source address and sudo
      // attempt on the box (ROADMAP 20.1) — a non-admin session is refused
      // before anything is read.
      for (const source of ['auth', 'system', 'syslog']) {
        const res = await ctx.get(`/api/journal/entries?source=${source}`, { headers: h });
        expect(res.status(), source).toBe(403);
      }
      // Its own application log stays readable.
      const own = await ctx.get('/api/journal/entries?source=app', { headers: h });
      expect(own.status()).toBe(200);
      // And the source list never advertises what it cannot read.
      const listed = await (await ctx.get('/api/journal/sources', { headers: h })).json();
      expect(listed.data.map((s: { id: string }) => s.id)).toEqual(['app']);

      // The launcher does not offer the tile either, so a non-admin never
      // lands on a screen whose every host source answers 403.
      await gotoDesktop(page, { username: uname, password: 'Viewer67890!', token, csrf }, 'en');
      await page.locator('.hv-dock-item[aria-label="Applications"]').click();
      await expect(page.locator('.lp-card').first()).toBeVisible();
      await expect(page.locator('.lp-card[title="System Journal"]')).toHaveCount(0);
    } finally {
      await ctx.delete(`/api/users/${uname}`, { headers: adminHeaders }).catch(() => {});
      await ctx.dispose();
    }
  });
});

// ===========================================================================
// 11. Edge cases
// ===========================================================================

test.describe('11 — Edge cases', () => {
  test('11.1 — rapidly switching sources keeps the list consistent', async ({ page }) => {
    await openJournal(page, adminTokens);
    const sel = win(page).locator('#jr-source');
    for (const s of ['system', 'app', 'system', 'app']) await sel.selectOption(s);
    await expect(win(page).locator('[data-testid="journal-list"]')).toBeVisible();
    await expect(win(page).locator('#jr-unit')).toHaveCount(0); // ended on "app"
  });

  test('11.2 — a "system" query on a host without passwordless sudo fails cleanly (no crash)', async ({ page }) => {
    await openJournal(page, adminTokens);
    await win(page).locator('#jr-source').selectOption('system');
    await win(page).locator('[data-testid="journal-apply"]').click();
    await page.waitForTimeout(1500);
    // Either entries load, or the empty / error state shows — never a blank crash.
    await expect(
      win(page)
        .locator('[data-testid="journal-list"], [data-testid="journal-empty"], [data-testid="journal-error"]')
        .first(),
    ).toBeVisible();
    await expect(win(page)).toBeVisible();
  });

  /**
   * The gap this pins (live, 2026-11-28): the entry row's copy is a
   * double-click / Enter action with no other visible effect, and `copyEntry`
   * swallowed its result in an empty `catch`. A successful copy and a blocked
   * one looked identical — a silent click, which simplicity rule 5 forbids —
   * while `journal.copied` sat unused in all four locale files.
   */
  test('11.3 — copying an entry confirms itself (and reports a refusal)', async ({ page }) => {
    await openJournal(page, adminTokens);

    // Stub the clipboard: `clipboard-read` is not a grantable permission in
    // Firefox, and the point of the test is the screen's feedback, not the
    // platform's clipboard. One controllable stub, so the refusal case below
    // does not have to fight an own property that shadows the prototype.
    await page.evaluate(() => {
      let stored = '';
      (window as unknown as { __failClipboard: boolean }).__failClipboard = false;
      Object.defineProperty(navigator, 'clipboard', {
        configurable: true,
        value: {
          writeText: (t: string) =>
            (window as unknown as { __failClipboard: boolean }).__failClipboard
              ? Promise.reject(new Error('denied'))
              : ((stored = t), Promise.resolve()),
          readText: () => Promise.resolve(stored),
        },
      });
    });

    const row = win(page).locator('[data-testid="journal-entry"]').first();
    await row.focus();
    await row.press('Enter');
    // A toast, not a silent click.
    await expect(page.locator('[data-sonner-toast][data-type="success"]').last()).toBeVisible({ timeout: 8000 });
    const clip = await page.evaluate(() => navigator.clipboard.readText());
    expect(clip.length).toBeGreaterThan(10);

    // A refusal is surfaced too, never swallowed.
    await page.evaluate(() => {
      (window as unknown as { __failClipboard: boolean }).__failClipboard = true;
    });
    await row.focus();
    await row.press('Enter');
    await expect(
      page.locator('[data-sonner-toast][data-type="error"]').last(),
    ).toContainText(/could not copy|impossible de copier/i, { timeout: 8000 });
  });
});

// ===========================================================================
// 12. Memory regression
// ===========================================================================

test.describe('12 — Memory regression', () => {
  test('12.1 — open/close the Journal 5× without DOM node accumulation', async ({ page }) => {
    test.setTimeout(150_000);
    await gotoDesktop(page, adminTokens);
    let baseline = 0;
    for (let i = 0; i < 5; i++) {
      await page.locator('.hv-dock-item[aria-label="Applications"]').click();
      await page.locator('.lp-card[title="System Journal"]').click();
      await page.waitForSelector('[data-testid="journal-page"]', { timeout: 15_000 });
      await page.locator('.hv-cl-btn-close').first().click();
      await expect(win(page)).toHaveCount(0, { timeout: 10_000 });
      const n = await page.evaluate(() => document.querySelectorAll('*').length);
      if (i === 0) baseline = n;
      else expect(n).toBeLessThan(baseline + 500);
    }
  });
});

// ===========================================================================
// 13. Audit structured filters (P1-18)
//
// The audit source is a table, so its filters are exact matches instead of the
// free-text search. These tests prove the controls exist only on that source,
// that they reach the request, that Clear removes them, and that an inverted
// date range is refused client-side (with a message) instead of returning a
// misleading empty page.
// ===========================================================================

test.describe('13 — Audit structured filters', () => {
  test('13.1 — the filter panel appears only for the audit source', async ({ page }) => {
    await openJournal(page, adminTokens);
    const panel = win(page).locator('[data-testid="journal-audit-filters"]');
    await expect(panel).toHaveCount(0);

    await win(page).locator('#jr-source').selectOption('audit');
    await expect(panel).toBeVisible();
    // Every control carries a visible label (accessibility baseline).
    for (const id of [
      'jr-audit-severity',
      'jr-audit-actor',
      'jr-audit-action',
      'jr-audit-from',
      'jr-audit-to',
    ]) {
      await expect(win(page).locator(`label[for="${id}"]`)).toBeVisible();
    }

    await win(page).locator('#jr-source').selectOption('app');
    await expect(panel).toHaveCount(0);
  });

  test('13.2 — every filter reaches the request', async ({ page }) => {
    await openJournal(page, adminTokens);
    let queried = '';
    page.on('request', (r) => {
      const m = r.url().match(/\/api\/journal\/entries\?([^#]*)/);
      if (m && m[1].includes('source=audit')) queried = decodeURIComponent(m[1]);
    });

    await win(page).locator('#jr-source').selectOption('audit');
    await win(page).locator('[data-testid="journal-audit-severity"]').selectOption('warning');
    await win(page).locator('[data-testid="journal-audit-actor"]').fill('alice');
    await win(page).locator('[data-testid="journal-audit-action"]').fill('auth.login');
    await win(page).locator('[data-testid="journal-audit-from"]').fill('2026-11-01');
    await win(page).locator('[data-testid="journal-audit-to"]').fill('2026-11-09');
    await win(page).locator('[data-testid="journal-apply"]').click();

    await expect.poll(() => queried, { timeout: 8000 }).toContain('severity=warning');
    expect(queried).toContain('actor=alice');
    expect(queried).toContain('action=auth.login');
    expect(queried).toContain('from=2026-11-01');
    expect(queried).toContain('to=2026-11-09');
    // The first page is always requested on Apply.
    expect(queried).toContain('offset=0');
  });

  test('13.3 — Clear removes every structured filter', async ({ page }) => {
    await openJournal(page, adminTokens);
    await win(page).locator('#jr-source').selectOption('audit');
    await win(page).locator('[data-testid="journal-audit-actor"]').fill('alice');
    await win(page).locator('[data-testid="journal-audit-severity"]').selectOption('warning');

    let queried = '';
    page.on('request', (r) => {
      const m = r.url().match(/\/api\/journal\/entries\?([^#]*)/);
      if (m && m[1].includes('source=audit')) queried = m[1];
    });
    await win(page).locator('[data-testid="journal-audit-clear"]').click();

    await expect(win(page).locator('[data-testid="journal-audit-actor"]')).toHaveValue('');
    await expect(win(page).locator('[data-testid="journal-audit-severity"]')).toHaveValue('');
    await expect.poll(() => queried, { timeout: 8000 }).not.toContain('actor=');
    expect(queried).not.toContain('severity=');
  });

  test('13.4 — an inverted date range is refused before the request', async ({ page }) => {
    await openJournal(page, adminTokens);
    await win(page).locator('#jr-source').selectOption('audit');

    let auditRequests = 0;
    page.on('request', (r) => {
      if (r.url().includes('/api/journal/entries') && r.url().includes('source=audit')) {
        auditRequests += 1;
      }
    });

    // Fill from/to directly: the `min`/`max` attributes would block the picker,
    // but typing is still possible and the guard must not depend on the UI.
    await win(page).locator('[data-testid="journal-audit-from"]').fill('2026-11-09');
    await win(page).locator('[data-testid="journal-audit-to"]').fill('2026-11-01');
    const before = auditRequests;
    await win(page).locator('[data-testid="journal-apply"]').click();

    await expect(page.locator('[data-testid="journal-action-error"]')).toBeVisible();
    expect(auditRequests).toBe(before);
  });

  test('13.5 — the export carries the same structured filters', async ({ page }) => {
    await openJournal(page, adminTokens);
    await win(page).locator('#jr-source').selectOption('audit');
    await win(page).locator('[data-testid="journal-audit-actor"]').fill('alice');
    await win(page).locator('[data-testid="journal-audit-severity"]').selectOption('warning');

    let exportUrl = '';
    page.on('request', (r) => {
      if (r.url().includes('/api/journal/export')) exportUrl = decodeURIComponent(r.url());
    });
    await win(page).locator('[data-testid="journal-export"]').click();

    await expect.poll(() => exportUrl, { timeout: 8000 }).toContain('source=audit');
    expect(exportUrl).toContain('actor=alice');
    expect(exportUrl).toContain('severity=warning');
  });
});
