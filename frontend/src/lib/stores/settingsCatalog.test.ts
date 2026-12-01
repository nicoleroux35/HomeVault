/**
 * settingsCatalog — the pure catalog behind the Settings rail and ⌘K.
 *
 * The screen and the global search both read the same list; these tests pin
 * the invariants they depend on (unique keys, complete labels, a translated
 * projection with lowercased search terms) without mounting Svelte.
 */
import { get } from 'svelte/store';
import { describe, expect, it } from 'vitest';

import {
  SETTINGS_CATEGORIES,
  findSettingsCategory,
  pendingSettingsCategory,
  requestSettingsCategory,
  settingsSearchItems,
} from '$lib/stores/settingsCatalog';

describe('settingsCatalog', () => {
  it('declares unique keys with every field the rail and header need', () => {
    const keys = SETTINGS_CATEGORIES.map((category) => category.key);
    expect(new Set(keys).size).toBe(keys.length);

    for (const category of SETTINGS_CATEGORIES) {
      expect(category.labelKey, category.key).toMatch(/^settings\./);
      expect(category.subtitleKey, category.key).toMatch(/^settings\./);
      expect(category.accent, category.key).toMatch(/^var\(--hv-settings-cat-/);
      expect(category.keywords.length, category.key).toBeGreaterThan(0);
    }
  });

  it('finds a category by its stable key and returns undefined for an unknown one', () => {
    expect(findSettingsCategory('security')?.key).toBe('security');
    expect(findSettingsCategory('definitely-not-a-category')).toBeUndefined();
  });

  it('projects every category for global search with translated, lowercased terms', () => {
    const items = settingsSearchItems((key) => `T(${key})`);

    expect(items).toHaveLength(SETTINGS_CATEGORIES.length);
    for (const item of items) {
      expect(item.title).toBe(`T(${item.labelKey})`);
      expect(item.description).toBe(`T(${item.subtitleKey})`);
      expect(item.searchKeywords).toContain(item.title.toLowerCase());
      expect(item.searchKeywords).toContain(item.description.toLowerCase());
      expect(item.searchKeywords).toContain(item.key);
      for (const keyword of item.keywords) {
        expect(item.searchKeywords).toContain(keyword);
      }
    }

    const security = items.find((item) => item.key === 'security');
    expect(security?.searchKeywords).toContain('tls');
    expect(security?.searchKeywords).toContain('firewall');
  });

  it('records a pending category request for the screen to consume', () => {
    requestSettingsCategory('appearance');
    expect(get(pendingSettingsCategory)).toBe('appearance');
  });
});
