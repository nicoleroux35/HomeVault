/**
 * fileProvider — the cross-root file/content search behind ⌘K.
 *
 * The debounce, the superseded-answer guard, the navigation-before-files rule
 * and the "what could not be covered" note are the behaviours the desktop E2E
 * only samples; they are pure functions here.
 */
import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const apiMock = vi.hoisted(() => ({
  searchAllFiles: vi.fn(),
  searchContent: vi.fn(),
}));
const translate = vi.hoisted(() =>
  vi.fn((key: string, vars?: { count?: string }) =>
    vars?.count ? `${key}:${vars.count}` : key,
  ),
);

vi.mock('$lib/services/api', () => ({ api: apiMock }));
vi.mock('$lib/stores/i18n', () => ({ translate }));

import {
  MIN_FILE_QUERY,
  coverageNote,
  openHitInExplorer,
  queryFiles,
  toContentItem,
  toSearchItem,
  type FileHit,
  type FileSearchReport,
} from '$lib/stores/fileProvider';
import { explorerIntent } from '$lib/stores/explorerIntent';

function hit(overrides: Partial<FileHit> = {}): FileHit {
  return {
    name: 'report.pdf',
    path: '/srv/data/reports/report.pdf',
    is_directory: false,
    size_bytes: 10,
    modified: '2026-11-19T10:00:00Z',
    permissions: 'rw-r--r--',
    owner: 'alice',
    root: '/srv/data',
    root_kind: 'share',
    ...overrides,
  };
}

function report(overrides: Partial<FileSearchReport> = {}): FileSearchReport {
  return {
    query: 'rep',
    hits: [hit()],
    roots: [{ path: '/srv/data', kind: 'share', name: 'Data' }],
    timed_out: [],
    unreadable: [],
    truncated: false,
    elapsed_ms: 5,
    ...overrides,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

describe('coverageNote', () => {
  it('is empty for a complete answer and names truncation', () => {
    expect(coverageNote(report())).toBe('');
    expect(coverageNote(report({ truncated: true }))).toBe('search.files_truncated');
  });

  it('counts every timed-out and unreadable root', () => {
    expect(
      coverageNote(report({ timed_out: ['/a', '/b'], unreadable: ['/c'] })),
    ).toBe('search.files_partial:3');
  });
});

describe('toSearchItem', () => {
  it('carries the folder, the root label and the type icon', () => {
    const item = toSearchItem(hit(), vi.fn());
    expect(item.id).toBe('file-/srv/data/reports/report.pdf');
    expect(item.type).toBe('file');
    expect(item.title).toBe('report.pdf');
    expect(item.description).toBe('explorer.root_share · /srv/data/reports');
    expect(item.icon).toBe('file');
    expect(item.keywords).toContain('report.pdf');
  });

  it('uses the folder icon for a directory and wires the open/tag callbacks', () => {
    const onOpen = vi.fn();
    const onTag = vi.fn();
    const item = toSearchItem(hit({ is_directory: true }), onOpen, onTag);

    expect(item.icon).toBe('folder');
    item.action();
    expect(onOpen).toHaveBeenCalledTimes(1);
    item.tag?.();
    expect(onTag).toHaveBeenCalledTimes(1);
  });
});

describe('toContentItem', () => {
  it('normalizes the snippet and keeps the path in the closure', () => {
    const onOpen = vi.fn();
    const item = toContentItem(
      {
        path: '/srv/data/notes.md',
        name: 'notes.md',
        root: '/srv/data',
        root_name: 'Data',
        root_kind: 'share',
        snippet: '  the\n matching   sentence ',
      } as never,
      onOpen,
    );

    expect(item.id).toBe('content-/srv/data/notes.md');
    expect(item.description).toBe('explorer.root_share · the matching sentence');
    expect(item.keywords).toContain('the matching sentence');
    item.action();
    expect(onOpen).toHaveBeenCalledWith({ path: '/srv/data/notes.md' });
  });
});

describe('queryFiles', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    apiMock.searchAllFiles.mockReset();
    apiMock.searchContent.mockReset();
    apiMock.searchAllFiles.mockResolvedValue({ success: true, data: report() });
    apiMock.searchContent.mockResolvedValue({ success: true, data: { available: false, hits: [] } });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('clears immediately for a query below the minimum length', () => {
    const onResults = vi.fn();
    const onNote = vi.fn();
    const onLoading = vi.fn();

    queryFiles('a', onResults, onNote, onLoading, vi.fn());

    expect(onLoading).toHaveBeenCalledWith(false, 'a');
    expect(onResults).toHaveBeenCalledWith('a', []);
    expect(onNote).toHaveBeenCalledWith('a', '');
    expect(apiMock.searchAllFiles).not.toHaveBeenCalled();
  });

  it('debounces the walk and merges content hits after files', async () => {
    const onResults = vi.fn();
    const onNote = vi.fn();
    const onLoading = vi.fn();
    apiMock.searchContent.mockResolvedValue({
      success: true,
      data: {
        available: true,
        hits: [
          {
            path: '/srv/data/notes.md',
            name: 'notes.md',
            root: '/srv/data',
            root_name: 'Data',
            root_kind: 'share',
            snippet: 'matching sentence',
          },
        ],
      },
    });

    queryFiles('rep', onResults, onNote, onLoading, vi.fn());
    expect(onLoading).toHaveBeenCalledWith(true, 'rep');
    expect(apiMock.searchAllFiles).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(220);

    expect(apiMock.searchAllFiles).toHaveBeenCalledWith('rep', 8, false, undefined);
    const items = onResults.mock.calls.at(-1)?.[1] ?? [];
    expect(items.map((item: { id: string }) => item.id)).toEqual([
      'file-/srv/data/reports/report.pdf',
      'content-/srv/data/notes.md',
    ]);
    expect(onNote).toHaveBeenLastCalledWith('rep', '');
  });

  it('drops a superseded answer', async () => {
    const first = deferred<{ success: boolean; data: FileSearchReport }>();
    const second = deferred<{ success: boolean; data: FileSearchReport }>();
    apiMock.searchAllFiles
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);

    const onResults = vi.fn();
    queryFiles('aa', onResults, vi.fn(), vi.fn(), vi.fn());
    await vi.advanceTimersByTimeAsync(220);

    queryFiles('bb', onResults, vi.fn(), vi.fn(), vi.fn());
    await vi.advanceTimersByTimeAsync(220);

    first.resolve({ success: true, data: report({ query: 'aa' }) });
    await vi.advanceTimersByTimeAsync(0);
    expect(onResults).not.toHaveBeenCalled();

    second.resolve({ success: true, data: report({ query: 'bb', hits: [] }) });
    await vi.advanceTimersByTimeAsync(0);
    expect(onResults).toHaveBeenCalledWith('bb', expect.any(Array));
  });

  it('says the provider is unavailable and still keeps content hits', async () => {
    apiMock.searchAllFiles.mockResolvedValue({ success: false, error: 'down' });
    const onNote = vi.fn();
    const onResults = vi.fn();

    queryFiles('rep', onResults, onNote, vi.fn(), vi.fn());
    await vi.advanceTimersByTimeAsync(220);

    expect(onNote).toHaveBeenLastCalledWith('rep', 'search.files_unavailable');
    expect(onResults).toHaveBeenCalled();
  });

  it('passes the tag to the provider', async () => {
    queryFiles('rep', vi.fn(), vi.fn(), vi.fn(), vi.fn(), 'project-x');
    await vi.advanceTimersByTimeAsync(220);
    expect(apiMock.searchAllFiles).toHaveBeenCalledWith('rep', 8, false, 'project-x');
  });
});

describe('openHitInExplorer', () => {
  it('sets the one-shot folder intent and asks the shell to open the app', () => {
    const events: CustomEvent[] = [];
    const listener = (event: Event) => events.push(event as CustomEvent);
    window.addEventListener('hv-open-app', listener);

    openHitInExplorer({ path: '/srv/data/reports/report.pdf' });

    expect(get(explorerIntent)).toEqual({
      path: '/srv/data/reports',
      select: '/srv/data/reports/report.pdf',
    });
    expect(events.at(-1)?.detail).toEqual({ id: 'explorer' });

    window.removeEventListener('hv-open-app', listener);
  });
});

describe('the minimum query contract', () => {
  it('is two characters', () => {
    expect(MIN_FILE_QUERY).toBe(2);
  });
});
