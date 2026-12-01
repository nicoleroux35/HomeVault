/* =============================================================================
 * File          : utils.ts
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 28/09/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Tiny shared helpers for components: `cn` merges Tailwind class lists
 *   (conditional classes + conflict resolution), and the Without* / With-
 *   ElementRef types trim or extend component prop types where children
 *   would be re-declared.
 *
 * Dependencies:
 *   - clsx
 *   - tailwind-merge
 *
 * Usage:
 *   `import { cn } from '$lib/utils'` inside components.
 * =============================================================================
 */

import { type ClassValue, clsx } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

/**
 * The app's own text-size utilities (`--text-c-*` compact chrome and
 * `--text-t-*` role ladder, see `app.css`) are font sizes, but tailwind-merge
 * does not know them: it classifies any unknown `text-*` as a **text colour**.
 * `cn(primaryBtn, '…')` therefore dropped `primaryBtn`'s `text-white` in favour
 * of the later `text-c-base`, and every primary button built that way rendered
 * ink (`#1F2733`) on `--hv-primary` — 3.12:1, under WCAG AA's 4.5:1 (axe froze
 * it as pre-existing `color-contrast` debt on every screen). Registering the
 * scale as `font-size` keeps the colour and the size in separate groups.
 */
const FONT_SIZE_UTILITIES = [
  "c-xs", "c-sm", "c-base", "c-md", "c-lg", "c-xl", "c-2xl", "c-3xl",
  "c-label", "c-card-title", "c-stat",
  "t-body", "t-callout", "t-caption", "t-clock", "t-clock-sm", "t-clock-wizard",
  "t-display", "t-footnote", "t-gauge", "t-headline", "t-large-title", "t-metric",
  "t-subheadline", "t-title-1", "t-title-2", "t-title-3",
  "micro", "md",
] as const;

const twMerge = extendTailwindMerge({
  extend: {
    classGroups: {
      "font-size": [{ text: [...FONT_SIZE_UTILITIES] }],
    },
  },
});

export function cn(...inputs: ClassValue[]) {
	return twMerge(clsx(inputs));
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export type WithoutChild<T> = T extends { child?: any } ? Omit<T, "child"> : T;
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export type WithoutChildren<T> = T extends { children?: any } ? Omit<T, "children"> : T;
export type WithoutChildrenOrChild<T> = WithoutChildren<WithoutChild<T>>;
export type WithElementRef<T, U extends HTMLElement = HTMLElement> = T & {
	ref?: U | null;
};