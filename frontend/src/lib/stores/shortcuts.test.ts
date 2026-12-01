/**
 * shortcuts — pinned web-shortcut tiles, per account.
 *
 * The list is sanitized on load (a hand-edited blob must not render a broken
 * tile), capped at 12, deduplicated by URL, and namespaced per account so two
 * users on one browser never see each other's pins.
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

const PREFIX = 'hv-shortcuts:';

async function load(user: string | null = 'alice') {
  vi.resetModules();
  const { shortcutsStore } = await import('$lib/stores/shortcuts');
  const { authStore } = await import('$lib/stores/auth');
  authStore.set({ user: user ? { username: user } : null } as never);
  return { shortcutsStore, authStore };
}

function pin(overrides: Partial<{ url: string; title: string }> = {}) {
  return {
    url: overrides.url ?? 'https://example.test/',
    title: overrides.title ?? 'Example',
    description: '',
    iconUrl: null,
    siteName: 'example.test',
  };
}

describe('shortcutsStore', () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it('starts empty for a fresh account', async () => {
    const { shortcutsStore } = await load('alice');
    expect(get(shortcutsStore)).toEqual([]);
  });

  it('sanitizes the stored list and caps it at MAX_SHORTCUTS', async () => {
    const stored = [
      { url: 'https://a.test/', title: 'A' },
      { notAUrl: true },
      null,
      { url: '', title: 'empty' },
      ...Array.from({ length: 20 }, (_, i) => ({ url: `https://s${i}.test/`, title: `S${i}` })),
    ];
    localStorage.setItem(`${PREFIX}alice`, JSON.stringify(stored));

    const { shortcutsStore } = await load('alice');
    const list = get(shortcutsStore);

    expect(list).toHaveLength(12);
    expect(list[0]).toMatchObject({
      url: 'https://a.test/',
      title: 'A',
      description: '',
      iconUrl: null,
      siteName: '',
    });
    expect(list[0].id).toMatch(/^sc_/);
    expect(list.every((entry) => typeof entry.url === 'string' && entry.url.length > 0)).toBe(true);
  });

  it('falls back to an empty list for invalid JSON', async () => {
    localStorage.setItem(`${PREFIX}alice`, '{not-json');
    const { shortcutsStore } = await load('alice');
    expect(get(shortcutsStore)).toEqual([]);
  });

  it('keeps two accounts isolated', async () => {
    localStorage.setItem(`${PREFIX}alice`, JSON.stringify([{ url: 'https://a.test/', title: 'A' }]));
    localStorage.setItem(`${PREFIX}bob`, JSON.stringify([{ url: 'https://b.test/', title: 'B' }]));

    const { shortcutsStore, authStore } = await load('alice');
    expect(get(shortcutsStore)[0].title).toBe('A');

    authStore.set({ user: { username: 'bob' } } as never);
    expect(get(shortcutsStore)[0].title).toBe('B');

    authStore.set({ user: { username: 'alice' } } as never);
    expect(get(shortcutsStore)[0].title).toBe('A');
  });

  it('adds, persists and rejects a duplicate URL', async () => {
    const { shortcutsStore } = await load('alice');

    expect(shortcutsStore.add(pin())).toBe(true);
    expect(shortcutsStore.add(pin())).toBe(false);
    expect(get(shortcutsStore)).toHaveLength(1);

    const stored = JSON.parse(localStorage.getItem(`${PREFIX}alice`) ?? '[]');
    expect(stored).toHaveLength(1);
    expect(stored[0].url).toBe('https://example.test/');
  });

  it('refuses the 13th shortcut', async () => {
    const { shortcutsStore } = await load('alice');
    for (let i = 0; i < 12; i++) {
      expect(shortcutsStore.add(pin({ url: `https://s${i}.test/` }))).toBe(true);
    }
    expect(shortcutsStore.add(pin({ url: 'https://extra.test/' }))).toBe(false);
    expect(get(shortcutsStore)).toHaveLength(12);
  });

  it('removes by id and persists the removal', async () => {
    const { shortcutsStore } = await load('alice');
    shortcutsStore.add(pin({ url: 'https://a.test/' }));
    shortcutsStore.add(pin({ url: 'https://b.test/' }));

    const id = get(shortcutsStore)[0].id;
    shortcutsStore.remove(id);

    expect(get(shortcutsStore).map((entry) => entry.url)).toEqual(['https://b.test/']);
    expect(JSON.parse(localStorage.getItem(`${PREFIX}alice`) ?? '[]')).toHaveLength(1);
  });

  it('replaces the whole list and reports it through all()', async () => {
    const { shortcutsStore } = await load('alice');
    shortcutsStore.set([{ ...pin({ url: 'https://c.test/' }), id: 'sc_custom' }]);

    expect(shortcutsStore.all()).toEqual([
      expect.objectContaining({ id: 'sc_custom', url: 'https://c.test/' }),
    ]);
    expect(JSON.parse(localStorage.getItem(`${PREFIX}alice`) ?? '[]')[0].id).toBe('sc_custom');
  });

  it('clears the list when the account signs out', async () => {
    const { shortcutsStore, authStore } = await load('alice');
    shortcutsStore.add(pin());
    authStore.set({ user: null } as never);
    expect(get(shortcutsStore)).toEqual([]);
  });
});
