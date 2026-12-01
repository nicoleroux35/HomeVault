/**
 * avatars — the shared deterministic palette pick.
 *
 * Users and Groups must paint the same account the same colour; the only
 * contract is "same name → same stop, always in the documented palette".
 */
import { describe, expect, it } from 'vitest';

import { AVATAR_COLORS, avatarColorFor } from '$lib/utils/avatars';

describe('avatarColorFor', () => {
  it('is deterministic across calls', () => {
    for (const name of ['alice', 'Bob', 'éàü', 'user-42', '']) {
      expect(avatarColorFor(name)).toBe(avatarColorFor(name));
    }
  });

  it('always returns one of the documented stops', () => {
    for (let i = 0; i < 200; i++) {
      expect(AVATAR_COLORS).toContain(avatarColorFor(`user-${i}`));
    }
  });

  it('spreads a realistic set of names over the palette', () => {
    const names = ['alice', 'bob', 'carol', 'dave', 'erin', 'frank', 'grace', 'heidi'];
    const used = new Set(names.map(avatarColorFor));
    expect(used.size).toBeGreaterThan(1);
  });

  it('handles unicode and the empty name without throwing', () => {
    expect(() => avatarColorFor('')).not.toThrow();
    expect(() => avatarColorFor('日本')).not.toThrow();
    expect(AVATAR_COLORS).toContain(avatarColorFor('日本'));
  });
});
