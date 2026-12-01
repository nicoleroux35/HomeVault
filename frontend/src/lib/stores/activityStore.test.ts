/**
 * activityStore — the desktop's background-activity feed.
 *
 * Two invariants matter: a failing backend must be polled with the documented
 * exponential backoff (not twice a second), and a hidden tab or a signed-out
 * user must not spend requests at all. The readable starts on subscription and
 * stops on unsubscribe, so every test owns its lifecycle.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { ActivityTask } from '$lib/services/api';

const apiMock = vi.hoisted(() => ({ getActivity: vi.fn() }));

vi.mock('$lib/services/api', () => ({ api: apiMock }));

import { authStore } from '$lib/stores/auth';
import {
  ACTIVE_STATES,
  FAILURE_TOLERANCE,
  POLL_MAX_MS,
  POLL_MS,
  activeCount,
  activity,
  nextPollDelay,
} from '$lib/stores/activityStore';

function task(overrides: Partial<ActivityTask> = {}): ActivityTask {
  return {
    id: 'job-1',
    kind: 'backup',
    state: 'running',
    label: '',
    progress: 10,
    detail: null,
    bytes_processed: null,
    bytes_total: null,
    speed_bps: null,
    eta_seconds: null,
    method: null,
    ...overrides,
  };
}

let visibility: DocumentVisibilityState = 'visible';
let stop: (() => void) | undefined;

function setVisibility(value: DocumentVisibilityState) {
  visibility = value;
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    get: () => visibility,
  });
}

async function flush() {
  await vi.advanceTimersByTimeAsync(0);
}

describe('nextPollDelay', () => {
  it('is the base cadence while healthy, then doubles up to the cap', () => {
    expect(nextPollDelay(0)).toBe(POLL_MS);
    expect(nextPollDelay(1)).toBe(POLL_MS * 2);
    expect(nextPollDelay(2)).toBe(POLL_MS * 4);
    expect(nextPollDelay(3)).toBe(POLL_MS * 8);
    expect(nextPollDelay(16)).toBe(POLL_MAX_MS);
    expect(nextPollDelay(99)).toBe(POLL_MAX_MS);
  });
});

describe('activeCount', () => {
  it('counts pending and running rows only', () => {
    const rows = [
      task({ id: 'a', state: 'pending' }),
      task({ id: 'b', state: 'running' }),
      task({ id: 'c', state: 'failed' }),
      task({ id: 'd', state: 'cancelled' }),
    ];
    expect(activeCount(rows)).toBe(2);
    expect(ACTIVE_STATES).toEqual(['pending', 'running']);
  });
});

describe('activity readable', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllTimers();
    vi.setSystemTime(0);
    setVisibility('visible');
    apiMock.getActivity.mockReset();
    authStore.set({ user: { username: 'alice' } } as never);
  });

  afterEach(() => {
    stop?.();
    stop = undefined;
    vi.useRealTimers();
    setVisibility('visible');
  });

  it('polls while visible and publishes the active count', async () => {
    apiMock.getActivity.mockResolvedValue({
      success: true,
      data: [task({ id: 'a', state: 'running' }), task({ id: 'b', state: 'failed' })],
    });

    const seen: Array<{ count: number; tasks: number }> = [];
    stop = activity.subscribe((state) =>
      seen.push({ count: state.count, tasks: state.tasks.length }),
    );

    await flush();
    expect(apiMock.getActivity).toHaveBeenCalledTimes(1);
    expect(seen.at(-1)).toEqual({ count: 1, tasks: 2 });

    await vi.advanceTimersByTimeAsync(POLL_MS);
    expect(apiMock.getActivity).toHaveBeenCalledTimes(2);

  });

  it('does not spend a request while the tab is hidden, then polls on return', async () => {
    apiMock.getActivity.mockResolvedValue({ success: true, data: [] });
    setVisibility('hidden');

    stop = activity.subscribe(() => undefined);
    await flush();
    expect(apiMock.getActivity).not.toHaveBeenCalled();

    setVisibility('visible');
    document.dispatchEvent(new Event('visibilitychange'));
    await flush();
    expect(apiMock.getActivity).toHaveBeenCalledTimes(1);

  });

  it('clears the feed without a request when nobody is signed in', async () => {
    authStore.set({ user: null } as never);
    stop = activity.subscribe(() => undefined);

    await flush();
    expect(apiMock.getActivity).not.toHaveBeenCalled();

  });

  it('tolerates one transport miss, then clears and backs off', async () => {
    apiMock.getActivity.mockResolvedValueOnce({
      success: true,
      data: [task({ id: 'a', state: 'running' })],
    });
    const seen: number[] = [];
    stop = activity.subscribe((state) => seen.push(state.tasks.length));
    await flush();
    expect(seen.at(-1)).toBe(1);

    apiMock.getActivity.mockResolvedValueOnce({ success: false, http_status: 500 });
    await vi.advanceTimersByTimeAsync(POLL_MS);
    expect(apiMock.getActivity).toHaveBeenCalledTimes(2);
    expect(seen.at(-1)).toBe(1); // one miss is tolerated

    apiMock.getActivity.mockResolvedValueOnce({ success: false, http_status: 500 });
    await vi.advanceTimersByTimeAsync(nextPollDelay(1));
    expect(apiMock.getActivity).toHaveBeenCalledTimes(3);
    expect(seen.at(-1)).toBe(0); // second consecutive miss clears

    // The next attempt waits for the 8 s step, not the base cadence.
    const before = apiMock.getActivity.mock.calls.length;
    await vi.advanceTimersByTimeAsync(nextPollDelay(2) - 1);
    expect(apiMock.getActivity).toHaveBeenCalledTimes(before);
    await vi.advanceTimersByTimeAsync(1);
    expect(apiMock.getActivity).toHaveBeenCalledTimes(before + 1);

  });

  it('clears immediately on a well-formed refusal and keeps the base cadence', async () => {
    apiMock.getActivity.mockResolvedValueOnce({
      success: true,
      data: [task({ id: 'a', state: 'running' })],
    });
    const seen: number[] = [];
    stop = activity.subscribe((state) => seen.push(state.tasks.length));
    await flush();
    expect(seen.at(-1)).toBe(1);

    apiMock.getActivity.mockResolvedValueOnce({ success: false, http_status: 401 });
    await vi.advanceTimersByTimeAsync(POLL_MS);
    expect(seen.at(-1)).toBe(0);

    apiMock.getActivity.mockResolvedValueOnce({ success: true, data: [] });
    await vi.advanceTimersByTimeAsync(POLL_MS);
    expect(apiMock.getActivity).toHaveBeenCalledTimes(3);

  });

  it('tolerates a single transport failure, then clears', async () => {
    const seen: number[] = [];
    apiMock.getActivity.mockRejectedValueOnce(new Error('offline'));
    stop = activity.subscribe((state) => seen.push(state.tasks.length));

    await flush();
    expect(seen.at(-1)).toBe(0); // already empty, but no throw

    apiMock.getActivity.mockRejectedValueOnce(new Error('offline'));
    await vi.advanceTimersByTimeAsync(nextPollDelay(1));
    expect(apiMock.getActivity).toHaveBeenCalledTimes(2);

  });

  it('removes its timer and visibility listener on unsubscribe', async () => {
    apiMock.getActivity.mockResolvedValue({ success: true, data: [] });
    stop = activity.subscribe(() => undefined);
    await flush();
    expect(apiMock.getActivity).toHaveBeenCalledTimes(1);

    stop?.();
    stop = undefined;
    const calls = apiMock.getActivity.mock.calls.length;
    await vi.advanceTimersByTimeAsync(POLL_MAX_MS);
    expect(apiMock.getActivity).toHaveBeenCalledTimes(calls);

    document.dispatchEvent(new Event('visibilitychange'));
    await flush();
    expect(apiMock.getActivity).toHaveBeenCalledTimes(calls);
  });
});
