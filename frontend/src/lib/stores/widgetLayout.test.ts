/**
 * widgetLayout — the featured widgets and their editor order.
 *
 * The store sanitizes anything it reads against the catalog, caps the pinned
 * widgets at three, and appends widgets introduced by a later release so they
 * always show up in the editor.
 */
import { get } from 'svelte/store';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const authMock = vi.hoisted(() => ({ store: undefined as any }));
vi.mock('$lib/stores/auth', async () => {
  const { writable } = await import('svelte/store');
  const store = writable({ user: null });
  authMock.store = store;
  return { authStore: store };
});
vi.mock('$lib/stores/widgetCatalog', () => ({
  WIDGET_DEFS: [{ id: 'cpu' }, { id: 'ram' }, { id: 'disk' }, { id: 'net' }],
}));

const PREFIX = 'hv-widget-layout:';

async function load(user: string | null = 'alice') {
  vi.resetModules();
  const { widgetLayoutStore, MAX_FEATURED } = await import('$lib/stores/widgetLayout');
  const { authStore } = await import('$lib/stores/auth');
  authStore.set({ user: user ? { username: user } : null } as never);
  return { widgetLayoutStore, MAX_FEATURED, authStore };
}

describe('stackOffset — the desktop consumes the layout', () => {
  it('puts featured widgets above every other one', async () => {
    const { stackOffset } = await import('$lib/stores/widgetLayout');
    const layout = { featured: ['ram'], order: ['cpu', 'ram', 'disk', 'net'] };
    expect(stackOffset(layout, 'ram')).toBeGreaterThan(stackOffset(layout, 'cpu'));
  });

  it('ranks featured widgets in their own order, then the saved order', async () => {
    const { stackOffset } = await import('$lib/stores/widgetLayout');
    const layout = { featured: ['net', 'cpu'], order: ['disk', 'net', 'cpu', 'ram'] };
    expect(stackOffset(layout, 'net')).toBe(20);
    expect(stackOffset(layout, 'cpu')).toBe(19);
    expect(stackOffset(layout, 'disk')).toBe(10);
    expect(stackOffset(layout, 'ram')).toBe(7);
  });

  it('never reaches the dragging band (100)', async () => {
    const { stackOffset } = await import('$lib/stores/widgetLayout');
    const many = Array.from({ length: 40 }, (_, i) => `w${i}`);
    const layout = { featured: many, order: many };
    for (const id of many) expect(40 + stackOffset(layout, id)).toBeLessThan(100);
  });

  it('gives an unknown id the bottom of the stack', async () => {
    const { stackOffset } = await import('$lib/stores/widgetLayout');
    expect(stackOffset({ featured: [], order: ['a', 'b'] }, 'zz')).toBe(0);
  });
});

describe('widgetLayoutStore', () => {
  beforeEach(() => localStorage.clear());

  it('starts on the catalog order with nothing featured', async () => {
    const { widgetLayoutStore } = await load('alice');
    expect(get(widgetLayoutStore)).toEqual({ featured: [], order: ['cpu', 'ram', 'disk', 'net'] });
  });

  it('sanitizes a stored layout and caps the featured list', async () => {
    localStorage.setItem(
      `${PREFIX}alice`,
      JSON.stringify({
        featured: ['cpu', 'ghost', 'ram', 'disk', 'net'],
        order: ['ram', 'ghost'],
      }),
    );

    const { widgetLayoutStore, MAX_FEATURED } = await load('alice');
    const layout = get(widgetLayoutStore);

    expect(MAX_FEATURED).toBe(3);
    expect(layout.featured).toEqual(['cpu', 'ram', 'disk']);
    expect(layout.order).toEqual(['ram', 'cpu', 'disk', 'net']);
  });

  it('keeps the featured selection per account', async () => {
    localStorage.setItem(`${PREFIX}alice`, JSON.stringify({ featured: ['cpu'], order: ['cpu'] }));
    localStorage.setItem(`${PREFIX}bob`, JSON.stringify({ featured: ['ram'], order: ['ram'] }));

    const { widgetLayoutStore, authStore } = await load('alice');
    expect(get(widgetLayoutStore).featured).toEqual(['cpu']);

    authStore.set({ user: { username: 'bob' } } as never);
    expect(get(widgetLayoutStore).featured).toEqual(['ram']);
  });

  it('toggles a known widget and enforces the cap of three', async () => {
    const { widgetLayoutStore } = await load('alice');

    expect(widgetLayoutStore.toggleFeatured('cpu')).toBe(true);
    expect(widgetLayoutStore.toggleFeatured('ram')).toBe(true);
    expect(widgetLayoutStore.toggleFeatured('disk')).toBe(true);
    expect(widgetLayoutStore.toggleFeatured('net')).toBe(false);
    expect(get(widgetLayoutStore).featured).toEqual(['cpu', 'ram', 'disk']);

    expect(widgetLayoutStore.toggleFeatured('cpu')).toBe(true);
    expect(get(widgetLayoutStore).featured).toEqual(['ram', 'disk']);
    expect(widgetLayoutStore.toggleFeatured('ghost')).toBe(false);
  });

  it('persists every edit to the namespaced key', async () => {
    const { widgetLayoutStore } = await load('alice');
    widgetLayoutStore.toggleFeatured('cpu');

    expect(JSON.parse(localStorage.getItem(`${PREFIX}alice`) ?? 'null').featured).toEqual(['cpu']);
  });

  it('replaces the order while filtering unknown ids and appending the rest', async () => {
    const { widgetLayoutStore } = await load('alice');
    widgetLayoutStore.setOrder(['net', 'ghost', 'cpu']);

    expect(get(widgetLayoutStore).order).toEqual(['net', 'cpu', 'ram', 'disk']);
  });

  it('moves an item before another, or to the end', async () => {
    const { widgetLayoutStore } = await load('alice');

    widgetLayoutStore.moveBefore('net', 'ram');
    expect(get(widgetLayoutStore).order).toEqual(['cpu', 'net', 'ram', 'disk']);

    widgetLayoutStore.moveBefore('cpu', null);
    expect(get(widgetLayoutStore).order).toEqual(['net', 'ram', 'disk', 'cpu']);

    widgetLayoutStore.moveBefore('cpu', 'ghost');
    expect(get(widgetLayoutStore).order).toEqual(['net', 'ram', 'disk', 'cpu']);
  });

  it('reports the current layout through all()', async () => {
    const { widgetLayoutStore } = await load('alice');
    widgetLayoutStore.toggleFeatured('disk');
    expect(widgetLayoutStore.all()).toEqual(get(widgetLayoutStore));
  });
});
