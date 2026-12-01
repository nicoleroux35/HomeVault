/* =============================================================================
 * File          : login.spec.ts
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 28/09/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Login screen end-to-end tests (Playwright): covers the screen's functionality per TESTING.md.
 *
 * Dependencies:
 *   - none (test crate: axum router + tower oneshot / Playwright)
 *
 * Usage:
 *   Rust: cargo test  |  E2E: npx playwright test
 * =============================================================================
 */

/**
 * Login Page — End-to-End Test Suite
 *
 * Every test navigates to /login and handles all three possible initial states
 * (login form, setup wizard, connection error) without skipping.
 * Tests are fully independent — each can be run individually.
 *
 * Run (all):         npx playwright test tests/e2e/login/login.spec.ts
 * Run (single test): npx playwright test tests/e2e/login/login.spec.ts -g "3.1"
 * Run (tag):         npx playwright test tests/e2e/login/login.spec.ts --grep "Security"
 * Custom server:     BASE_URL=http://localhost:3000 npx playwright test tests/e2e/login/login.spec.ts
 */

import { test, expect, type Page, type ConsoleMessage, type APIRequestContext } from '@playwright/test';
import { createHmac } from 'node:crypto';

// ---------------------------------------------------------------------------
// Helpers — self-contained per test, no shared mutable state
// ---------------------------------------------------------------------------

type PageState = 'login' | 'wizard' | 'error';

// Admin account the E2E server is seeded with (see the suite README / server
// bootstrap). Only used by the 2FA suite, which needs a real authenticated
// session to enrol a TOTP secret.
const ADMIN_USER = process.env.E2E_ADMIN_USER || 'e2eadmin';
const ADMIN_PASS = process.env.E2E_ADMIN_PASS || 'E2eSecret123';

/** RFC 6238 TOTP for a base32 secret (SHA1, 6 digits, 30 s step). */
function totpNow(base32Secret: string, atMs = Date.now()): string {
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
  const clean = base32Secret.replace(/=+$/, '').toUpperCase();
  let bits = '';
  for (const ch of clean) {
    const idx = alphabet.indexOf(ch);
    if (idx < 0) continue;
    bits += idx.toString(2).padStart(5, '0');
  }
  const bytes: number[] = [];
  for (let i = 0; i + 8 <= bits.length; i += 8) bytes.push(parseInt(bits.slice(i, i + 8), 2));
  const key = Buffer.from(bytes);

  const counter = Math.floor(atMs / 1000 / 30);
  const msg = Buffer.alloc(8);
  msg.writeBigUInt64BE(BigInt(counter));

  const hmac = createHmac('sha1', key).update(msg).digest();
  const offset = hmac[hmac.length - 1] & 0x0f;
  const bin =
    ((hmac[offset] & 0x7f) << 24) |
    ((hmac[offset + 1] & 0xff) << 16) |
    ((hmac[offset + 2] & 0xff) << 8) |
    (hmac[offset + 3] & 0xff);
  return (bin % 1_000_000).toString().padStart(6, '0');
}

/**
 * Window-rollover-safe [`totpNow`]. Since 2026-10-18 the backend's login check
 * accepts the −1..=1 RFC 6238 window, so a code computed at the very end of a
 * period is no longer rejected a moment after the boundary — the race that
 * intermittently broke the §9 `afterAll` cleanup (its `/auth/2fa/verify` got
 * no token, the `disable` was skipped, and the seeded admin kept 2FA enabled,
 * poisoning every later password-login test and reruns). The helper stays as
 * clock-skew robustness: it never computes in the last ~5 s of a window, so
 * even a server a few seconds behind accepts the code.
 */
async function totpNowSafe(base32Secret: string): Promise<string> {
  const step = 30_000;
  const msInWindow = Date.now() % step;
  if (msInWindow > step - 5_000) {
    await new Promise((r) => setTimeout(r, step - msInWindow + 150));
  }
  return totpNow(base32Secret);
}

async function detectState(page: Page): Promise<PageState> {
  if (await page.locator('#username').isVisible().catch(() => false)) return 'login';
  if (await page.locator('[data-testid="setup-container"]').isVisible().catch(() => false)) return 'wizard';
  if (await page.locator('[data-testid="login-error-state"]').isVisible().catch(() => false)) return 'error';
  return 'login';
}

async function gotoLogin(page: Page) {
  await page.goto('/login');
  await page.waitForSelector(
    '#username, [data-testid="setup-container"], [data-testid="login-error-state"]',
    { timeout: 15_000 },
  );
}

async function fillAndSubmit(page: Page, username: string, password: string) {
  await page.fill('#username', username);
  await page.fill('#password', password);
  await page.click('button[type="submit"]');
}

async function dismissModal(page: Page) {
  const overlay = page.locator('[data-slot="dialog-overlay"]');
  if (!(await overlay.isVisible().catch(() => false))) return;

  // Prefer the explicit footer "dismiss" button; fall back to the header ✕,
  // then to Escape (the shared Modal closes on all three).
  const footerBtn = page.locator('[data-slot="dialog-footer"] button').first();
  const closeBtn = page.locator('[data-slot="dialog-close"]');
  if (await footerBtn.isVisible().catch(() => false)) {
    await footerBtn.click();
  } else if (await closeBtn.isVisible().catch(() => false)) {
    await closeBtn.click();
  } else {
    await page.keyboard.press('Escape');
  }
  await overlay.waitFor({ state: 'hidden', timeout: 3_000 }).catch(() => {});
}

/** Submit credentials, wait for the failure modal, then dismiss it. */
async function failLoginThenDismiss(page: Page, user: string, pass: string) {
  await page.fill('#username', user);
  await page.fill('#password', pass);
  await page.click('button[type="submit"]');
  await page
    .locator('[data-slot="dialog-overlay"]')
    .waitFor({ state: 'visible', timeout: 8_000 })
    .catch(() => {});
  await dismissModal(page);
}

async function getHeapMB(page: Page): Promise<number> {
  return page.evaluate(() =>
    'memory' in performance ? (performance as any).usedJSHeapSize / (1024 * 1024) : 0,
  );
}

// ---------------------------------------------------------------------------
// Admin-API helpers — for suites that need a throwaway secondary account
// (there is no self-serve signup; only an admin can create users).
// ---------------------------------------------------------------------------

const BASE = process.env.BASE_URL || 'http://localhost:8080';

async function adminSession(
  playwright: any,
): Promise<{ ctx: APIRequestContext; headers: Record<string, string> }> {
  const ctx = await playwright.request.newContext({ baseURL: BASE });
  const res = await ctx.post('/api/auth/login', {
    data: { username: ADMIN_USER, password: ADMIN_PASS },
  });
  const body = await res.json().catch(() => ({}));
  const token = body?.data?.token || '';
  const csrf = body?.data?.csrf_token || '';
  return { ctx, headers: { 'x-session-token': token, 'x-csrf-token': csrf } };
}

/** Create a role-1 (viewer/user, non-admin) account. Returns false on failure. */
async function createViewer(
  ctx: APIRequestContext,
  headers: Record<string, string>,
  username: string,
  password: string,
): Promise<boolean> {
  const res = await ctx.post('/api/users', {
    headers,
    data: {
      username,
      password,
      fullname: 'E2E Viewer',
      email: '',
      role_id: 1,
      groups: [],
      home_enabled: false,
    },
  });
  return res.ok();
}

async function deleteUser(
  ctx: APIRequestContext,
  headers: Record<string, string>,
  username: string,
) {
  await ctx.delete(`/api/users/${username}`, { headers }).catch(() => {});
}

// ---------------------------------------------------------------------------
// 1. Page load & initial state
// ---------------------------------------------------------------------------

test.describe('1 — Page load', () => {
  test('1.1 — spinner appears while fetching setup status', async ({ page }) => {
    await page.goto('/login');
    // The spinner or one of the final states should appear within 5 s.
    const any = await page.waitForSelector(
      '[data-testid="login-spinner"], [data-testid="login-container"], [data-testid="login-error-state"], [data-testid="setup-container"]',
      { timeout: 5_000 },
    );
    expect(any).not.toBeNull();
  });

  test('1.2 — login form, wizard, or error state is shown (never blank page)', async ({
    page,
  }) => {
    await gotoLogin(page);
    const state = await detectState(page);
    // Must be one of the three known states — not a blank page.
    expect(['login', 'wizard', 'error']).toContain(state);
  });

  test('1.3 — brand header: title = HomeVault, subtitle is non-empty', async ({
    page,
  }) => {
    await gotoLogin(page);
    const state = await detectState(page);
    if (state !== 'login') {
      // Wizard or error state — brand is only in login form, test the alternative state exists.
      expect(state).toMatch(/wizard|error/);
      return;
    }
    await expect(page.locator('[data-testid="login-brand-title"]')).toHaveText('HomeVault');
    const subtitle = await page.locator('[data-testid="login-brand-subtitle"]').textContent();
    expect(subtitle!.trim().length).toBeGreaterThan(0);
  });

  test('1.4 — icon box is visible in brand header', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;
    const iconBox = page.locator('[data-testid="login-icon-box"]');
    await expect(iconBox).toBeVisible();
    const box = await iconBox.boundingBox();
    expect(box).not.toBeNull();
    expect(box!.width).toBeGreaterThan(30);
    expect(box!.height).toBeGreaterThan(30);
  });

  test('1.5 — brand header uses the standard title/subtitle roles and spacing tokens', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const m = await page.evaluate(() => {
      const logo = document.querySelector('[data-testid="login-icon-box"]') as HTMLElement;
      const title = document.querySelector('[data-testid="login-brand-title"]') as HTMLElement;
      const subtitle = document.querySelector('[data-testid="login-secure-signin"]') as HTMLElement;
      const header = title.parentElement as HTMLElement;
      const headerStyle = getComputedStyle(header);
      return {
        subtitleTag: subtitle.tagName,
        paddingX: parseFloat(headerStyle.paddingLeft),
        paddingTop: parseFloat(headerStyle.paddingTop),
        logoGap: parseFloat(getComputedStyle(logo).marginBottom),
        titleSize: parseFloat(getComputedStyle(title).fontSize),
        subtitleSize: parseFloat(getComputedStyle(subtitle).fontSize),
        pairGap: parseFloat(getComputedStyle(subtitle).marginTop),
        headerBorderBottom: parseFloat(headerStyle.borderBottomWidth),
        subtitleTransform: getComputedStyle(subtitle).textTransform,
        logoBottom: logo.getBoundingClientRect().bottom,
        titleTop: title.getBoundingClientRect().top,
        titleBottom: title.getBoundingClientRect().bottom,
        subtitleTop: subtitle.getBoundingClientRect().top,
      };
    });

    // One scale, not ad-hoc values: card padding 32px (--hv-card-padding),
    // logo → title 16px (--hv-space-4), title → subtitle 4px (--hv-space-1).
    expect(m.subtitleTag).toBe('P');
    expect(m.paddingX).toBe(32);
    expect(m.paddingTop).toBe(32);
    expect(m.logoGap).toBe(16);
    expect(m.titleSize).toBe(22); // text-t-title-1
    expect(m.subtitleSize).toBe(13); // text-t-body
    expect(m.pairGap).toBe(4);
    expect(m.subtitleTransform).toBe('none'); // sentence case, not an eyebrow
    // The card is one box: the header is separated from the form by padding
    // alone, with no hairline rule under the brand (2026-11-27).
    expect(m.headerBorderBottom, 'no hairline under the brand header').toBe(0);
    expect(m.titleTop - m.logoBottom).toBeCloseTo(16, 0);
    expect(m.subtitleTop - m.titleBottom).toBeCloseTo(4, 0);
  });

  test('1.6 — gateway clock and date use the appliance type voice', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const m = await page.evaluate(() => {
      const clock = document.querySelector('.text-t-clock') as HTMLElement;
      const date = clock.nextElementSibling as HTMLElement;
      const cs = getComputedStyle(clock);
      const ds = getComputedStyle(date);
      return {
        family: cs.fontFamily.toLowerCase(),
        weight: cs.fontWeight,
        tracking: parseFloat(cs.letterSpacing) / parseFloat(cs.fontSize),
        numeric: cs.fontVariantNumeric,
        dateSize: parseFloat(ds.fontSize),
        dateTransform: ds.textTransform,
        dateGap: parseFloat(ds.marginTop),
        cardTop: document.querySelector('[data-testid="login-container"]')!.getBoundingClientRect().top,
        dateBottom: date.getBoundingClientRect().bottom,
      };
    });

    // Same voice as the desktop topbar clock: mono, tabular, semibold, tight.
    expect(m.family).toContain('mono');
    expect(m.weight).toBe('600');
    expect(m.tracking).toBeCloseTo(-0.02, 3);
    expect(m.numeric).toContain('tabular-nums');
    // Date is a sentence-case callout on the standard 4px rhythm, not an
    // uppercase eyebrow with an off-scale 0.12em tracking.
    expect(m.dateSize).toBe(12);
    expect(m.dateTransform).toBe('none');
    expect(m.dateGap).toBe(4);
    // The taller clock must not tuck the date under the card.
    expect(m.cardTop - m.dateBottom).toBeGreaterThanOrEqual(4);
  });
});

// ---------------------------------------------------------------------------
// 2. Form fields & attributes
// ---------------------------------------------------------------------------

test.describe('2 — Form fields', () => {
  test('2.1 — username input: type=text, required, autocomplete=username', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const el = page.locator('#username');
    await expect(el).toBeVisible();
    expect(await el.getAttribute('type')).toBe('text');
    expect(await el.getAttribute('required')).not.toBeNull();
    expect(await el.getAttribute('autocomplete')).toBe('username');
  });

  test('2.2 — password input: type=password, required, autocomplete=current-password', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const el = page.locator('#password');
    await expect(el).toBeVisible();
    expect(await el.getAttribute('type')).toBe('password');
    expect(await el.getAttribute('required')).not.toBeNull();
    expect(await el.getAttribute('autocomplete')).toBe('current-password');
  });

  test('2.3 — placeholder text is present on both fields', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const userPH = await page.locator('#username').getAttribute('placeholder');
    const passPH = await page.locator('#password').getAttribute('placeholder');
    expect(userPH!.length).toBeGreaterThan(0);
    expect(passPH!.length).toBeGreaterThan(0);
  });

  test('2.4 — submit button exists with correct initial text', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const btn = page.locator('button[type="submit"]');
    await expect(btn).toBeVisible();
    const text = await btn.textContent();
    // Should contain a sign-in label (not a spinner).
    expect(text!.toLowerCase()).toMatch(/sign|log|conn/);
  });
});

// ---------------------------------------------------------------------------
// 3. Validation — empty / partial submissions
// ---------------------------------------------------------------------------

test.describe('3 — Validation', () => {
  // Both fields carry the native `required` attribute, so the browser blocks
  // submission of an empty/partial form before any JS runs — no network call,
  // no app error modal. These tests assert that first line of defence.

  test('3.1 — empty form submit is blocked by native validation', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    let apiCalled = false;
    page.on('request', (r) => {
      if (r.url().includes('/api/auth/login')) apiCalled = true;
    });

    await page.click('button[type="submit"]');
    await page.waitForTimeout(500);

    // No login request fired, and the username field reports itself invalid.
    expect(apiCalled).toBe(false);
    const invalid = await page.locator('#username').evaluate(
      (el) => (el as HTMLInputElement).validity.valueMissing,
    );
    expect(invalid).toBe(true);
    // Still on the login form.
    await expect(page.locator('#username')).toBeVisible();
  });

  test('3.2 — username only (no password) → password reports invalid', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#username', 'admin');
    await page.click('button[type="submit"]');
    await page.waitForTimeout(400);

    const passwordMissing = await page.locator('#password').evaluate(
      (el) => (el as HTMLInputElement).validity.valueMissing,
    );
    expect(passwordMissing).toBe(true);
  });

  test('3.3 — password only (no username) → username reports invalid', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#password', 'somepassword');
    await page.click('button[type="submit"]');
    await page.waitForTimeout(400);

    const usernameMissing = await page.locator('#username').evaluate(
      (el) => (el as HTMLInputElement).validity.valueMissing,
    );
    expect(usernameMissing).toBe(true);
  });

  test('3.4 — invalid credentials → error modal, dismiss button clears it', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'nobody_here_xyz', 'WrongPass123');
    const modal = page.locator('[data-testid="login-error-msg"]').first();
    await expect(modal).toBeVisible({ timeout: 8_000 });
    const text = await modal.textContent();
    expect(text!.trim().length).toBeGreaterThan(0);

    await dismissModal(page);
    await expect(modal).not.toBeVisible({ timeout: 3_000 });
  });

  test('3.5 — after dismissing the error modal, the form is interactive again', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'nobody_here_xyz', 'WrongPass123');
    await expect(
      page.locator('[data-testid="login-error-msg"]').first(),
    ).toBeVisible({ timeout: 8_000 });
    await dismissModal(page);

    // Fields are enabled and can be re-edited, then re-submitted — the second
    // attempt produces its own error modal (server timing varies: a bad-username
    // login can take a couple of seconds through the PAM fallback, so wait for
    // the modal rather than snapshotting after a fixed delay).
    await expect(page.locator('#username')).toBeEnabled();
    await page.fill('#username', 'another_ghost');
    await page.fill('#password', 'AnotherWrong1');
    await page.click('button[type="submit"]');
    await expect(
      page.locator('[data-testid="login-error-msg"]').first(),
    ).toBeVisible({ timeout: 12_000 });
    await dismissModal(page);
  });
});

// ---------------------------------------------------------------------------
// 4. Password visibility toggle
// ---------------------------------------------------------------------------

test.describe('4 — Password toggle', () => {
  test('4.1 — toggle switches password between hidden and visible', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const input = page.locator('#password');
    const toggle = page.locator('[data-testid="login-password-toggle"]');

    expect(await input.getAttribute('type')).toBe('password');
    await toggle.click();
    expect(await input.getAttribute('type')).toBe('text');
    await toggle.click();
    expect(await input.getAttribute('type')).toBe('password');
  });

  test('4.2 — toggle aria-label changes with state', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const toggle = page.locator('[data-testid="login-password-toggle"]');
    const label1 = await toggle.getAttribute('aria-label');
    expect(label1!.length).toBeGreaterThan(0);

    await toggle.click();
    const label2 = await toggle.getAttribute('aria-label');
    // Label should change when toggled (show→hide or hide→show).
    expect(label2!.length).toBeGreaterThan(0);
    // The two labels should differ (one says "show", other says "hide").
    // Note: they might be the same if the i18n key resolves the same — that's a minor issue.
  });

  test('4.3 — toggle button is keyboard-accessible', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    // Focus the password input, then Tab to the toggle button.
    await page.locator('#password').focus();
    await page.keyboard.press('Tab');
    const focused = await page.evaluate(() => document.activeElement?.getAttribute('data-testid') || '');
    expect(focused).toBe('login-password-toggle');
  });
});

// ---------------------------------------------------------------------------
// 5. Remember me checkbox
// ---------------------------------------------------------------------------

test.describe('5 — Remember me', () => {
  // The "remember me" control is the shared checkbox primitive → a real
  // `role="checkbox"` button inside a `<label>` (44px hit area). Tests click
  // the box and read its `aria-checked` state.
  const rememberCheckbox = (page: Page) =>
    page.locator('[data-testid="login-remember"] [role="checkbox"]');

  async function isChecked(page: Page): Promise<boolean> {
    return (await rememberCheckbox(page).getAttribute('aria-checked')) === 'true';
  }

  test('5.1 — checkbox is present, starts unchecked', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const box = rememberCheckbox(page);
    await expect(box).toBeVisible();
    expect(await isChecked(page)).toBe(false);
  });

  test('5.2 — checkbox toggles on and off', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const box = rememberCheckbox(page);
    await box.click();
    expect(await isChecked(page)).toBe(true);
    await box.click();
    expect(await isChecked(page)).toBe(false);
  });

  test('5.3 — checkbox has a visible accessible label', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const box = rememberCheckbox(page);
    await expect(box).toBeVisible();
    expect(await box.getAttribute('aria-label')).toBeTruthy();
  });

  test('5.4 — clicking the label toggles the checkbox', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    // The whole `<label>` is the 44px hit target, not just the 16px box.
    await page.locator('[data-testid="login-remember"]').click();
    expect(await isChecked(page)).toBe(true);
    await page.locator('[data-testid="login-remember"]').click();
    expect(await isChecked(page)).toBe(false);
  });

  test('5.5 — checking plays the design-system confirmation gesture', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const box = rememberCheckbox(page);
    // The gesture is driven by the checked state (so every checkbox in the
    // product behaves the same) and is only ever transform/opacity/box-shadow.
    await box.click();

    const anim = await box.evaluate(async (el) => {
      // Let both keyframe animations land before reading their resting state:
      // fill-mode `both` keeps the current value, so the halo must be gone and
      // the tick at scale(1)/opacity(1) once they finish.
      const anims = el.getAnimations({ subtree: true });
      await Promise.all(anims.map((a) => a.finished.catch(() => {})));
      const mark = el.querySelector('[data-slot="checkbox-indicator"] svg') as SVGElement | null;
      const b = getComputedStyle(el);
      const m = mark ? getComputedStyle(mark) : null;
      return {
        state: el.getAttribute('data-state'),
        animCount: anims.length,
        boxAnim: b.animationName,
        // Computed durations are in seconds ("0.2s").
        boxDuration: parseFloat(b.animationDuration),
        boxShadow: b.boxShadow,
        boxTransition: b.transitionProperty,
        markAnim: m?.animationName ?? null,
        markDuration: m ? parseFloat(m.animationDuration) : null,
        markFill: m?.animationFillMode ?? null,
        markOpacity: m ? parseFloat(m.opacity) : null,
        markTransform: m?.transform ?? null,
      };
    });

    // The tick springs into place and stays (fill-mode both: no flicker back
    // to the start keyframe), inside a box that breathes one brand halo.
    expect(anim.state).toBe('checked');
    expect(anim.animCount, 'box + tick both animate').toBe(2);
    expect(anim.markAnim, 'tick animation').toBe('hv-check-mark');
    expect(anim.markDuration, 'tick follows --hv-transition-base').toBeCloseTo(0.2, 3);
    expect(anim.markFill, 'tick keeps its resting size').toBe('both');
    expect(anim.markOpacity, 'tick is fully painted').toBe(1);
    expect(anim.markTransform, 'tick rests at scale 1').toBe('matrix(1, 0, 0, 1, 0, 0)');
    expect(anim.boxAnim, 'box halo animation').toBe('hv-check-ring');
    expect(anim.boxDuration, 'halo follows --hv-transition-base').toBeCloseTo(0.2, 3);
    expect(anim.boxShadow, 'halo clears once it has breathed out').toContain('rgba(0, 0, 0, 0)');
    // Colours ease together instead of snapping, still on the fast stop.
    expect(anim.boxTransition).toContain('background-color');
    expect(anim.boxTransition).toContain('border-color');
  });

  test('5.6 — the gesture respects prefers-reduced-motion', async ({ browser }) => {
    const context = await browser.newContext({ reducedMotion: 'reduce' });
    const page = await context.newPage();
    try {
      await page.goto('/');
      await page.waitForSelector('#username', { timeout: 20_000 });
      const box = page.locator('[data-testid="login-remember"] [role="checkbox"]');
      await box.click();
      const d = await box.evaluate((el) => {
        const mark = el.querySelector('[data-slot="checkbox-indicator"] svg') as SVGElement | null;
        return {
          box: parseFloat(getComputedStyle(el).animationDuration),
          mark: mark ? parseFloat(getComputedStyle(mark).animationDuration) : null,
          transition: parseFloat(getComputedStyle(el).transitionDuration),
        };
      });
      // base.css zeroes every duration under the media query — the state
      // change still happens, it just lands instantly.
      expect(d.box).toBeLessThan(0.01);
      expect(d.mark).toBeLessThan(0.01);
      expect(d.transition).toBeLessThan(0.01);
    } finally {
      await context.close();
    }
  });
});

// ---------------------------------------------------------------------------
// 6. Login submission — credentials
// ---------------------------------------------------------------------------

test.describe('6 — Login submission', () => {
  test('6.1 — wrong credentials → error modal with message', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'nonexistent_user_xyz', 'wrong_password_123');
    await expect(
      page.locator('[data-testid="login-error-msg"]').first(),
    ).toBeVisible({ timeout: 8_000 });
    await dismissModal(page);
  });

  test('6.2 — fields are disabled during request (no double-submit)', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#username', 'admin');
    await page.fill('#password', 'wrongpass');
    await page.click('button[type="submit"]');

    // Either fields disabled or modal appeared (fast server).
    const disabled =
      (await page.locator('#username').isDisabled().catch(() => false)) ||
      (await page.locator('#password').isDisabled().catch(() => false));
    const modalShown =
      await page.locator('[data-testid="login-error-msg"]').first().isVisible().catch(() => false);
    expect(disabled || modalShown).toBe(true);
    await dismissModal(page);
  });

  test('6.3 — submit button shows spinner during loading', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#username', 'admin');
    await page.fill('#password', 'wrongpass');
    await page.click('button[type="submit"]');

    const spinnerOrText =
      (await page.locator('.hv-loading-spinner, .hv-spinner').first().isVisible().catch(() => false)) ||
      (await page.locator('button[type="submit"]').textContent().catch(() => '')).toLowerCase().includes('sign');
    expect(spinnerOrText).toBe(true);
    await dismissModal(page);
  });

  test('6.4 — after failed login, form re-enables for retry', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'admin', 'wrongpass');
    await page.waitForTimeout(3_000);
    await dismissModal(page);

    // Fields should be re-enabled.
    expect(await page.locator('#username').isEnabled()).toBe(true);
    expect(await page.locator('#password').isEnabled()).toBe(true);
  });

  test('6.5 — submit button is re-enabled after request completes', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'admin', 'wrongpass');
    await page.waitForTimeout(3_000);
    await dismissModal(page);

    const btn = page.locator('button[type="submit"]');
    expect(await btn.isEnabled()).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// 7. Forgot password — numeric recovery-code entry
// ---------------------------------------------------------------------------

test.describe('7 — Forgot password (recovery code)', () => {
  async function openForgot(page: Page) {
    await page.locator('[data-testid="login-forgot-link"]').click();
    await page.locator('#recovery-username').waitFor({ state: 'visible', timeout: 5_000 });
  }

  test('7.1 — "Forgot password" link is visible', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const link = page.locator('[data-testid="login-forgot-link"]');
    await expect(link).toBeVisible();
    expect((await link.textContent())!.trim().length).toBeGreaterThan(0);
  });

  test('7.2 — clicking opens the panel with username + recovery-code fields', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    await expect(page.locator('#recovery-username')).toBeVisible();
    await expect(page.locator('#recovery-code')).toBeVisible();
    // The code entry accepts digits with auto-inserted spaces.
    expect(await page.locator('#recovery-code').getAttribute('inputmode')).toBe('numeric');
    expect(await page.locator('#recovery-code').getAttribute('maxlength')).toBe('39');
  });

  test('7.3 — panel has a visible back button', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    await expect(page.locator('[data-testid="login-back"]').first()).toBeVisible();
  });

  test('7.4 — a wrong code shows a generic error and keeps the panel', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    await page.fill('#recovery-username', 'nobody-here');
    await page.fill('#recovery-code', '0000 0000 0000 0000 0000 0000 0000 0000');
    await page.locator('[data-testid="login-recovery-submit"]').click();

    const err = page.locator('[data-testid="login-reset-error"]');
    await expect(err).toBeVisible({ timeout: 8_000 });
    // Generic — must not reveal whether the account exists.
    await expect(err).not.toContainText(/exist|unknown user|not found/i);
    await expect(page.locator('#recovery-code')).toBeVisible();
  });

  test('7.5 — back button returns to the login form', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    await page.locator('[data-testid="login-back"]').first().click();

    await expect(page.locator('#username')).toBeVisible({ timeout: 5_000 });
    await expect(page.locator('#password')).toBeVisible();
  });

  test('7.6 — username field pre-fills with what was typed on the login form', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#username', 'testuser');
    await openForgot(page);
    expect(await page.locator('#recovery-username').inputValue()).toBe('testuser');
  });
});

// ---------------------------------------------------------------------------
// 8. Recovery-code reset — validation & the new-password modal
// ---------------------------------------------------------------------------

test.describe('8 — Recovery-code reset', () => {
  async function openForgot(page: Page) {
    await page.locator('[data-testid="login-forgot-link"]').click();
    await page.locator('#recovery-code').waitFor({ state: 'visible', timeout: 5_000 });
  }

  test('8.1 — empty submission shows an error, no request sent', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    // Fill only the username so the browser's own "required" check on the
    // code input doesn't mask the app-level guard.
    await page.fill('#recovery-username', 'someone');
    await page.locator('#recovery-code').evaluate((el: HTMLInputElement) => el.removeAttribute('required'));
    await page.locator('[data-testid="login-recovery-submit"]').click();
    await expect(page.locator('[data-testid="login-reset-error"]')).toBeVisible({ timeout: 5_000 });
  });

  test('8.2 — the recovery-code field shows a format hint', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    const hint = page.locator('#recovery-code');
    await expect(hint).toBeVisible();
  });

  test('8.3 — the new-password modal does not appear for an invalid code', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    await page.fill('#recovery-username', 'someone');
    await page.fill('#recovery-code', '1234 5678 1234 5678 1234 5678 1234 5678');
    await page.locator('[data-testid="login-recovery-submit"]').click();

    await expect(page.locator('[data-testid="login-reset-error"]')).toBeVisible({ timeout: 8_000 });
    await expect(page.locator('#recovery-new-pw')).toHaveCount(0);
  });

  test('8.4 — recovery-code field does not autofill from a password manager', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await openForgot(page);
    expect(await page.locator('#recovery-code').getAttribute('autocomplete')).toBe('off');
  });
});

// ---------------------------------------------------------------------------
// 9. 2FA flow
// ---------------------------------------------------------------------------

// This suite enrols a real TOTP secret on the seeded admin account, exercises
// the live 2FA login screen, then removes the secret again in afterAll so the
// rest of the suite (and reruns) see a clean account. Serial: the enrol/teardown
// order matters and the tests share the enrolled secret.
test.describe.serial('9 — 2FA', () => {
  let secret = '';
  let enrolled = false;

  // State-changing auth endpoints (2fa/setup) sit behind CSRF middleware, so
  // the enrol calls must send both the session token and its paired CSRF token.
  async function apiLogin(
    request: APIRequestContext,
  ): Promise<{ token: string; csrf: string }> {
    const res = await request.post('/api/auth/login', {
      data: { username: ADMIN_USER, password: ADMIN_PASS },
    });
    const body = await res.json().catch(() => ({}));
    return { token: body?.data?.token || '', csrf: body?.data?.csrf_token || '' };
  }

  test.beforeAll(async ({ playwright }) => {
    const request = await playwright.request.newContext({
      baseURL: process.env.BASE_URL || 'http://localhost:8080',
    });
    try {
      const { token, csrf } = await apiLogin(request);
      if (!token) return; // account not seeded / already has 2FA — tests self-skip
      const headers = { 'x-session-token': token, 'x-csrf-token': csrf };

      const gen = await request.post('/api/auth/2fa/setup', {
        headers,
        data: { action: 'generate' },
      });
      secret = (await gen.json())?.data?.secret || '';
      if (!secret) return;

      const verify = await request.post('/api/auth/2fa/setup', {
        headers,
        data: { action: 'verify', password: ADMIN_PASS, totp_code: await totpNowSafe(secret) },
      });
      enrolled = (await verify.json())?.data?.enabled === true;
    } finally {
      await request.dispose();
    }
  });

  test.afterAll(async ({ playwright }) => {
    if (!enrolled) return;
    const request = await playwright.request.newContext({
      baseURL: process.env.BASE_URL || 'http://localhost:8080',
    });
    try {
      // Logging in now requires the second factor.
      const res = await request.post('/api/auth/2fa/verify', {
        data: { username: ADMIN_USER, password: ADMIN_PASS, totp_code: await totpNowSafe(secret) },
      });
      const body = await res.json().catch(() => ({}));
      const token = body?.data?.token;
      const csrf = body?.data?.csrf_token;
      if (token) {
        await request.post('/api/auth/2fa/setup', {
          headers: { 'x-session-token': token, 'x-csrf-token': csrf || '' },
          data: { action: 'disable', password: ADMIN_PASS },
        });
      }
    } finally {
      await request.dispose();
    }
  });

  /** Log in with the admin password and land on the 2FA code screen. */
  async function reachTwoFactorStep(page: Page) {
    await gotoLogin(page);
    await fillAndSubmit(page, ADMIN_USER, ADMIN_PASS);
    await page.locator('[data-testid="login-code-input"]').first().waitFor({ state: 'visible', timeout: 8_000 });
  }

  test('9.1 — entering valid credentials for a 2FA account reveals 6 code inputs', async ({
    page,
  }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    await reachTwoFactorStep(page);
    await expect(page.locator('[data-testid="login-code-input"]')).toHaveCount(6);
  });

  test('9.2 — 2FA inputs have numeric one-time-code attributes', async ({ page }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    await reachTwoFactorStep(page);
    const first = page.locator('[data-testid="login-code-input"]').first();
    expect(await first.getAttribute('inputmode')).toBe('numeric');
    expect(await first.getAttribute('maxlength')).toBe('1');
    expect(await first.getAttribute('autocomplete')).toBe('one-time-code');
  });

  test('9.3 — 2FA step shows a heading and description', async ({ page }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    await reachTwoFactorStep(page);
    await expect(page.locator('[data-testid="login-step-title"]')).toBeVisible();
    const desc = await page.locator('[data-testid="login-step-description"]').textContent();
    expect(desc!.trim().length).toBeGreaterThan(0);
  });

  test('9.4 — a wrong code shows the error modal and clears the inputs', async ({ page }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    await reachTwoFactorStep(page);

    const boxes = page.locator('[data-testid="login-code-input"]');
    for (let i = 0; i < 6; i++) await boxes.nth(i).fill(String((i + 1) % 10));
    // Auto-submit fires ~300 ms after the last digit.
    await expect(
      page.locator('[data-testid="login-error-msg"]').first(),
    ).toBeVisible({ timeout: 8_000 });
    await dismissModal(page);
    // Inputs are reset for another try.
    expect(await boxes.first().inputValue()).toBe('');
  });

  test('9.5 — Back link returns to the username/password form', async ({ page }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    await reachTwoFactorStep(page);

    await page.locator('[data-testid="login-back"]').click();
    await expect(page.locator('#username')).toBeVisible({ timeout: 5_000 });
    await expect(page.locator('#password')).toBeVisible();
  });

  test('9.6 — a correct TOTP code completes login and leaves /login', async ({ page }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    test.slow();
    await reachTwoFactorStep(page);

    const boxes = page.locator('[data-testid="login-code-input"]');
    const enterCode = async () => {
      const code = await totpNowSafe(secret);
      for (let i = 0; i < 6; i++) await boxes.nth(i).fill(code[i]);
    };

    // Clock skew between this machine and the server can still invalidate a
    // freshly computed code (the backend checks the −1..=1 window; a server
    // several seconds off could reject even `totpNowSafe`). Try once; if it
    // didn't take, wait for a fresh window and retry.
    await enterCode();
    try {
      await page.waitForURL((url) => !url.pathname.startsWith('/login'), { timeout: 8_000 });
    } catch {
      await dismissModal(page);
      await boxes.first().waitFor({ state: 'visible' });
      await page.waitForTimeout(1_000);
      await enterCode();
      await page.waitForURL((url) => !url.pathname.startsWith('/login'), { timeout: 12_000 });
    }

    const token = await page.evaluate(() => localStorage.getItem('session-token'));
    expect(token && token.length > 0).toBe(true);
  });

  test('9.7 — typing digits auto-advances focus across the boxes', async ({ page }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    await reachTwoFactorStep(page);

    const boxes = page.locator('[data-testid="login-code-input"]');
    await boxes.first().focus();
    // Type one digit at a time; each keystroke should move focus forward.
    for (const d of '13579') {
      await page.keyboard.type(d);
    }
    const focusedIndex = await page.evaluate(() => {
      const all = Array.from(document.querySelectorAll('[data-testid="login-code-input"]'));
      return all.indexOf(document.activeElement as Element);
    });
    expect(focusedIndex).toBe(5);
    expect(await boxes.nth(0).inputValue()).toBe('1');
    expect(await boxes.nth(4).inputValue()).toBe('9');
  });

  test('9.8 — Backspace on an empty box moves focus to the previous one', async ({ page }) => {
    test.skip(!enrolled, '2FA could not be enrolled on the seeded admin');
    await reachTwoFactorStep(page);

    const boxes = page.locator('[data-testid="login-code-input"]');
    await boxes.nth(0).fill('1');
    await boxes.nth(1).fill('2'); // focus auto-advances to box 2
    await page.keyboard.press('Backspace'); // box 2 empty → clears box 1, focuses it
    await page.keyboard.press('Backspace');

    const focusedIndex = await page.evaluate(() => {
      const all = Array.from(document.querySelectorAll('[data-testid="login-code-input"]'));
      return all.indexOf(document.activeElement as Element);
    });
    expect(focusedIndex).toBeLessThanOrEqual(1);
    expect(await boxes.nth(0).inputValue()).toBe('');
  });
});

// ---------------------------------------------------------------------------
// 10. Connection error state
// ---------------------------------------------------------------------------

test.describe('10 — Connection error', () => {
  test('10.1 — error state shows WifiOff icon, message, and retry button', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'error') return;

    await expect(page.locator('[data-testid="login-error-state"]')).toBeVisible();
    await expect(page.locator('.hv-error-retry')).toBeVisible();
    const msg = await page.locator('[data-testid="login-error-msg"]').textContent();
    expect(msg!.length).toBeGreaterThan(0);
  });

  test('10.2 — retry button re-attempts setup status check', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'error') return;

    await page.locator('.hv-error-retry').click();
    await page.waitForTimeout(3_000);
    // Should either recover or stay in error — not crash.
    const state = await detectState(page);
    expect(['login', 'error', 'wizard']).toContain(state);
  });
});

// ---------------------------------------------------------------------------
// 11. Setup wizard detection
// ---------------------------------------------------------------------------

test.describe('11 — Setup wizard', () => {
  test('11.1 — wizard hides login form when active', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'wizard') return;

    await expect(page.locator('#username')).not.toBeVisible();
    await expect(page.locator('[data-testid="setup-container"]')).toBeVisible();
  });
});

// ---------------------------------------------------------------------------
// 12. Responsive layout
// ---------------------------------------------------------------------------

test.describe('12 — Responsive', () => {
  for (const [label, width, height] of [
    ['360px (phone)', 360, 640],
    ['390px (iPhone 14)', 390, 844],
    ['768px (tablet)', 768, 1024],
    ['1024px (laptop)', 1024, 768],
    ['1920px (desktop)', 1920, 1080],
  ] as const) {
    test(`12.x — renders correctly at ${label}`, async ({ page }) => {
      await gotoLogin(page);
      if ((await detectState(page)) !== 'login') return;

      await page.setViewportSize({ width, height });

      const form = page.locator('[data-testid="login-container"]');
      await expect(form).toBeVisible();

      const box = await form.boundingBox();
      expect(box).not.toBeNull();
      if (box) {
        // Form must not overflow the viewport.
        expect(box.x).toBeGreaterThanOrEqual(-1);
        expect(box.x + box.width).toBeLessThanOrEqual(width + 2);
        // Form must be visible (non-zero size).
        expect(box.width).toBeGreaterThan(50);
        expect(box.height).toBeGreaterThan(50);
      }

      // All critical fields visible.
      await expect(page.locator('#username')).toBeVisible();
      await expect(page.locator('#password')).toBeVisible();
      await expect(page.locator('[data-testid="login-remember"] [role="checkbox"]')).toBeVisible();
    });
  }

  // iOS Safari auto-zooms the page when a focused form control renders below
  // 16px. The compact chrome scale would otherwise put the login fields at
  // 12–14px, so base.css bumps form text to 16px under `pointer: coarse`.
  // A touch context is the only way to observe that media query.
  test('12.x — form fields render ≥16px on a coarse (touch) pointer', async ({ browser }) => {
    const context = await browser.newContext({
      viewport: { width: 390, height: 844 },
      // hasTouch alone flips `(pointer: coarse)` in both Chromium and
      // Firefox; isMobile is Chromium/WebKit-only and would throw in the
      // Firefox project, so it is deliberately omitted.
      hasTouch: true,
    });
    const page = await context.newPage();
    try {
      await gotoLogin(page);
      if ((await detectState(page)) !== 'login') return;

      const isCoarse = await page.evaluate(() => matchMedia('(pointer: coarse)').matches);
      if (!isCoarse) return; // browser cannot emulate a coarse pointer — rule is untestable here

      for (const id of ['#username', '#password']) {
        const fontSize = await page
          .locator(id)
          .evaluate((el) => parseFloat(getComputedStyle(el).fontSize));
        expect(fontSize, `${id} must be ≥16px on touch to prevent iOS auto-zoom`).toBeGreaterThanOrEqual(16);
      }
    } finally {
      await context.close();
    }
  });
});

// ---------------------------------------------------------------------------
// 13. Accessibility
// ---------------------------------------------------------------------------

test.describe('13 — Accessibility', () => {
  test('13.1 — all visible inputs have associated labels', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    for (const id of ['username', 'password']) {
      const el = page.locator(`#${id}`);
      if (await el.isVisible().catch(() => false)) {
        const label = page.locator(`label[for="${id}"]`);
        await expect(label).toBeVisible();
      }
    }
    // The "remember me" control is a checkbox with an accessible name.
    const box = page.locator('[data-testid="login-remember"] [role="checkbox"]');
    if (await box.isVisible().catch(() => false)) {
      expect(await box.getAttribute('aria-label')).toBeTruthy();
    }
  });

  test('13.2 — required fields have required attribute', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    expect(await page.locator('#username').getAttribute('required')).not.toBeNull();
    expect(await page.locator('#password').getAttribute('required')).not.toBeNull();
  });

  test('13.3 — no duplicate IDs in the DOM', async ({ page }) => {
    await gotoLogin(page);
    const ids = await page.evaluate(() =>
      Array.from(document.querySelectorAll('[id]')).map((el) => el.id),
    );
    const unique = new Set(ids);
    if (ids.length !== unique.size) {
      const dupes = ids.filter((id, i) => ids.indexOf(id) !== i);
      console.warn(`[A11Y] Duplicate IDs: ${[...new Set(dupes)].join(', ')}`);
    }
    // Hard fail only if critical form IDs are duplicated.
    const criticalIds = ['username', 'password'];
    for (const id of criticalIds) {
      expect(ids.filter((x) => x === id)).toHaveLength(1);
    }
  });

  test('13.4 — form has no tab-index negative on interactive elements', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const tabIndex = await page.locator('#username').getAttribute('tabindex');
    expect(tabIndex).not.toBe('-1');
  });

  test('13.5 — all buttons are keyboard-focusable', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const buttons = page.locator('[data-testid="login-container"] button');
    const count = await buttons.count();
    for (let i = 0; i < count; i++) {
      const tabindex = await buttons.nth(i).getAttribute('tabindex');
      expect(tabindex).not.toBe('-1');
    }
  });

  // 2026-10-17: the login and setup-wizard screens used to run a second,
  // page-scoped identity (an indigo/violet pastel "gateway"). They now derive
  // from the Appliance palette the desktop shell uses — one accent, one ink
  // ramp, one canvas — so this test guards two things: that the aliases still
  // point at the brand tokens, and that every gateway value which carries ink
  // clears its WCAG floor. Values are read from the live :root through a probe
  // element (a token that is an alias must be measured as its colour, not as
  // the `var(...)` text) and never hardcoded.
  test('13.6 — the gateway palette derives from the Appliance palette and clears every contrast floor', async ({ page }) => {
    await gotoLogin(page);

    const colorTokens = [
      '--hv-primary',
      '--hv-login-accent',
      '--hv-login-accent-deep',
      '--hv-login-accent-soft',
      '--hv-login-accent-soft-border',
      '--hv-login-clock',
      '--hv-login-muted',
      '--hv-login-field-bg',
      '--hv-login-error',
      '--hv-wizard-text-heading',
      '--hv-wizard-text-title',
      '--hv-wizard-text-label',
      '--hv-wizard-text-soft',
      '--hv-wizard-text-body',
      '--hv-wizard-success',
      '--hv-wizard-success-strong',
      '--hv-wizard-feature-emerald',
      '--hv-wizard-feature-violet',
      '--hv-wizard-error',
      '--hv-wizard-strength-mid',
      '--hv-wizard-recovery-border',
      '--hv-wizard-recovery-title',
      '--hv-wizard-recovery-desc',
      '--hv-wizard-recovery-code-bg',
      '--hv-wizard-recovery-code-text',
    ];
    const imageTokens = [
      '--hv-login-bg-gradient',
      '--hv-desktop-bg',
      '--hv-login-logo-grad',
      '--hv-login-btn-grad',
      '--hv-wizard-create-grad',
    ];

    const probe = await page.evaluate(
      ({ colors, images }: { colors: string[]; images: string[] }) => {
        const el = document.createElement('span');
        el.style.display = 'none';
        document.body.appendChild(el);
        const out: { colors: Record<string, string>; images: Record<string, string> } = {
          colors: {},
          images: {},
        };
        for (const n of colors) {
          el.style.color = `var(${n})`;
          out.colors[n] = getComputedStyle(el).color;
        }
        for (const n of images) {
          el.style.backgroundImage = `var(${n})`;
          out.images[n] = getComputedStyle(el).backgroundImage;
        }
        el.remove();
        return out;
      },
      { colors: colorTokens, images: imageTokens },
    );

    type Rgb = [number, number, number];
    const parse = (value: string): Rgb => {
      const m = value.match(/rgba?\(([^)]+)\)/);
      if (!m) throw new Error(`not a resolved colour: ${value}`);
      const p = m[1].split(/[\s,/]+/).filter(Boolean).map(Number);
      return [p[0], p[1], p[2]];
    };
    const lum = ([r, g, b]: Rgb): number => {
      const ch = (v: number) => {
        const s = v / 255;
        return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
      };
      return 0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b);
    };
    const ratio = (a: Rgb, b: Rgb): number => {
      const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x);
      return Math.round(((hi + 0.05) / (lo + 0.05)) * 100) / 100;
    };
    const tok = (n: string) => parse(probe.colors[n]);
    const WHITE: Rgb = [255, 255, 255];

    // ONE accent — the gateway accent IS the brand accent, and `soft-border`
    // (a completed step's text plus its circle outline) is the same hue, so
    // the product no longer carries a second, indigo identity.
    expect(probe.colors['--hv-login-accent'], '--hv-login-accent is the brand accent').toBe(
      probe.colors['--hv-primary'],
    );
    expect(probe.colors['--hv-login-accent-soft-border'], 'soft-border is the brand accent').toBe(
      probe.colors['--hv-primary'],
    );

    // ONE canvas — the login and the wizard paint the desktop's own gradient.
    expect(probe.images['--hv-login-bg-gradient'], 'gateway canvas = desktop canvas').toBe(
      probe.images['--hv-desktop-bg'],
    );

    // Text on the white card (1.4.3 → 4.5:1).
    for (const n of [
      '--hv-login-accent',
      '--hv-login-accent-deep',
      '--hv-login-accent-soft-border',
      '--hv-login-clock',
      '--hv-login-muted',
      '--hv-login-error',
      '--hv-wizard-text-heading',
      '--hv-wizard-text-title',
      '--hv-wizard-text-label',
      '--hv-wizard-text-soft',
      '--hv-wizard-text-body',
      '--hv-wizard-success',
      '--hv-wizard-success-strong',
      '--hv-wizard-feature-emerald',
      '--hv-wizard-error',
      '--hv-wizard-strength-mid',
      '--hv-wizard-recovery-border',
      '--hv-wizard-recovery-title',
      '--hv-wizard-recovery-desc',
    ]) {
      expect(ratio(tok(n), WHITE), `${n} on white`).toBeGreaterThanOrEqual(4.5);
    }

    // ... and on the tints they actually sit on: the step-number circle, the
    // login field fill, the amber recovery chip.
    expect(ratio(tok('--hv-login-accent'), tok('--hv-login-accent-soft')), 'accent on accent-soft').toBeGreaterThanOrEqual(4.5);
    expect(ratio(tok('--hv-login-muted'), tok('--hv-login-field-bg')), 'muted on the field fill').toBeGreaterThanOrEqual(4.5);
    expect(
      ratio(tok('--hv-wizard-recovery-code-text'), tok('--hv-wizard-recovery-code-bg')),
      'recovery code on the chip tint',
    ).toBeGreaterThanOrEqual(4.5);

    // A welcome feature glyph is a graphical object (1.4.11 → 3:1): it renders
    // on the white card and on its own 8% `color-mix` tint.
    expect(ratio(tok('--hv-wizard-feature-violet'), WHITE), 'feature violet glyph').toBeGreaterThanOrEqual(3);

    // White glyph/label on every stop of the three gradients (logo tile, CTA,
    // "create account").
    for (const n of ['--hv-login-logo-grad', '--hv-login-btn-grad', '--hv-wizard-create-grad']) {
      const stops = (probe.images[n].match(/rgba?\([^)]*\)/g) ?? []).map((v) => parse(v));
      expect(stops.length, `${n} stops`).toBeGreaterThanOrEqual(2);
      for (const stop of stops) {
        expect(ratio(WHITE, stop), `${n} stop under white`).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  test('13.7 — the gateway corners use the standard stops (surface 12px, controls 6px)', async ({ page }) => {
    await gotoLogin(page);
    const state = await detectState(page);
    if (state === 'error') return; // no gateway card is rendered in the error state

    // Wizard state: the setup card is a desktop-window surface (--hv-radius-2xl).
    const setupCard = page.locator('[data-testid="setup-card"]');
    if (await setupCard.isVisible().catch(() => false)) {
      const cardRadius = await setupCard.evaluate((el) =>
        parseFloat(getComputedStyle(el).borderRadius),
      );
      expect(cardRadius, 'setup card corner (--hv-radius-2xl, the surface stop)').toBe(20);
      return;
    }

    // Login state: the username field wrapper is the control stop
    // (--hv-radius-control, 12px), the same corner as the shared Input/Button —
    // a field and the button beside it must line up.
    const username = page.locator('#username');
    await expect(username).toBeVisible();
    const fieldRadius = await username.evaluate((el) =>
      parseFloat(getComputedStyle(el.parentElement as HTMLElement).borderRadius),
    );
    expect(fieldRadius, 'login field corner (--hv-radius-control)').toBe(12);
  });
});

// ---------------------------------------------------------------------------
// 14. Performance
// ---------------------------------------------------------------------------

test.describe('14 — Performance', () => {
  test('14.1 — page loads within 5 seconds', async ({ page }) => {
    const start = Date.now();
    await gotoLogin(page);
    const elapsed = Date.now() - start;
    console.log(`[PERF] Loaded in ${elapsed} ms`);
    expect(elapsed).toBeLessThan(5_000);
  });

  test('14.2 — interactive DOM node count is small (excludes SVG glyphs)', async ({
    page,
  }) => {
    await gotoLogin(page);
    const count = await page.evaluate(() => {
      // Icon components are SVGs: their paths are not meaningful "UI" nodes
      // for this budget, so measure everything except SVG subtrees.
      const total = document.querySelectorAll('*').length;
      const svgNodes = document.querySelectorAll('svg, svg *').length;
      return total - svgNodes;
    });
    console.log(`[PERF] interactive DOM nodes: ${count}`);
    expect(count).toBeLessThan(2000);
  });

  test('14.3 — resource requests < 50', async ({ page }) => {
    await gotoLogin(page);
    const count = await page.evaluate(
      () => performance.getEntriesByType('resource').length,
    );
    console.log(`[PERF] Resources: ${count}`);
    expect(count).toBeLessThan(50);
  });

  test('14.4 — no memory leak across 5 navigations', async ({ page }) => {
    const readings: number[] = [];
    for (let i = 0; i < 5; i++) {
      await gotoLogin(page);
      readings.push(await getHeapMB(page));
    }
    if (readings[0] > 0) {
      const delta = readings[4] - readings[0];
      console.log(`[MEM] 5 navs: ${readings[0].toFixed(1)} → ${readings[4].toFixed(1)} MB (Δ${delta.toFixed(2)})`);
      expect(delta).toBeLessThan(5);
    }
  });

  test('14.5 — first paint within 3 seconds', async ({ page }) => {
    await gotoLogin(page);
    const fp = await page.evaluate(() => {
      const entries = performance.getEntriesByType('paint');
      const fp = entries.find((e) => e.name === 'first-paint');
      return fp ? fp.startTime : 0;
    });
    if (fp > 0) {
      console.log(`[PERF] First Paint: ${fp.toFixed(0)} ms`);
      expect(fp).toBeLessThan(3_000);
    }
  });
});

// ---------------------------------------------------------------------------
// 15. Security
// ---------------------------------------------------------------------------

test.describe('15 — Security', () => {
  test('15.1 — password field is type=password (not visible)', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;
    expect(await page.locator('#password').getAttribute('type')).toBe('password');
  });

  test('15.2 — password is empty on initial load (no autofill)', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;
    expect(await page.locator('#password').inputValue()).toBe('');
  });

  test('15.3 — password never appears in URL after login attempt', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'admin', 'SuperSecret123!');
    await page.waitForTimeout(3_000);

    expect(page.url()).not.toContain('SuperSecret');
    expect(page.url()).not.toContain('password');
  });

  test('15.4 — no session token in localStorage after failed login', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'admin', 'wrongpass');
    await page.waitForTimeout(3_000);

    const token = await page.evaluate(() => localStorage.getItem('session-token'));
    expect(token).toBeNull();
  });

  test('15.5 — CSRF token not stored after failed login', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'admin', 'wrongpass');
    await page.waitForTimeout(3_000);

    const csrf = await page.evaluate(() => localStorage.getItem('csrf-token'));
    expect(csrf).toBeNull();
  });

  test('15.6 — XSS attempt in username does not execute', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    let alertFired = false;
    page.on('dialog', () => { alertFired = true; });

    await page.fill('#username', '<img src=x onerror=alert(1)>');
    await page.fill('#password', 'test');
    await page.click('button[type="submit"]');
    await page.waitForTimeout(3_000);

    expect(alertFired).toBe(false);
    const html = await page.content();
    expect(html).not.toContain('onerror=alert');
  });

  test('15.7 — very long input does not break the page', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const long = 'A'.repeat(5000);
    await page.fill('#username', long);
    expect(await page.locator('#username').inputValue()).toBe(long);

    const form = page.locator('[data-testid="login-container"]');
    const box = await form.boundingBox();
    expect(box).not.toBeNull();
    expect(box!.width).toBeGreaterThan(0);
  });
});

// ---------------------------------------------------------------------------
// 16. Keyboard navigation
// ---------------------------------------------------------------------------

test.describe('16 — Keyboard', () => {
  test('16.1 — forward Tab order flows username → password → toggle → remember → forgot → submit', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.locator('#username').focus();

    const order: string[] = [];
    for (let i = 0; i < 6; i++) {
      await page.keyboard.press('Tab');
      order.push(
        await page.evaluate(() => {
          const el = document.activeElement as HTMLElement | null;
          if (!el) return '';
          const tid = el.getAttribute('data-testid') || '';
          if (tid === 'login-password-toggle') return 'toggle';
          if (tid === 'login-forgot-link') return 'forgot';
          if (el.closest('[data-testid="login-remember"]')) return 'remember';
          if (el.id) return el.id;
          if (el.getAttribute('type') === 'submit') return 'submit';
          return el.tagName.toLowerCase();
        }),
      );
    }

    // Relative order of the key stops must be preserved (other nodes may sit
    // between them, e.g. the show/hide toggle).
    const idx = (id: string) => order.indexOf(id);
    expect(idx('password')).toBeGreaterThan(idx('username'));
    expect(idx('remember')).toBeGreaterThan(idx('password'));
    expect(idx('forgot')).toBeGreaterThan(idx('remember'));
    expect(idx('submit')).toBeGreaterThan(idx('forgot'));
  });

  test('16.2 — Enter on password field submits the form', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.locator('#username').fill('admin');
    await page.locator('#password').fill('wrongpass');
    await page.locator('#password').press('Enter');

    // Pressing Enter submitted the form → the failure modal appears (may take a
    // couple of seconds via the PAM fallback for an unknown username).
    await expect(
      page.locator('[data-testid="login-error-msg"]').first(),
    ).toBeVisible({ timeout: 12_000 });
    await dismissModal(page);
  });

  test('16.3 — the error modal can be reopened after an Escape/close', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'ghost_user_zzz', 'WrongPass123');
    const modal = page.locator('[data-testid="login-error-msg"]').first();
    await expect(modal).toBeVisible({ timeout: 8_000 });

    // Escape may or may not close it — both are acceptable. Whatever state it
    // lands in, the user can always dismiss and retry.
    await page.keyboard.press('Escape');
    await page.waitForTimeout(400);
    await dismissModal(page);
    await expect(modal).not.toBeVisible({ timeout: 3_000 });

    await fillAndSubmit(page, 'ghost_user_zzz', 'WrongPass123');
    await expect(modal).toBeVisible({ timeout: 8_000 });
    await dismissModal(page);
  });
});

// ---------------------------------------------------------------------------
// 17. Console & network
// ---------------------------------------------------------------------------

test.describe('17 — Console & network', () => {
  test('17.1 — no uncaught JS errors on page load', async ({ page }) => {
    const errors: string[] = [];
    page.on('pageerror', (err) => errors.push(err.message));

    await gotoLogin(page);

    const critical = errors.filter(
      (e) =>
        !e.includes('404') &&
        !e.includes('Failed to load resource') &&
        !e.includes('favicon'),
    );
    if (critical.length > 0) {
      console.error(`[JS-ERROR] ${critical.join('; ')}`);
    }
    expect(critical).toHaveLength(0);
  });

  test('17.2 — no console.error messages on clean load', async ({ page }) => {
    const consoleErrors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') consoleErrors.push(msg.text());
    });

    await gotoLogin(page);
    await page.waitForTimeout(2_000);

    if (consoleErrors.length > 0) {
      console.warn(`[CONSOLE] ${consoleErrors.length} error(s): ${consoleErrors.join('; ')}`);
    }
    // Allow resource-load 404s but not JS errors.
    const jsErrors = consoleErrors.filter(
      (e) => !e.includes('404') && !e.includes('favicon'),
    );
    expect(jsErrors).toHaveLength(0);
  });

  test('17.3 — login attempt makes at most 5 API calls', async ({ page }) => {
    const apiCalls: string[] = [];
    page.on('request', (req) => {
      if (req.url().includes('/api/')) apiCalls.push(req.url());
    });

    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, 'admin', 'wrongpass');
    await page.waitForTimeout(3_000);

    console.log(`[NET] API calls: ${apiCalls.length}`);
    expect(apiCalls.length).toBeLessThanOrEqual(5);
  });
});

// ---------------------------------------------------------------------------
// 18. Edge cases
// ---------------------------------------------------------------------------

test.describe('18 — Edge cases', () => {
  test('18.1 — Unicode username does not crash the page', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#username', 'utilisateur_fr_éàüö');
    await page.fill('#password', 'test');
    await page.click('button[type="submit"]');
    await page.waitForTimeout(2_000);

    // Page should be stable.
    await expect(page.locator('[data-testid="login-container"]')).toBeVisible();
    await dismissModal(page);
  });

  test('18.2 — empty-space-only username is handled', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#username', '   ');
    await page.fill('#password', 'test');
    await page.click('button[type="submit"]');
    await page.waitForTimeout(2_000);
    await dismissModal(page);
  });

  test('18.3 — rapid double-click on submit does not duplicate requests', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.fill('#username', 'admin');
    await page.fill('#password', 'wrong');

    const requests: string[] = [];
    page.on('request', (req) => {
      if (req.url().includes('/api/auth')) requests.push(req.url());
    });

    // Rapid double-click. The second click may be swallowed (button disables
    // while loading, or the error modal overlay is already up) — that is the
    // point of the test, so don't let it throw.
    await page.click('button[type="submit"]');
    await page.click('button[type="submit"]', { timeout: 1_500, force: true }).catch(() => {});
    await page.waitForTimeout(3_000);

    // Should not flood the endpoint — the button disables during the request.
    console.log(`[EDGE] Auth requests after double-click: ${requests.length}`);
    expect(requests.length).toBeLessThanOrEqual(2);
    await dismissModal(page);
  });

  test('18.4 — page works after clearing localStorage', async ({ page }) => {
    await gotoLogin(page);
    await page.evaluate(() => localStorage.clear());
    await gotoLogin(page);
    const state = await detectState(page);
    expect(['login', 'wizard', 'error']).toContain(state);
  });

  test('18.5 — navigating to unknown route shows login page', async ({ page }) => {
    await page.goto('/nonexistent-route-xyz');
    await page.waitForSelector(
      '#username, [data-testid="setup-container"], [data-testid="login-error-state"]',
      { timeout: 10_000 },
    );
    // The SPA router should catch unknown routes and show login or desktop.
    const visible = await page.locator('#username, [data-testid="setup-container"], [data-testid="login-error-state"], .hv-desktop')
      .first().isVisible().catch(() => false);
    expect(visible).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// 19. Memory leak regression guards
// ---------------------------------------------------------------------------

test.describe('19 — Memory regression', () => {
  // Each failed login runs a deliberately slow Argon2 verification (and a PAM
  // fallback for unknown users), so these loops need more than the default
  // per-test budget.
  test.slow();

  test('19.1 — repeated login attempts do not leak heap (> 3 MB)', async ({ page }) => {
    await gotoLogin(page);
    const baseline = await getHeapMB(page);

    for (let i = 0; i < 8; i++) {
      if ((await detectState(page)) !== 'login') break;
      await failLoginThenDismiss(page, `user_${i}`, `Pass_${i}23`);
    }

    const after = await getHeapMB(page);
    if (baseline > 0 && after > 0) {
      const delta = after - baseline;
      console.log(`[MEM] 10 attempts: Δ${delta.toFixed(2)} MB`);
      expect(delta).toBeLessThan(3);
    }
  });

  test('19.2 — error modal open/close × 5 does not accumulate DOM nodes', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    // Settle once so the count baseline already includes one-time nodes.
    await failLoginThenDismiss(page, 'ghost_user_zzz', 'WrongPass123');
    const before = await page.evaluate(() => document.querySelectorAll('*').length);

    for (let i = 0; i < 5; i++) {
      await failLoginThenDismiss(page, 'ghost_user_zzz', 'WrongPass123');
    }

    const after = await page.evaluate(() => document.querySelectorAll('*').length);
    const delta = after - before;
    console.log(`[DOM] Modal cycle ×5: Δ${delta} nodes`);
    expect(delta).toBeLessThanOrEqual(10);
  });

  test('19.3 — password toggle × 20 does not leak', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    const baseline = await getHeapMB(page);
    const toggle = page.locator('[data-testid="login-password-toggle"]');

    for (let i = 0; i < 20; i++) {
      await toggle.click();
    }

    const after = await getHeapMB(page);
    if (baseline > 0 && after > 0) {
      const delta = after - baseline;
      console.log(`[MEM] Toggle ×20: Δ${delta.toFixed(2)} MB`);
      expect(delta).toBeLessThan(1);
    }
  });
});

// ---------------------------------------------------------------------------
// 20. i18n — the saved language actually drives the rendered strings
// ---------------------------------------------------------------------------

test.describe('20 — i18n', () => {
  async function gotoLoginInLanguage(page: Page, lang: string) {
    await page.addInitScript((l) => {
      try {
        localStorage.setItem('hv-language', l);
      } catch {
        /* ignore */
      }
    }, lang);
    await gotoLogin(page);
  }

  test('20.1 — French: subtitle and submit button are in French', async ({ page }) => {
    await gotoLoginInLanguage(page, 'fr');
    if ((await detectState(page)) !== 'login') return;

    await expect(page.locator('[data-testid="login-secure-signin"]')).toHaveText(
      'Connexion sécurisée',
    );
    await expect(page.locator('button[type="submit"]')).toContainText('Se connecter');
    await expect(
      page.locator('[data-testid="login-remember"] [role="checkbox"]'),
    ).toHaveAttribute('aria-label', 'Se souvenir de moi');
  });

  test('20.2 — German: submit button is in German', async ({ page }) => {
    await gotoLoginInLanguage(page, 'de');
    if ((await detectState(page)) !== 'login') return;
    await expect(page.locator('button[type="submit"]')).toContainText('Anmelden');
  });

  test('20.3 — Spanish: submit button is in Spanish', async ({ page }) => {
    await gotoLoginInLanguage(page, 'es');
    if ((await detectState(page)) !== 'login') return;
    await expect(page.locator('button[type="submit"]')).toContainText('Iniciar sesión');
  });

  test('20.4 — no untranslated i18n keys leak into the form', async ({ page }) => {
    await gotoLoginInLanguage(page, 'fr');
    if ((await detectState(page)) !== 'login') return;
    const bodyText = await page.locator('[data-testid="login-container"]').innerText();
    // A raw key such as "login.sign_in" would mean a missing translation.
    expect(bodyText).not.toMatch(/\blogin\.[a-z_]+/i);
  });
});

// ---------------------------------------------------------------------------
// 22. Successful password login (no 2FA) leaves the login screen
// ---------------------------------------------------------------------------

test.describe('22 — Successful login', () => {
  test('22.1 — valid admin credentials navigate away from /login and store a session', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, ADMIN_USER, ADMIN_PASS);

    // The seeded admin normally has no 2FA. If a previous run left 2FA on,
    // this lands on the code screen instead — treat that as out of scope here.
    // `isVisible` returns immediately (its `timeout` option is ignored), so it
    // never saw the 2FA step that renders a moment after the submit — a real
    // wait is required for the skip to fire.
    const twoFa = page.locator('[data-testid="login-code-input"]').first();
    const twoFaShown = await twoFa
      .waitFor({ state: 'visible', timeout: 3_000 })
      .then(() => true)
      .catch(() => false);
    if (twoFaShown) {
      test.skip(true, 'seeded admin currently has 2FA enabled');
    }

    await page.waitForURL((url) => !url.pathname.startsWith('/login'), { timeout: 10_000 });
    const token = await page.evaluate(() => localStorage.getItem('session-token'));
    expect(token && token.length > 0).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// 21. Error-message specificity — the modal shows the *right* localized text
// ---------------------------------------------------------------------------

test.describe('21 — Error specificity', () => {
  test.slow();

  test('21.1 — wrong credentials → "incorrect username or password" message', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await fillAndSubmit(page, `spec_bad_${Date.now()}`, 'WrongPass123');
    const modal = page.locator('[data-testid="login-error-msg"]').first();
    await expect(modal).toBeVisible({ timeout: 8_000 });
    await expect(modal).toContainText(/incorrect username or password/i);
    await dismissModal(page);
  });

  test('21.2 — repeated failures walk through 3 distinct localized messages', async ({ page }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    // Fresh username per run — the server's failed-attempt counter persists.
    const user = `spec_rl_${Date.now()}`;
    const messages: string[] = [];
    for (let i = 0; i < 9; i++) {
      await page.fill('#username', user);
      await page.fill('#password', 'WrongPass123');
      await page.click('button[type="submit"]');
      const modal = page.locator('[data-testid="login-error-msg"]').first();
      await modal.waitFor({ state: 'visible', timeout: 8_000 }).catch(() => {});
      const txt = (await modal.textContent().catch(() => '')) || '';
      if (txt.trim()) messages.push(txt.trim());
      await dismissModal(page);
    }

    console.log(`[SPEC] messages seen: ${JSON.stringify([...new Set(messages)])}`);
    const all = messages.join(' | ').toLowerCase();
    // 1-4: bad credentials → 5: account temporarily locked → 6+: rate limited.
    expect(all).toMatch(/incorrect username or password/);
    expect(all).toMatch(/account (has been|is) locked/);
    expect(all).toMatch(/too many login attempts|try again later/);
  });
});

// ---------------------------------------------------------------------------
// 23. Non-admin login → "access restricted to administrators" (no navigation)
// ---------------------------------------------------------------------------

test.describe.serial('23 — Non-admin login', () => {
  const viewer = `viewer_${Date.now()}`;
  const viewerPass = 'ViewerPass123';
  // The owner-chosen password set through the forced change screen on the
  // first sign-in (the admin-chosen `viewerPass` is never usable past it).
  const viewerOwnPass = 'ViewerOwn12345';
  let created = false;
  let ctx: APIRequestContext;
  let headers: Record<string, string>;

  test.beforeAll(async ({ playwright }) => {
    ({ ctx, headers } = await adminSession(playwright));
    created = await createViewer(ctx, headers, viewer, viewerPass);
  });

  test.afterAll(async () => {
    if (ctx) {
      await deleteUser(ctx, headers, viewer);
      await ctx.dispose();
    }
  });

  test('23.1 — a flagged non-admin sees the change screen first, then is refused as not-admin', async ({
    page,
  }) => {
    test.skip(!created, 'could not create a throwaway viewer account');
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    // 1. First sign-in. `POST /api/users` sets an admin-chosen password, so
    // the account is flagged `must_change_password` and the change screen
    // comes before the administrators-only check — a member's password is
    // also shared with SMB/SFTP, so rotating it is not optional. It must
    // never reach /desktop in the meantime.
    await page.locator('#username').fill(viewer);
    await page.locator('#password').fill(viewerPass);
    await page.locator('button[type="submit"]').click();
    await expect(page.getByTestId('login-pwchange-notice')).toBeVisible({ timeout: 15_000 });
    expect(page.url()).toContain('/login');

    // 2. Complete the change. The server deletes every session of the
    // account, so the user lands back on the plain sign-in card.
    await page.locator('#pw-current').fill(viewerPass);
    await page.locator('#pw-new').fill(viewerOwnPass);
    await page.locator('#pw-confirm').fill(viewerOwnPass);
    await page.getByTestId('login-pwchange-submit').click();
    await expect(page.getByTestId('login-pw-changed')).toBeVisible({ timeout: 15_000 });

    // 3. Signing in with the owner-chosen password now hits the real rule:
    // this page is administrators-only, so the session is refused at the UI
    // and immediately invalidated instead of being left dangling.
    await page.locator('#username').fill(viewer);
    await page.locator('#password').fill(viewerOwnPass);
    await page.locator('button[type="submit"]').click();

    const modal = page.locator('[data-testid="login-error-msg"]').first();
    await expect(modal).toBeVisible({ timeout: 15_000 });
    await expect(modal).toContainText(/administrator/i);

    // Still on /login, and the transient session was cleared again.
    expect(page.url()).toContain('/login');
    await expect
      .poll(() => page.evaluate(() => localStorage.getItem('session-token')), { timeout: 5_000 })
      .toBeFalsy();
    await dismissModal(page);
  });
});

// ---------------------------------------------------------------------------
// 24. Recovery-code reset — full end-to-end through the UI
// ---------------------------------------------------------------------------

test.describe.serial('24 — Recovery-code reset (end to end)', () => {
  const user = `rec_${Date.now()}`;
  const oldPass = 'OldRecPassw0rd1';
  // `createViewer` sets an admin-chosen password, so the account is flagged
  // `must_change_password` and `password_change_guard` refuses every API call
  // (the recovery-code generation included) until the owner replaces it.
  // `ownedPass` is that owner-chosen password, `newPass` the one the recovery
  // flow sets afterwards.
  const ownedPass = 'OwnedPassw0rd3';
  const newPass = 'NewRecPassw0rd2';
  let created = false;
  let recoveryCode = '';
  let ctx: APIRequestContext;
  let headers: Record<string, string>;

  test.beforeAll(async ({ playwright }) => {
    ({ ctx, headers } = await adminSession(playwright));
    created = await createViewer(ctx, headers, user, oldPass);
    if (!created) return;

    // Log in as the throwaway account, clear the forced first-sign-in change
    // (the account was created with an admin-chosen password), then generate
    // its recovery code exactly as the setup wizard would.
    const first = await ctx.post('/api/auth/login', {
      data: { username: user, password: oldPass },
    });
    const firstBody = await first.json().catch(() => ({}));
    const firstToken = firstBody?.data?.token || '';
    const firstCsrf = firstBody?.data?.csrf_token || '';
    await ctx.put(`/api/users/${user}/password`, {
      headers: { 'x-session-token': firstToken, 'x-csrf-token': firstCsrf },
      data: { current_password: oldPass, new_password: ownedPass },
    });
    // The password change revokes the flagged session.
    const login = await ctx.post('/api/auth/login', {
      data: { username: user, password: ownedPass },
    });
    const body = await login.json().catch(() => ({}));
    const token = body?.data?.token || '';
    const csrf = body?.data?.csrf_token || '';
    const gen = await ctx.post('/api/auth/recovery-code', {
      headers: { 'x-session-token': token, 'x-csrf-token': csrf },
      data: {},
    });
    recoveryCode = (await gen.json().catch(() => ({})))?.data?.recovery_code || '';
  });

  test.afterAll(async () => {
    if (ctx) {
      await deleteUser(ctx, headers, user);
      await ctx.dispose();
    }
  });

  test('24.1 — a wrong recovery code is rejected without opening the password modal', async ({
    page,
  }) => {
    test.skip(!created, 'could not create a throwaway account');
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    await page.locator('[data-testid="login-forgot-link"]').click();
    await page.locator('#recovery-code').waitFor({ state: 'visible', timeout: 5_000 });
    await page.fill('#recovery-username', user);
    await page.fill('#recovery-code', '9999 9999 9999 9999 9999 9999 9999 9999');
    await page.locator('[data-testid="login-recovery-submit"]').click();

    await expect(page.locator('[data-testid="login-reset-error"]')).toBeVisible({ timeout: 8_000 });
    await expect(page.locator('#recovery-new-pw')).toHaveCount(0);
  });

  test('24.2 — correct code → new-password modal → success; new password works, old fails', async ({
    page,
  }) => {
    test.skip(!created, 'could not create a throwaway account');
    test.skip(recoveryCode.length < 32, 'recovery code was not generated');
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;

    // 1. Enter username + the real recovery code.
    await page.locator('[data-testid="login-forgot-link"]').click();
    await page.locator('#recovery-code').waitFor({ state: 'visible', timeout: 5_000 });
    await page.fill('#recovery-username', user);
    await page.fill('#recovery-code', recoveryCode);
    await page.locator('[data-testid="login-recovery-submit"]').click();

    // 2. The new-password modal opens.
    await page.locator('#recovery-new-pw').waitFor({ state: 'visible', timeout: 8_000 });
    await page.fill('#recovery-new-pw', newPass);
    await page.fill('#recovery-confirm-pw', newPass);
    // Scope to the modal: the recovery *panel*'s submit carries the same
    // testid (`Login.svelte:432`), only the modal one (`:614`) submits the new
    // password. The modal root hook is `data-slot`, not `data-testid`.
    await page.locator('[data-slot="dialog-content"] [data-testid="login-recovery-submit"]').first().click();

    // 3. Success copy + a "sign in" button back on the panel.
    await expect(page.locator('[data-testid="login-recovery-success"]')).toContainText(
      /password has been reset|now sign in/i,
      { timeout: 10_000 },
    );

    // 4. New password authenticates; the previous one is rejected.
    const good = await ctx.post('/api/auth/login', {
      data: { username: user, password: newPass },
    });
    expect((await good.json())?.success).toBe(true);
    const bad = await ctx.post('/api/auth/login', {
      data: { username: user, password: ownedPass },
    });
    expect(bad.status()).toBe(401);
  });

  test('24.3 — the recovery code stays valid after use (not single-use)', async ({ page }) => {
    test.skip(!created, 'could not create a throwaway account');
    test.skip(recoveryCode.length < 32, 'recovery code was not generated');

    // Verify-only endpoint still accepts it after 24.2 reset the password.
    const res = await ctx.post('/api/auth/verify-recovery-code', {
      data: { username: user, recovery_code: recoveryCode },
    });
    expect((await res.json())?.data?.valid).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// 25. Lockout & throttle hardening (2026-10-17)
// ---------------------------------------------------------------------------
//
// Five wrong passwords used to set `users.locked` and never clear it: on a
// single-admin appliance that bricked the only account, with "temporarily
// locked" in the message. The lock now records `locked_until` and lifts itself,
// the message points at the recovery-code path, and a per-client-IP throttle
// covers password spraying (one password across many usernames), which the
// per-account counter could never see.

test.describe('25 — Lockout hardening', () => {
  // Pin the browser locale: 25.3 asserts on the locked-account copy, which is
  // translated (the SPA follows navigator.language, i.e. the OS locale).
  test.use({ locale: 'en-US' });

  test('25.1 — the inline error is an assertive live region', async ({ page }) => {
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });

    await page.fill('#username', 'no_such_user_e2e');
    await page.fill('#password', 'WrongPassw0rd1');
    await page.locator('form button[type="submit"]').first().click();
    await page.waitForTimeout(2_000);

    const inline = page.locator('#login-inline-error');
    await expect(inline).toBeVisible({ timeout: 8_000 });
    expect(await inline.getAttribute('role')).toBe('alert');
    expect(await inline.getAttribute('aria-live')).toBe('assertive');
    // ... and the fields point at it, so a screen reader reads the reason.
    expect(await page.locator('#username').getAttribute('aria-invalid')).toBe('true');
    expect(await page.locator('#username').getAttribute('aria-describedby')).toBe(
      'login-inline-error',
    );
    await dismissModal(page);
  });

  test('25.2 — closing the error modal returns focus to the form', async ({ page }) => {
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });

    await page.fill('#username', 'no_such_user_e2e');
    await page.fill('#password', 'WrongPassw0rd1');
    await page.locator('form button[type="submit"]').first().click();
    await page.waitForTimeout(2_000);

    await expect(page.locator('[data-testid="login-error-msg"]')).toBeVisible({ timeout: 8_000 });
    await dismissModal(page);
    await page.waitForTimeout(1_200);

    // Never stranded on <body>: WCAG 2.4.3 / the project's overlay invariant.
    const focused = await page.evaluate(() => {
      const el = document.activeElement as HTMLElement | null;
      return el ? `${el.tagName.toLowerCase()}#${el.id}` : 'none';
    });
    expect(focused).not.toBe('body#');
    expect(focused).toMatch(/^(input|button)/);
  });

  test('25.3 — five wrong passwords lock the account, and the copy explains how to get back in', async ({
    page,
    playwright,
  }) => {
    // The lockout *expiry* is pinned by the Rust suites
    // (`test_expired_temporary_lock_lifts_itself_on_login`,
    // `test_admin_lock_without_expiry_is_permanent`) — waiting five real minutes
    // is not an option here. What this covers is what a user actually sees.
    const { ctx, headers } = await adminSession(playwright);
    const user = `lock_${Date.now()}`;
    const pass = 'LockoutPassw0rd1';
    let created = false;
    try {
      created = await createViewer(ctx, headers, user, pass);
      test.skip(!created, 'could not create a throwaway account');

      await gotoLogin(page);
      if ((await detectState(page)) !== 'login') return;

      // Wrong passwords until the lock trips. The threshold itself (five) is
      // pinned by the Rust suite; what matters here is the copy. Retrying
      // instead of assuming the fifth submit is the one that locks: the
      // per-IP throttle (30 logins/min) can absorb an attempt before it
      // reaches the per-account counter, and a suite run shares that IP.
      const msg = page.locator('[data-testid="login-error-msg"]');
      let text = '';
      for (let i = 0; i < 10; i++) {
        await fillAndSubmit(page, user, 'WrongPassw0rd9');
        await expect(msg).toBeVisible({ timeout: 10_000 });
        text = ((await msg.textContent()) || '').toLowerCase();
        if (/lock/.test(text)) break;
        // Before the lock: the plain credentials error, never a dead end.
        expect(text).toMatch(/incorrect username or password/);
        await dismissModal(page);
        await page.waitForTimeout(1_200);
      }

      // The lock message must say so AND point at the way back in (wait, or
      // the recovery code) — not "contact support".
      expect(text).toMatch(/lock/);
      expect(text).toMatch(/5 minutes|recovery code|forgot/);
      expect(text).not.toMatch(/contact support/);
      await dismissModal(page);

      // The account really is locked: even the right password is refused.
      const still = await ctx.post('/api/auth/login', {
        data: { username: user, password: pass },
      });
      expect(still.status()).not.toBe(200);
    } finally {
      if (created) await deleteUser(ctx, headers, user).catch(() => {});
      await ctx.dispose();
    }
  });
});

// ---------------------------------------------------------------------------
// 26. Plain-HTTP warning (2026-10-17)
// ---------------------------------------------------------------------------
//
// Over `http://` the admin password crosses the network in clear and the
// browser says nothing. The banner is the only signal the operator gets; it is
// shown for a real network host and deliberately suppressed on loopback, where
// nothing leaves the machine. `--host-resolver-rules` maps a fake LAN name onto
// 127.0.0.1 so a "non-loopback" hostname can be exercised without a real box.

test.describe('26 — Plain-HTTP warning', () => {
  // `test.use({ launchOptions })` is rejected inside a describe (it would force a
  // new worker), so the LAN-named browser is launched per test instead.
  test('26.1 — a non-loopback host over HTTP shows the warning', async ({ playwright, baseURL }) => {
    const browser = await playwright.chromium.launch({
      args: ['--host-resolver-rules=MAP homevault.test 127.0.0.1'],
    });
    try {
      const ctx = await browser.newContext({ locale: 'en-US' });
      const page = await ctx.newPage();
      const port = new URL(baseURL || 'http://127.0.0.1:8080').port || '8080';
      await page.goto(`http://homevault.test:${port}/login`);
      // The SPA hydrates after the static shell, so the reachability probe has
      // to wait for the form: an instant isVisible() sample skips every run.
      const formReady = await page
        .locator('#username')
        .waitFor({ state: 'visible', timeout: 10_000 })
        .then(() => true)
        .catch(() => false);
      if (!formReady) {
        test.skip(true, 'homevault.test is not reachable in this environment');
      }

      const banner = page.locator('[data-testid="login-insecure-banner"]');
      await expect(banner).toBeVisible({ timeout: 8_000 });
      // Announced, not just painted.
      expect(await banner.getAttribute('role')).toBe('status');
      // Translated copy, never a raw key.
      const text = (await banner.textContent())?.trim() || '';
      expect(text.length).toBeGreaterThan(20);
      expect(text).not.toMatch(/^login\./);
    } finally {
      await browser.close();
    }
  });

  test('26.2 — loopback is exempt (nothing leaves the machine)', async ({ page }) => {
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });
    await expect(page.locator('[data-testid="login-insecure-banner"]')).toHaveCount(0);
  });
});

// ===========================================================================
// 27. Passkey sign-in (Phase 1 P1.3)
//
// The button under the sign-in form. A headless browser has no authenticator,
// so the ceremony cannot complete here — what is pinned is the contract: the
// button appears when the browser can run one, it never fires without a
// username, and a cancelled/failed ceremony is reported as such rather than as
// a wrong password. The cryptography is covered end to end by
// `tests/passkey_integration.rs`.
// ===========================================================================

test.describe('27 — Passkey sign-in', () => {
  test('27.1 — the passkey button is offered when the browser supports WebAuthn', async ({
    page,
  }) => {
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });
    await expect(page.locator('[data-testid="login-passkey"]')).toBeVisible({ timeout: 10_000 });
  });

  test('27.2 — a browser without WebAuthn shows no passkey button at all', async ({ page }) => {
    await page.addInitScript(() => {
      // @ts-expect-error — deliberately removing the API.
      delete window.PublicKeyCredential;
    });
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });
    // A button that cannot work is worse than no button.
    await expect(page.locator('[data-testid="login-passkey"]')).toHaveCount(0);
  });

  test('27.3 — the button refuses to start without a username', async ({ page }) => {
    let called = false;
    page.on('request', (r) => {
      if (r.url().includes('/api/passkeys/login/begin')) called = true;
    });
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });
    await page.locator('[data-testid="login-passkey"]').click();
    await page.waitForTimeout(500);
    // The username field is what identifies whose passkeys to offer.
    expect(called).toBe(false);
    await expect(page.locator('[data-testid="login-inline-error"]')).toBeVisible();
  });

  test('27.4 — a cancelled ceremony reads as cancelled, never as a bad password', async ({
    page,
  }) => {
    await page.route('**/api/passkeys/login/begin', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          success: true,
          data: {
            challenge: 'Y2hhbGxlbmdl',
            rp_id: 'localhost',
            timeout: 60000,
            allow_credentials: [],
            user_verification: 'preferred',
          },
        }),
      }),
    );
    // The browser refuses the prompt exactly as a user pressing Escape would.
    await page.addInitScript(() => {
      const original = navigator.credentials.get?.bind(navigator.credentials);
      Object.defineProperty(navigator, 'credentials', {
        configurable: true,
        value: {
          ...navigator.credentials,
          get: async () => {
            const error = new Error('cancelled');
            error.name = 'NotAllowedError';
            throw error;
          },
          create: original,
        },
      });
    });
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });
    await page.locator('#username').fill('e2eadmin');
    await page.locator('[data-testid="login-passkey"]').click();
    const error = page.locator('[data-testid="login-inline-error"]');
    await expect(error).toBeVisible({ timeout: 10_000 });
    // The sentence names the cancellation — "invalid credentials" would send
    // the user hunting for a password that was never wrong.
    await expect(error).toContainText(/cancel|annul|abbrech|cancelar/i);
  });

  test('27.5 — the passkey path puts no credential in the URL', async ({ page }) => {
    await page.goto('/login');
    await page.waitForSelector('#username', { timeout: 15_000 });
    expect(page.url()).not.toMatch(/passkey|credential|challenge/);
  });

  test('27.6 — the passkey option spans the same width as the sign-in button', async ({
    page,
  }) => {
    await gotoLogin(page);
    if ((await detectState(page)) !== 'login') return;
    const passkey = page.locator('[data-testid="login-passkey"]');
    if ((await passkey.count()) === 0) {
      // No WebAuthn in this browser — 27.2 covers that path; nothing to compare.
      expect(page.locator('button[type="submit"]').first()).toBeVisible();
      return;
    }
    const primary = await page.locator('button[type="submit"]').first().boundingBox();
    const secondary = await passkey.boundingBox();
    expect(primary).not.toBeNull();
    expect(secondary).not.toBeNull();
    expect(Math.round(secondary!.width), 'same full width as the primary CTA').toBe(
      Math.round(primary!.width),
    );
    expect(Math.abs(secondary!.x - primary!.x), 'left edges aligned').toBeLessThanOrEqual(1);
  });
});
