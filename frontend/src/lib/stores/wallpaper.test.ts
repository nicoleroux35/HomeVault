/**
 * wallpaper — the desktop background choice and its coercion rules.
 *
 * Every stored or server-sent value passes through `normalizeWallpaper`, so a
 * stale export, a legacy colour string or a hostile URL can never point the
 * desktop at a broken/foreign image. The store is the only writer of the
 * localStorage key.
 */
import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  BUNDLED_WALLPAPERS,
  normalizeWallpaper,
  serializeWallpaper,
  wallpaperStore,
} from '$lib/stores/wallpaper';

describe('normalizeWallpaper', () => {
  it('falls back to the built-in gradient for empty or unusable values', () => {
    for (const raw of [undefined, null, '', '   ', '#4a90d9', 42, false, [], {}]) {
      expect(normalizeWallpaper(raw)).toEqual({ type: 'default' });
    }
  });

  it('accepts a bare bundled path and an image object', () => {
    expect(normalizeWallpaper('/wallpapers/hv-07.webp')).toEqual({
      type: 'image',
      value: '/wallpapers/hv-07.webp',
    });
    expect(normalizeWallpaper({ type: 'image', value: '/wallpapers/hv-44.webp' })).toEqual({
      type: 'image',
      value: '/wallpapers/hv-44.webp',
    });
  });

  it('accepts the JSON-encoded forms the settings API and exports use', () => {
    expect(normalizeWallpaper('{"type":"image","value":"/wallpapers/hv-01.webp"}')).toEqual({
      type: 'image',
      value: '/wallpapers/hv-01.webp',
    });
    expect(normalizeWallpaper('{"type":"default"}')).toEqual({ type: 'default' });
    expect(normalizeWallpaper('{"type":"image","value":"/wallpapers/hv-02.webp"}')).toEqual({
      type: 'image',
      value: '/wallpapers/hv-02.webp',
    });
  });

  it('refuses an image outside /wallpapers/ and invalid JSON', () => {
    expect(normalizeWallpaper({ type: 'image', value: 'https://evil.example/x.png' })).toEqual({
      type: 'default',
    });
    expect(normalizeWallpaper({ type: 'image', value: 'javascript:alert(1)' })).toEqual({
      type: 'default',
    });
    expect(normalizeWallpaper('{not-json')).toEqual({ type: 'default' });
  });
});

describe('serializeWallpaper', () => {
  it('uses an empty string for the gradient and JSON for a photo', () => {
    expect(serializeWallpaper({ type: 'default' })).toBe('');
    expect(serializeWallpaper({ type: 'image', value: '/wallpapers/hv-09.webp' })).toBe(
      '{"type":"image","value":"/wallpapers/hv-09.webp"}',
    );
  });

  it('round-trips every bundled wallpaper', () => {
    for (const wallpaper of BUNDLED_WALLPAPERS) {
      const config = { type: 'image' as const, value: wallpaper.url };
      expect(normalizeWallpaper(serializeWallpaper(config))).toEqual(config);
    }
  });
});

describe('wallpaperStore', () => {
  beforeEach(() => {
    localStorage.clear();
    wallpaperStore.reset();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('starts on the built-in gradient and persists every change', () => {
    expect(get(wallpaperStore)).toEqual({ type: 'default' });

    wallpaperStore.setWallpaper({ type: 'image', value: '/wallpapers/hv-03.webp' });
    expect(get(wallpaperStore)).toEqual({ type: 'image', value: '/wallpapers/hv-03.webp' });
    expect(JSON.parse(localStorage.getItem('hv-wallpaper') ?? 'null')).toEqual({
      type: 'image',
      value: '/wallpapers/hv-03.webp',
    });
  });

  it('applies a raw server value through the same normalizer', () => {
    wallpaperStore.applyRaw('{"type":"image","value":"/wallpapers/hv-05.webp"}');
    expect(get(wallpaperStore)).toEqual({ type: 'image', value: '/wallpapers/hv-05.webp' });

    wallpaperStore.applyRaw('https://evil.example/x.png');
    expect(get(wallpaperStore)).toEqual({ type: 'default' });
  });

  it('resets to the gradient and writes the empty serialization', () => {
    wallpaperStore.setWallpaper({ type: 'image', value: '/wallpapers/hv-04.webp' });
    wallpaperStore.reset();
    expect(get(wallpaperStore)).toEqual({ type: 'default' });
    expect(JSON.parse(localStorage.getItem('hv-wallpaper') ?? 'null')).toEqual({
      type: 'default',
    });
  });

  it('keeps the choice in memory when storage is unavailable', () => {
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('quota');
    });

    expect(() =>
      wallpaperStore.setWallpaper({ type: 'image', value: '/wallpapers/hv-06.webp' }),
    ).not.toThrow();
    expect(get(wallpaperStore)).toEqual({ type: 'image', value: '/wallpapers/hv-06.webp' });
  });
});
