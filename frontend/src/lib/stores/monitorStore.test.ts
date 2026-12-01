/**
 * monitorStore — the per-account desktop widget layout.
 *
 * The store owns four things that are easy to break silently: the per-account
 * localStorage key, the one-time legacy-key migration, the last-write-wins
 * comparison against the server copy, and the 800 ms push debounce. A pristine
 * default (savedAt 0) must never be published.
 */
import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const apiMock = vi.hoisted(() => ({
  getMonitorLayout: vi.fn(),
  setMonitorLayout: vi.fn(),
}));
const authMock = vi.hoisted(() => ({ store: undefined as any }));

vi.mock('$lib/services/api', () => ({ api: apiMock }));
vi.mock('$lib/stores/auth', async () => {
  const { writable } = await import('svelte/store');
  const store = writable({ user: null });
  authMock.store = store;
  return { authStore: store };
});

const STORAGE_PREFIX = 'hv-monitor-positions:';
const LEGACY_KEY = 'hv-monitor-positions';

async function load(user: string | null = 'alice') {
  vi.resetModules();
  const { monitorStore } = await import('$lib/stores/monitorStore');
  const { authStore } = await import('$lib/stores/auth');
  authStore.set({ user: user ? { username: user } : null } as never);
  await flush();
  return { monitorStore, authStore };
}

async function flush() {
  await vi.advanceTimersByTimeAsync(0);
}

function stored(key: string) {
  return JSON.parse(localStorage.getItem(key) ?? 'null');
}

describe('monitorStore', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllTimers();
    vi.setSystemTime(1_000);
    localStorage.clear();
    apiMock.getMonitorLayout.mockReset();
    apiMock.setMonitorLayout.mockReset();
    apiMock.getMonitorLayout.mockResolvedValue({ success: false });
    apiMock.setMonitorLayout.mockResolvedValue({ success: true });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('starts on a clean desktop: every monitor off, positions present', async () => {
    const { monitorStore } = await load(null);
    const layout = get(monitorStore);

    expect(layout.refreshMs).toBe(5000);
    expect(layout.savedAt).toBe(0);
    expect(layout.resourceMonitor).toEqual(expect.objectContaining({ x: expect.any(Number), y: expect.any(Number) }));
    for (const key of Object.keys(layout)) {
      if (key.endsWith('Visible')) expect(layout[key as keyof typeof layout]).toBe(false);
    }
  });

  it('hydrates the namespaced blob and keeps defaults for missing keys', async () => {
    localStorage.setItem(
      `${STORAGE_PREFIX}alice`,
      JSON.stringify({
        resourceMonitor: { x: 10, y: 20 },
        resourceMonitorVisible: true,
        refreshMs: 10_000,
        savedAt: 500,
      }),
    );

    const { monitorStore } = await load('alice');
    const layout = get(monitorStore);

    expect(layout.resourceMonitor).toEqual({ x: 10, y: 20 });
    expect(layout.resourceMonitorVisible).toBe(true);
    expect(layout.refreshMs).toBe(10_000);
    expect(layout.savedAt).toBe(500);
    // A key the blob predates falls back to the default, not undefined.
    expect(layout.raidMonitor).toEqual(expect.objectContaining({ x: expect.any(Number), y: expect.any(Number) }));
  });

  it('migrates the legacy unnamespaced key once', async () => {
    localStorage.setItem(
      LEGACY_KEY,
      JSON.stringify({ resourceMonitor: { x: 7, y: 8 }, resourceMonitorVisible: true, savedAt: 100 }),
    );

    const { monitorStore } = await load('alice');

    expect(get(monitorStore).resourceMonitor).toEqual({ x: 7, y: 8 });
    expect(localStorage.getItem(LEGACY_KEY)).toBeNull();
    expect(stored(`${STORAGE_PREFIX}alice`).resourceMonitor).toEqual({ x: 7, y: 8 });
  });

  it('keeps two accounts on the same browser isolated', async () => {
    localStorage.setItem(
      `${STORAGE_PREFIX}alice`,
      JSON.stringify({ resourceMonitor: { x: 1, y: 1 }, resourceMonitorVisible: true, savedAt: 100 }),
    );
    localStorage.setItem(
      `${STORAGE_PREFIX}bob`,
      JSON.stringify({ resourceMonitor: { x: 2, y: 2 }, resourceMonitorVisible: false, savedAt: 100 }),
    );

    const { monitorStore, authStore } = await load('alice');
    expect(get(monitorStore).resourceMonitor).toEqual({ x: 1, y: 1 });

    authStore.set({ user: { username: 'bob' } } as never);
    await flush();
    expect(get(monitorStore).resourceMonitor).toEqual({ x: 2, y: 2 });
    expect(get(monitorStore).resourceMonitorVisible).toBe(false);

    authStore.set({ user: { username: 'alice' } } as never);
    await flush();
    expect(get(monitorStore).resourceMonitor).toEqual({ x: 1, y: 1 });
  });

  it('normalizes an unusable stored cadence and stamp', async () => {
    localStorage.setItem(
      `${STORAGE_PREFIX}alice`,
      JSON.stringify({ refreshMs: 10, savedAt: -5 }),
    );

    const { monitorStore } = await load('alice');
    expect(get(monitorStore).refreshMs).toBe(5000);
    expect(get(monitorStore).savedAt).toBe(0);
  });

  it('persists every edit and stamps it with savedAt', async () => {
    const { monitorStore } = await load('alice');

    monitorStore.updateResourcePosition(11, 22);
    monitorStore.setRaidVisible(true);
    monitorStore.setRefreshMs(30_000);

    const layout = get(monitorStore);
    expect(layout.resourceMonitor).toEqual({ x: 11, y: 22 });
    expect(layout.raidMonitorVisible).toBe(true);
    expect(layout.refreshMs).toBe(30_000);
    expect(layout.savedAt).toBe(1_000);
    expect(stored(`${STORAGE_PREFIX}alice`)).toMatchObject({
      resourceMonitor: { x: 11, y: 22 },
      raidMonitorVisible: true,
      refreshMs: 30_000,
      savedAt: 1_000,
    });
  });

  it('resets to the defaults with a fresh stamp', async () => {
    const { monitorStore } = await load('alice');
    monitorStore.setHealthVisible(true);
    monitorStore.reset();

    const layout = get(monitorStore);
    expect(layout.healthMonitorVisible).toBe(false);
    expect(layout.savedAt).toBe(1_000);
    expect(stored(`${STORAGE_PREFIX}alice`).healthMonitorVisible).toBe(false);
  });

  it('adopts a newer server copy without echoing it back', async () => {
    apiMock.getMonitorLayout.mockResolvedValue({
      success: true,
      data: {
        layout_json: JSON.stringify({
          resourceMonitor: { x: 40, y: 50 },
          resourceMonitorVisible: true,
          refreshMs: 10_000,
          savedAt: 900,
        }),
      },
    });

    const { monitorStore } = await load('alice');
    await flush();

    const layout = get(monitorStore);
    expect(layout.resourceMonitor).toEqual({ x: 40, y: 50 });
    expect(layout.resourceMonitorVisible).toBe(true);
    expect(layout.savedAt).toBe(900);

    await vi.advanceTimersByTimeAsync(5_000);
    expect(apiMock.setMonitorLayout).not.toHaveBeenCalled();
  });

  it('keeps a newer local copy and publishes it after the debounce', async () => {
    localStorage.setItem(
      `${STORAGE_PREFIX}alice`,
      JSON.stringify({ resourceMonitor: { x: 3, y: 4 }, savedAt: 2_000 }),
    );
    apiMock.getMonitorLayout.mockResolvedValue({
      success: true,
      data: {
        layout_json: JSON.stringify({ resourceMonitor: { x: 9, y: 9 }, savedAt: 1_000 }),
      },
    });

    const { monitorStore } = await load('alice');
    await flush();

    expect(get(monitorStore).resourceMonitor).toEqual({ x: 3, y: 4 });
    expect(apiMock.setMonitorLayout).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(800);
    expect(apiMock.setMonitorLayout).toHaveBeenCalledTimes(1);
    expect(JSON.parse(apiMock.setMonitorLayout.mock.calls[0][0])).toMatchObject({
      resourceMonitor: { x: 3, y: 4 },
      savedAt: 2_000,
    });
  });

  it('never publishes a pristine default', async () => {
    const { monitorStore } = await load('alice');
    await flush();
    await vi.advanceTimersByTimeAsync(5_000);

    expect(apiMock.setMonitorLayout).not.toHaveBeenCalled();
    expect(get(monitorStore).savedAt).toBe(0);
  });

  it('coalesces rapid edits into one push with the latest layout', async () => {
    localStorage.setItem(
      `${STORAGE_PREFIX}alice`,
      JSON.stringify({ resourceMonitor: { x: 1, y: 1 }, savedAt: 1_000 }),
    );
    apiMock.getMonitorLayout.mockResolvedValue({
      success: true,
      data: { layout_json: JSON.stringify({ savedAt: 500 }) },
    });

    const { monitorStore } = await load('alice');
    await flush();
    // The hydration push is already scheduled; an edit restarts the 800 ms timer.
    await vi.advanceTimersByTimeAsync(400);
    monitorStore.updateResourcePosition(8, 8);
    monitorStore.updateResourcePosition(12, 12);

    await vi.advanceTimersByTimeAsync(799);
    expect(apiMock.setMonitorLayout).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);

    expect(apiMock.setMonitorLayout).toHaveBeenCalledTimes(1);
    expect(JSON.parse(apiMock.setMonitorLayout.mock.calls[0][0]).resourceMonitor).toEqual({
      x: 12,
      y: 12,
    });
  });
});
