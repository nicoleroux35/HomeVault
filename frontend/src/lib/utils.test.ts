import { describe, expect, it } from 'vitest';
import { cn } from '$lib/utils';

/**
 * `cn` is tailwind-merge + clsx. The app declares its own text sizes
 * (`--text-c-*`, `--text-t-*`) that tailwind-merge cannot know: unless they
 * are registered as font sizes it treats them as text **colours** and drops the
 * earlier one, which silently removed `text-white` from every
 * `cn(primaryBtn, …)` call (3.12:1 ink-on-blue primary buttons, an axe
 * `color-contrast` failure on every screen).
 */
describe('cn — the app text scale is a font size, not a colour', () => {
  const primary =
    'bg-[var(--hv-primary)] text-white text-c-base font-semibold';

  it('keeps text-white when a compact size is merged after it', () => {
    const out = cn(primary, 'w-full justify-center');
    expect(out).toContain('text-white');
    expect(out).toContain('text-c-base');
  });

  it('keeps text-white when a role size is merged after it', () => {
    const out = cn('text-white text-t-body', 'h-11 px-4');
    expect(out).toContain('text-white');
    expect(out).toContain('text-t-body');
  });

  it('still lets a later colour win over an earlier one', () => {
    expect(cn('text-white', 'text-[var(--hv-error)]')).not.toContain('text-white');
  });

  it('still lets a later size win over an earlier one', () => {
    const out = cn('text-c-base', 'text-c-sm');
    expect(out).not.toContain('text-c-base');
    expect(out).toContain('text-c-sm');
  });
});
