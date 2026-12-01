/**
 * backupJobs — the floating progress island's job tracker.
 *
 * Module-level runes state: a backup keeps reporting while the operator
 * navigates. The contract is idempotent tracking, one settle callback however
 * the stream ends, and a settled job that stays listed until dismissed.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const apiMock = vi.hoisted(() => ({
  subscribeToProgress: vi.fn(),
  getProgressStatus: vi.fn(),
}));
vi.mock('$lib/services/api', () => ({ api: apiMock }));

type Stream = {
  onEvent: (event: { progress?: number; message?: string; state?: string }) => void;
  onComplete: (event?: { progress?: number; message?: string; state?: string }) => void;
  onError: () => void;
};

let streams: Stream[] = [];

async function load() {
  vi.resetModules();
  streams = [];
  apiMock.subscribeToProgress.mockReset();
  apiMock.getProgressStatus.mockReset();
  apiMock.getProgressStatus.mockResolvedValue({ success: true, data: null });
  apiMock.subscribeToProgress.mockImplementation(
    (_jobId: string, onEvent: Stream['onEvent'], onComplete: Stream['onComplete'], onError: Stream['onError']) => {
      streams.push({ onEvent, onComplete, onError });
    },
  );
  const mod = await import('$lib/stores/backupJobs.svelte');
  return mod;
}

describe('backupJobs', () => {
  beforeEach(() => {
    streams = [];
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('tracks a job once and exposes it as active', async () => {
    const { trackJob, trackedJobs, activeTrackedJobs } = await load();

    trackJob('job-1', 'Nightly backup');
    trackJob('job-1', 'Nightly backup'); // idempotent
    trackJob('', 'ignored');

    expect(apiMock.subscribeToProgress).toHaveBeenCalledTimes(1);
    expect(trackedJobs()).toHaveLength(1);
    expect(trackedJobs()[0]).toMatchObject({
      jobId: 'job-1',
      label: 'Nightly backup',
      progress: 0,
      state: 'running',
    });
    expect(activeTrackedJobs()).toHaveLength(1);
  });

  it('updates progress and message from the stream', async () => {
    const { trackJob, trackedJobs } = await load();
    trackJob('job-2', 'Restore');
    streams[0].onEvent({ progress: 42, message: 'half way' });

    expect(trackedJobs()[0]).toMatchObject({ progress: 42, message: 'half way' });
  });

  it('settles to done at 100 % and calls onSettle once', async () => {
    const { trackJob, trackedJobs, activeTrackedJobs } = await load();
    const onSettle = vi.fn();
    trackJob('job-3', 'Backup', onSettle);

    streams[0].onComplete();
    streams[0].onComplete();

    expect(trackedJobs()[0]).toMatchObject({ progress: 100, state: 'done' });
    expect(activeTrackedJobs()).toHaveLength(0);
    expect(onSettle).toHaveBeenCalledTimes(1);
  });

  it('keeps the terminal message the done event carries', async () => {
    // A real backup broadcasts one last event with progress 100 and the
    // closing sentence. The row must not stay on "Starting restic backup..."
    // just because the stream settled before the 2 s status poller ran.
    const { trackJob, trackedJobs } = await load();
    trackJob('job-done-msg', 'Backup');

    streams[0].onEvent({ progress: 1, message: 'Starting restic backup...' });
    streams[0].onComplete({
      progress: 100,
      message: 'Restic backup completed successfully',
      state: 'completed',
    });

    expect(trackedJobs()[0]).toMatchObject({
      state: 'done',
      progress: 100,
      message: 'Restic backup completed successfully',
    });
  });

  it('marks a failed event and calls onSettle once', async () => {
    const { trackJob, trackedJobs } = await load();
    const onSettle = vi.fn();
    trackJob('job-4', 'Backup', onSettle);

    streams[0].onEvent({ state: 'failed', message: 'disk full' });
    streams[0].onComplete();

    expect(trackedJobs()[0]).toMatchObject({ state: 'failed', message: 'disk full' });
    expect(onSettle).toHaveBeenCalledTimes(1);
  });

  it('does not turn a transport error into a false job failure', async () => {
    const { trackJob, trackedJobs } = await load();
    const onSettle = vi.fn();
    trackJob('job-5', 'Backup', onSettle);

    streams[0].onError();

    expect(trackedJobs()[0].state).toBe('running');
    expect(onSettle).not.toHaveBeenCalled();
  });

  it('settles a cancelled stream without reporting success', async () => {
    const { trackJob, trackedJobs } = await load();
    const onSettle = vi.fn();
    trackJob('job-cancelled', 'Backup', onSettle);

    streams[0].onEvent({ state: 'cancelled', message: 'Cancelled by admin' });
    streams[0].onComplete();

    expect(trackedJobs()[0]).toMatchObject({
      state: 'cancelled',
      message: 'Cancelled by admin',
    });
    expect(onSettle).toHaveBeenCalledOnce();
  });

  it('uses the status poller after a transient stream error', async () => {
    vi.useFakeTimers();
    const { trackJob, trackedJobs } = await load();
    trackJob('job-poll', 'Backup');
    streams[0].onError();
    expect(trackedJobs()[0].state).toBe('running');

    apiMock.getProgressStatus.mockResolvedValue({
      success: true,
      data: { state: 'completed', progress: 100, message: 'Done' },
    });
    await vi.advanceTimersByTimeAsync(2_000);

    expect(trackedJobs()[0]).toMatchObject({ state: 'done', progress: 100 });
  });

  it('settles a cancelled status poll', async () => {
    vi.useFakeTimers();
    const { trackJob, trackedJobs } = await load();
    trackJob('job-poll-cancelled', 'Backup');
    apiMock.getProgressStatus.mockResolvedValue({
      success: true,
      data: { state: 'cancelled', progress: 0, message: 'Cancelled by admin' },
    });
    await vi.advanceTimersByTimeAsync(2_000);

    expect(trackedJobs()[0]).toMatchObject({ state: 'cancelled' });
  });

  it('dismisses a settled job and leaves the others', async () => {
    const { trackJob, dismissJob, trackedJobs } = await load();
    trackJob('job-6', 'A');
    trackJob('job-7', 'B');

    dismissJob('job-6');
    dismissJob('ghost');

    expect(trackedJobs().map((job) => job.jobId)).toEqual(['job-7']);
  });
});
