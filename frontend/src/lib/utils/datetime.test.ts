/**
 * datetime — one formatter for the whole UI.
 *
 * The account cards (sessions, trusted devices, passkeys, sign-in history) used
 * `toLocaleString()`, which follows the *browser's* locale: on a French
 * appliance viewed from an en-US browser one card printed `11/21/2026` while
 * another printed `21 nov. 2026`. The interface language decides the format.
 */
import { describe, expect, it } from 'vitest';
import { dateLocale, formatDate, formatDateTime } from '$lib/utils/datetime';

describe('datetime — locale resolution', () => {
  it('maps each shipped UI language to its BCP 47 locale', () => {
    expect(dateLocale('fr')).toBe('fr-FR');
    expect(dateLocale('de')).toBe('de-DE');
    expect(dateLocale('es')).toBe('es-ES');
    expect(dateLocale('en')).toBe('en-US');
  });

  it('falls back to US English for an unknown or empty language', () => {
    expect(dateLocale('it')).toBe('en-US');
    expect(dateLocale('')).toBe('en-US');
    expect(dateLocale(null)).toBe('en-US');
    expect(dateLocale(undefined)).toBe('en-US');
  });
});

describe('datetime — formatting', () => {
  const at = '2026-11-21T09:42:00Z';

  it('formats a date in the interface language, not the browser locale', () => {
    // Sanity: the two locales really do order the fields differently.
    expect(formatDate(at, 'fr')).not.toBe(formatDate(at, 'en'));
    expect(formatDate(at, 'fr')).toMatch(/2026/);
    expect(formatDate(at, 'en')).toMatch(/2026/);
  });

  it('keeps an em dash for an empty or unparseable value', () => {
    expect(formatDate('', 'fr')).toBe('—');
    expect(formatDate(null, 'fr')).toBe('—');
    expect(formatDate('not-a-date', 'fr')).toBe('—');
    expect(formatDateTime(undefined, 'fr')).toBe('—');
  });

  it('formats a date and time with the same locale decision', () => {
    const fr = formatDateTime(at, 'fr');
    const en = formatDateTime(at, 'en');
    expect(fr).not.toBe(en);
    expect(fr).toMatch(/\d{1,2}:\d{2}/);
    expect(en).toMatch(/\d{1,2}:\d{2}/);
  });
});
