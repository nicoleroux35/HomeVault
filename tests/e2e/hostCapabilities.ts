import { execFileSync } from 'node:child_process';

/**
 * Host account creation (`POST /api/users`, `POST /api/groups`) runs
 * `sudo useradd` / `sudo groupadd` on the server. A workstation where sudo
 * needs an interactive password refuses it with
 * `sudo: a terminal is required to read the password`.
 *
 * The users/groups specs build their fixtures through that API, so on such a
 * host every test in the file would fail before it could assert anything.
 * CI runs these stages in a root container; locally the honest outcome is a
 * visible skip, not a red suite that hides real regressions.
 */
export function hostAccountCreationAvailable(): boolean {
  if (process.platform !== 'linux') return true;
  if (typeof process.getuid === 'function' && process.getuid() === 0) return true;
  try {
    execFileSync('sudo', ['-n', 'true'], { stdio: 'ignore', timeout: 5_000 });
    return true;
  } catch {
    return false;
  }
}

export const HOST_ACCOUNT_SKIP =
  'host account creation needs passwordless sudo (or root); the root CI runner covers it';

/**
 * The fixture these specs need is a **plain HomeVault member** — a database
 * row with no home folder and no OS group. Creating one runs no `sudo
 * useradd`, so gating the whole file on passwordless sudo skipped six real
 * tests on every workstation where sudo asks for a password (they only ran in
 * the root CI container).
 *
 * Probe the fixture itself instead: the caller skips with the server's reason
 * when the account cannot be created, and runs the file otherwise.
 */
export function fixtureMemberSkipReason(created: unknown): string | null {
  const body = created as { success?: boolean; message?: string; error?: string } | undefined;
  if (body && body.success === true) return null;
  const why = body?.message || body?.error || 'unknown refusal';
  return `the fixture member account cannot be created on this host: ${why}`;
}
