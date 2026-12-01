/* =============================================================================
 * File          : listingFailure.ts
 * Author        : Nicolas Le Roux
 * Created       : 22/11/2026
 * Last modified : 22/11/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Classify a failed Explorer listing.
 *
 *   The Explorer re-lists the open folder from a background watcher event, and
 *   that refresh must stay silent on a *transient* failure (a brief restart, a
 *   single dropped request). It must never stay silent on "that folder is not
 *   there any more": keeping the previous listing made a folder deleted from
 *   another session look like an empty one, forever (2026-11-22).
 *
 *   The sentence reaching the component is already localised (see
 *   `$lib/utils/serverMessages` and `parseResponse()` in `services/api.ts`), so
 *   the English "Path not found" prefix is gone and the caller passes its
 *   locale's own wording as `pathNotFoundMarker`. The nested IO detail keeps the
 *   operating system's English sentence (`No such file or directory (os error
 *   2)`), which is why the `os error` fallbacks are language-independent.
 *
 * Dependencies:
 *   - none (pure)
 *
 * Usage:
 *   `isGoneFailure(raw, translate('explorer.path_not_found', { path: '\0' })
 *     .split('\0')[0])`
 * ============================================================================= */

/**
 * True when `raw` says the folder no longer exists.
 *
 * `pathNotFoundMarker` is the localised "Path not found: " prefix of the
 * interface language, without its placeholder (so the caller can rebuild it
 * from the catalogue key instead of hard-coding a translation here).
 */
export function isGoneFailure(raw: string, pathNotFoundMarker?: string): boolean {
  const text = (raw ?? '').trim();
  if (!text) return false;
  const marker = (pathNotFoundMarker ?? '').trim();
  if (marker && text.includes(marker)) return true;
  return /no such file|os error 2\b|not a directory|os error 20/i.test(text);
}
