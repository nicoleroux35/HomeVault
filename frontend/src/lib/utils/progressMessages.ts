/* =============================================================================
 * File          : progressMessages.ts
 * Author        : Nicolas Le Roux
 * Created       : 25/11/2026
 * Last modified : 25/11/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Translate the progress sentences the backup jobs stream on the floating
 *   progress island.
 *
 *   Progress events are produced by the Rust handlers (`src/handlers/restic.rs`,
 *   `src/restic.rs`, `src/restic_scheduler.rs`) and travel as raw English
 *   text: unlike an API envelope they never pass through
 *   `localizeServerMessage`, so a French, German or Spanish interface showed
 *   "Starting restic backup..." and "Restic backup completed successfully"
 *   verbatim. This catalogue covers the sentences a backup, restore or check
 *   emits; an unknown message (restic's own technical reason) is returned
 *   unchanged, so a real failure stays visible instead of disappearing.
 *
 * Dependencies:
 *   - $lib/stores/i18n
 *
 * Usage:
 *   `localizeProgressMessage(job.message)` in the progress island.
 * ============================================================================= */

import { translate } from '$lib/stores/i18n';

/** One known progress sentence: the key and the values it interpolates. */
interface Rule {
  pattern: RegExp;
  key: string;
  vars?: string[];
}

/** Longest/most specific first: the first match wins. */
const RULES: Rule[] = [
  { pattern: /^Starting restic backup\.\.\.$/, key: 'restic.progress_starting' },
  {
    pattern: /^Starting scheduled restic backup\.\.\.$/,
    key: 'restic.progress_starting_scheduled',
  },
  {
    pattern: /^Backing up (\d+)\/(\d+) files$/,
    key: 'restic.progress_files',
    vars: ['done', 'total'],
  },
  { pattern: /^Backing up…$/, key: 'restic.progress_scanning' },
  { pattern: /^Restic backup completed successfully$/, key: 'restic.progress_backup_done' },
  {
    pattern: /^Scheduled backup completed successfully$/,
    key: 'restic.progress_scheduled_done',
  },
  { pattern: /^Backup cancelled$/, key: 'restic.progress_backup_cancelled' },
  { pattern: /^Restore completed successfully$/, key: 'restic.progress_restore_done' },
  { pattern: /^Restore cancelled$/, key: 'restic.progress_restore_cancelled' },
  {
    pattern: /^restoring snapshot (\S+)\b.*$/,
    key: 'restic.progress_restoring',
    vars: ['id'],
  },
  {
    pattern: /^restored\s+(.+?)(?:\s+with size\b.*)?$/,
    key: 'restic.progress_restored',
    vars: ['path'],
  },
  { pattern: /^Repository is healthy$/, key: 'restic.progress_check_ok' },
  { pattern: /^Repository check found issues$/, key: 'restic.progress_check_failed' },
  { pattern: /^Check cancelled$/, key: 'restic.progress_check_cancelled' },
  { pattern: /^Restic CLI not found$/, key: 'restic.progress_restic_missing' },
  {
    pattern: /^Restic command failed:\s*([\s\S]*)$/,
    key: 'restic.progress_command_failed',
    vars: ['detail'],
  },
];

/** Translate a backup-job progress sentence; unknown text is returned as-is. */
export function localizeProgressMessage(message: string): string {
  if (!message) return message;
  const text = message.trim();
  for (const rule of RULES) {
    const match = text.match(rule.pattern);
    if (!match) continue;
    const vars: Record<string, string> = {};
    rule.vars?.forEach((name, i) => {
      vars[name] = match[i + 1];
    });
    return translate(rule.key, vars);
  }
  return message;
}