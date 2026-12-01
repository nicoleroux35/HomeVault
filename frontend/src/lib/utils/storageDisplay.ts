/* =============================================================================
 * File          : storageDisplay.ts
 * Author        : Nicolas Le Roux
 * Created       : 22/11/2026
 *
 * Description:
 *   Presentation rules for the Storage and RAID apps: the byte pair the
 *   virtual-disk card renders (big number + small unit), and the i18n key for
 *   every enumeration the API sends as a bare English word — a disk's role,
 *   its S.M.A.R.T. verdict, a pool's health and a consistency check's state.
 *
 *   The API carries those values verbatim (`"Data"`, `"Unknown"`, `"clean"`,
 *   `"idle"`); printing them directly put English words inside a French,
 *   German or Spanish screen. Keeping the mapping here — pure, no Svelte, no
 *   translation runtime — makes each rule testable and keeps the component
 *   reading like markup.
 *
 * Dependencies:
 *   - none
 *
 * Usage:
 *   `import { byteParts, diskRoleKey } from '$lib/utils/storageDisplay';`
 * ============================================================================= */

/** The two halves of a capacity figure, styled separately by the card. */
export interface ByteParts {
  value: string;
  unit: string;
}

const KB = 1024;
const MB = KB * 1024;
const GB = MB * 1024;
const TB = GB * 1024;

/**
 * Capacity, split into value and unit: `{ value: '299', unit: 'MB' }`.
 *
 * The previous pair only knew GB and TB, so a virtual disk smaller than a
 * gigabyte rendered "0 GB / 0 GB" — a 300 MB array looked empty and broken.
 * One decimal from MB up (an array shown as "1.5 TB" must not read "2 TB"),
 * none below.
 */
export function byteParts(bytes: number | null | undefined): ByteParts {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes) || bytes <= 0) {
    return { value: '0', unit: 'B' };
  }
  if (bytes >= TB) return { value: (bytes / TB).toFixed(1), unit: 'TB' };
  if (bytes >= GB) return { value: (bytes / GB).toFixed(1), unit: 'GB' };
  if (bytes >= MB) return { value: (bytes / MB).toFixed(1), unit: 'MB' };
  if (bytes >= KB) return { value: String(Math.round(bytes / KB)), unit: 'KB' };
  return { value: String(Math.round(bytes)), unit: 'B' };
}

/** `detect_disk_role`'s closed vocabulary → translation key. */
const ROLE_KEYS: Record<string, string> = {
  system: 'storage.role_system',
  data: 'storage.role_data',
  raid: 'storage.role_raid',
  'zfs pool': 'storage.role_zfs',
  btrfs: 'storage.role_btrfs',
  available: 'storage.role_available',
  unassigned: 'storage.role_unassigned',
};

/** Translation key for a disk role; `null` when the value is unknown. */
export function diskRoleKey(role: string | null | undefined): string | null {
  const key = (role ?? '').trim().toLowerCase();
  return ROLE_KEYS[key] ?? null;
}

/** `smart_status` (`Healthy`/`Failed`/`Unknown`) → translation key. */
export function smartStatusKey(status: string | null | undefined): string | null {
  switch ((status ?? '').trim().toLowerCase()) {
    case 'healthy':
    case 'passed':
      return 'storage.smart_healthy';
    case 'failed':
      return 'storage.smart_failed';
    case 'unknown':
    case '':
      return 'storage.smart_unknown';
    default:
      return null;
  }
}

/**
 * A virtual disk's health word → translation key.
 *
 * mdadm reports `clean`/`degraded`/`inactive` (from sysfs), ZFS `ONLINE`/
 * `DEGRADED`/`FAULTED`, Btrfs `clean`/`degraded`. The card used to print them
 * raw — "clean" and "ONLINE" in a French UI, and an empty string as
 * "Unknown" with a warning triangle on a perfectly healthy array.
 */
export function poolHealthKey(health: string | null | undefined): string {
  const h = (health ?? '').trim().toLowerCase();
  if (!h) return 'storage.vd_health_unknown';
  // Loss of redundancy wins over "clean": mdadm reports `clean, degraded`,
  // ZFS `ONLINE`/`DEGRADED`, and the state that matters is the worst word.
  if (h.includes('faulted') || h.includes('failed') || h.includes('offline') || h.includes('error')) {
    return 'storage.vd_health_failed';
  }
  if (h.includes('degraded') || h.includes('resilvering') || h.includes('rebuild')) {
    return 'storage.vd_health_degraded';
  }
  if (h.includes('inactive') || h.includes('suspended') || h.includes('unavailable')) {
    return 'storage.vd_health_inactive';
  }
  if (/(^|[\s,])online|healthy|clean|optimal|active/.test(h)) return 'storage.vd_health_healthy';
  return 'storage.vd_health_unknown';
}

/**
 * A consistency check's state → translation key, or `null` when the value is
 * a descriptive sentence the caller should show as-is.
 *
 * mdadm answers with a `sync_action` token (`idle`, `check`, `resync`,
 * `reshape`, `repair`, `recover`). ZFS and Btrfs answer with their own
 * `scan:` / `Status:` line, which is technical detail — the card shows it
 * verbatim rather than pretending to translate a tool's progress report.
 */
export function scrubStateKey(status: string | null | undefined): string | null {
  const s = (status ?? '').trim().toLowerCase();
  if (!s || s === 'idle') return 'storage.scrub_idle';
  if (s === 'check') return 'storage.scrub_check';
  if (s === 'resync') return 'storage.scrub_resync';
  if (s === 'reshape') return 'storage.scrub_reshape';
  if (s === 'repair') return 'storage.scrub_repair';
  if (s === 'recover') return 'storage.scrub_recover';
  return null;
}
