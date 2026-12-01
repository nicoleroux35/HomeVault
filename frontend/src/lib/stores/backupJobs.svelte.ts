/* =============================================================================
 * File          : backupJobs.svelte.ts
 * Author        : Nicolas Le Roux
 * Created       : 13/10/2026
 * Last modified : 21/10/2026 by Nicolas Le Roux
 * Version       : 1.1.0
 *
 * Description:
 *   Persistent backup/restore job tracking for the floating progress
 *   island. Module-level state (not per-component) so a job keeps reporting
 *   while the operator navigates elsewhere; trackJob subscribes to the
 *   job's SSE progress stream, jobs settle to done/failed and stay listed
 *   until dismissed. Tracking is idempotent per job id.
 *
 * Dependencies:
 *   - svelte (>= 5, runes)
 *
 * Usage:
 *   trackJob(jobId, label, onSettle?) right after starting a backup/restore;
 *   `onSettle` refreshes the page once the run really ends;
 *   trackedJobs()/activeTrackedJobs() feed the island.
 * =============================================================================
 */

/**
 * Persistent backup/restore job tracking for the floating progress island.
 *
 * Module-level state (not per-component): a backup keeps reporting while the
 * operator navigates to another app, and the island re-renders wherever it is
 * mounted. `trackJob` subscribes to the job's SSE progress stream; jobs
 * settle to `done`/`failed` and stay listed until dismissed.
 */
import { api } from '$lib/services/api';

export interface TrackedJob {
  jobId: string;
  label: string;
  progress: number;
  message: string;
  state: 'running' | 'done' | 'failed' | 'cancelled';
}

const jobs = $state<TrackedJob[]>([]);
const seen = new Set<string>();
/** One status poller per tracked job, so a dismissed job stops polling. */
const pollers = new Map<string, ReturnType<typeof setInterval>>();

export function trackedJobs(): TrackedJob[] {
  return jobs;
}

/** Subscribe to a progress job and surface it in the island. Idempotent. */
export function trackJob(jobId: string, label: string, onSettle?: () => void): void {
  if (!jobId || seen.has(jobId)) return;
  seen.add(jobId);
  jobs.push({ jobId, label, progress: 0, message: label, state: 'running' });
  // Mutate the *proxy* the array now holds, not the literal pushed into it:
  // Svelte only tracks writes made through the proxy, so updating the raw
  // object left an island row stuck on "running" even after the job settled.
  const entry = jobs[jobs.length - 1];
  // `onSettle` runs once, whichever way the job ends. The backup page uses it
  // to refresh the snapshot/job lists when the run actually finishes: the
  // start endpoint now answers immediately, so refreshing at that moment
  // would list the *previous* state.
  let settled = false;
  let pollId: ReturnType<typeof setInterval> | undefined;
  const stopPolling = () => {
    if (pollId) {
      clearInterval(pollId);
      pollId = undefined;
    }
    pollers.delete(jobId);
  };
  const settle = () => {
    if (settled) return;
    settled = true;
    stopPolling();
    onSettle?.();
  };
  // The stream is the live path, the status endpoint is the guarantee: a job
  // whose terminal event is never broadcast (restic backups do exactly that)
  // used to leave the island spinning forever and the "on settle" refresh
  // never ran. Two seconds is short enough for a one-second backup to settle
  // almost immediately and cheap enough for a long one.
  const poll = async () => {
    if (settled) {
      stopPolling();
      return;
    }
    const res = await api.getProgressStatus(jobId).catch(() => null);
    const status = res?.data;
    if (!status || settled) return;
    if (typeof status.progress === 'number') entry.progress = status.progress;
    if (status.message) entry.message = status.message;
    if (status.state === 'completed') {
      entry.progress = 100;
      entry.state = 'done';
      settle();
    } else if (status.state === 'failed') {
      entry.state = 'failed';
      settle();
    } else if (status.state === 'cancelled') {
      entry.state = 'cancelled';
      settle();
    }
  };
  pollId = setInterval(poll, 2_000);
  pollers.set(jobId, pollId);
  api.subscribeToProgress(
    jobId,
    (event: any) => {
      entry.progress = typeof event.progress === 'number' ? event.progress : entry.progress;
      entry.message = event.message || entry.message;
      if (event.state === 'failed') {
        entry.state = 'failed';
        settle();
      } else if (event.state === 'cancelled') {
        entry.state = 'cancelled';
        settle();
      }
    },
    (event: any) => {
      // A stream can close after a terminal `failed` event. The first outcome
      // wins: flipping it to `done` here would tell the operator a failed
      // backup succeeded.
      if (settled) return;
      // The terminal SSE event carries the final sentence ("Restic backup
      // completed successfully"). Dropping it left the island on the last
      // status tick — a finished backup kept reading "Starting restic
      // backup..." next to a done icon, because the 2 s status poller lost
      // the race.
      if (typeof event?.progress === 'number') entry.progress = event.progress;
      if (event?.message) entry.message = event.message;
      entry.progress = 100;
      entry.state = 'done';
      settle();
    },
    () => {
      // A dropped SSE connection is not proof that the operation failed. The
      // status poller above is the authoritative fallback and will settle the
      // row when the server reports a terminal state.
      if (settled) return;
    },
  );
}

export function dismissJob(jobId: string): void {
  const i = jobs.findIndex((j) => j.jobId === jobId);
  if (i >= 0) jobs.splice(i, 1);
  const pollId = pollers.get(jobId);
  if (pollId) {
    clearInterval(pollId);
    pollers.delete(jobId);
  }
}

export function activeTrackedJobs(): TrackedJob[] {
  return jobs.filter((j) => j.state === 'running');
}
