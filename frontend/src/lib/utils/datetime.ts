/* =============================================================================
 * File          : datetime.ts
 * Author        : Nicolas Le Roux
 * Created       : 21/11/2026
 *
 * Description:
 *   One date/time formatter for the whole UI. The interface language decides
 *   the locale (`fr` → `fr-FR`, …), never the browser's own locale: a French
 *   appliance must render "21 nov. 2026" even when the browser is en-US, and
 *   two cards of the same screen must not disagree on the order of day and
 *   month.
 *
 * Dependencies:
 *   - none
 *
 * Usage:
 *   `formatDate(iso, $languageStore)` / `formatDateTime(iso, $languageStore)`.
 * ============================================================================= */

/** UI language → BCP 47 locale. Unknown/empty falls back to US English. */
export const DATE_LOCALE_MAP: Record<string, string> = {
  en: 'en-US',
  fr: 'fr-FR',
  de: 'de-DE',
  es: 'es-ES',
};

/** The BCP 47 locale a UI language maps to. */
export function dateLocale(language: string | null | undefined): string {
  return DATE_LOCALE_MAP[(language ?? '').toLowerCase()] ?? 'en-US';
}

function parse(value: string | Date | null | undefined): Date | null {
  if (!value) return null;
  const d = value instanceof Date ? value : new Date(value);
  return Number.isNaN(d.getTime()) ? null : d;
}

/**
 * A calendar date in the interface language (`21 nov. 2026` / `Nov 21, 2026`).
 * An empty or unparseable value renders an em dash, never "Invalid Date".
 */
export function formatDate(
  value: string | Date | null | undefined,
  language: string | null | undefined,
): string {
  const d = parse(value);
  if (!d) return '—';
  return d.toLocaleDateString(dateLocale(language), {
    day: 'numeric',
    month: 'short',
    year: 'numeric',
  });
}

/**
 * A date and its time in the interface language
 * (`21 nov. 2026, 09:42` / `Nov 21, 2026, 09:42`). Used by the account cards
 * (sessions, trusted devices, passkeys, sign-in history).
 */
export function formatDateTime(
  value: string | Date | null | undefined,
  language: string | null | undefined,
): string {
  const d = parse(value);
  if (!d) return '—';
  return d.toLocaleString(dateLocale(language), {
    day: 'numeric',
    month: 'short',
    year: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });
}
