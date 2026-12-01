/**
 * search — the ⌘K overlay logic.
 *
 * The ranking, the 8-row cap, the navigation-first file merge and the
 * stale-response guards are pure store transitions, so they can be pinned here
 * instead of only through the desktop Playwright spec.
 */
import { get } from 'svelte/store';
import { beforeEach, describe, expect, it, vi } from 'vitest';

import {
  MAX_RESULTS,
  closeSearch,
  executeSelected,
  mergeFileHits,
  openSearch,
  searchStore,
  selectNext,
  selectPrev,
  setFilesLoading,
  updateQuery,
  type SearchableItem,
} from '$lib/stores/search';

function item(overrides: Partial<SearchableItem> & Pick<SearchableItem, 'id' | 'title'>): SearchableItem {
  return {
    type: 'app',
    description: '',
    icon: 'app',
    color: '#000',
    keywords: [],
    action: vi.fn(),
    ...overrides,
  };
}

type SearchStateShape = {
  isOpen: boolean;
  query: string;
  results: SearchableItem[];
  selectedIndex: number;
  filesLoading: boolean;
  filesNote: string;
};

function reset(results: SearchableItem[] = [], overrides: Partial<SearchStateShape> = {}) {
  searchStore.set({
    isOpen: true,
    query: '',
    results,
    selectedIndex: 0,
    filesLoading: false,
    filesNote: '',
    ...overrides,
  });
}

describe('search store', () => {
  beforeEach(() => reset());

  it('opens and closes with a clean state', () => {
    reset([item({ id: 'a', title: 'A' })], { query: 'x', selectedIndex: 1 });
    openSearch();
    expect(get(searchStore)).toMatchObject({
      isOpen: true,
      query: '',
      results: [],
      selectedIndex: 0,
      filesLoading: false,
      filesNote: '',
    });

    closeSearch();
    expect(get(searchStore).isOpen).toBe(false);
    expect(get(searchStore).query).toBe('');
  });

  it('matches title, description and keywords case-insensitively, ranking the title first', () => {
    const index = [
      item({ id: 'settings', title: 'Settings' }),
      item({ id: 'open', title: 'Open Settings', type: 'action' }),
      item({ id: 'file', title: 'settings.json', type: 'file' }),
      item({
        id: 'network',
        title: 'Network',
        description: 'Change the hostname',
        keywords: ['settings'],
      }),
      item({ id: 'unrelated', title: 'Backup' }),
    ];

    updateQuery('SETTINGS', index);
    const { results } = get(searchStore);

    expect(results.map((result) => result.id)).toEqual(['settings', 'file', 'open', 'network']);
    expect(results.some((result) => result.id === 'unrelated')).toBe(false);
  });

  it('caps the result list at MAX_RESULTS', () => {
    const index = Array.from({ length: MAX_RESULTS + 5 }, (_, i) =>
      item({ id: `hit-${i}`, title: `Hit ${i}` }),
    );

    updateQuery('hit', index);
    expect(get(searchStore).results).toHaveLength(MAX_RESULTS);
  });

  it('clears the selection when the query changes', () => {
    reset([], { selectedIndex: 3 });
    updateQuery('x', [item({ id: 'x', title: 'X' })]);
    expect(get(searchStore).selectedIndex).toBe(0);
  });

  it('clamps the selection at both ends', () => {
    reset([
      item({ id: 'a', title: 'A' }),
      item({ id: 'b', title: 'B' }),
    ]);

    selectPrev();
    expect(get(searchStore).selectedIndex).toBe(0);

    selectNext();
    selectNext();
    expect(get(searchStore).selectedIndex).toBe(1);
  });

  it('merges files after navigation, deduplicates and caps the list', () => {
    const local = [
      item({ id: 'file-1', title: 'one.txt', type: 'file' }),
      item({ id: 'app-1', title: 'Settings' }),
      item({ id: 'setting-1', title: 'Theme', type: 'setting' }),
      item({ id: 'action-1', title: 'Restart', type: 'action' }),
    ];
    reset(local, { selectedIndex: 3 });

    const fileHits = [
      item({ id: 'file-1', title: 'one.txt', type: 'file' }),
      item({ id: 'file-2', title: 'two.txt', type: 'file' }),
    ];
    const state = get(searchStore);
    mergeFileHits(fileHits, state);

    expect(get(searchStore).results.map((result) => result.id)).toEqual([
      'app-1',
      'setting-1',
      'action-1',
      'file-2',
    ]);
    expect(get(searchStore).selectedIndex).toBe(3);
    expect(get(searchStore).filesLoading).toBe(false);
  });

  it('keeps the selection inside the merged list', () => {
    reset([item({ id: 'only', title: 'Only' })], { selectedIndex: 7 });
    mergeFileHits([], get(searchStore));
    expect(get(searchStore).selectedIndex).toBe(0);
  });

  it('ignores a merge for a stale query or a closed overlay', () => {
    reset([item({ id: 'a', title: 'A' })], { query: 'new' });
    const before = get(searchStore).results;
    mergeFileHits([item({ id: 'b', title: 'B', type: 'file' })], get(searchStore), 'old');
    expect(get(searchStore).results).toEqual(before);

    reset([item({ id: 'a', title: 'A' })], { isOpen: false });
    mergeFileHits([item({ id: 'b', title: 'B', type: 'file' })], get(searchStore));
    expect(get(searchStore).results.map((result) => result.id)).toEqual(['a']);
  });

  it('ignores a stale loading flag', () => {
    reset([], { query: 'current', filesLoading: false });
    setFilesLoading(true, 'stale');
    expect(get(searchStore).filesLoading).toBe(false);

    setFilesLoading(true, 'current');
    expect(get(searchStore).filesLoading).toBe(true);
  });

  it('runs the selected action and closes the overlay', () => {
    const action = vi.fn();
    reset([item({ id: 'a', title: 'A', action })]);
    executeSelected();
    expect(action).toHaveBeenCalledOnce();
    expect(get(searchStore).isOpen).toBe(false);
  });
});
