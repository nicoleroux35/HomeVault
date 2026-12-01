/**
 * autoRevalidate — the "no manual refresh" contract used by every data screen.
 *
 * The visibility + focus pair fires together when a user comes back; the
 * cooldown must collapse it into one load, while a hidden tab must never poll.
 * These are timing invariants, so they are pinned with fake timers instead of
 * waiting for a real browser.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { onAppVisible } from '$lib/utils/autoRevalidate';

let hidden = false;

function setHidden(value: boolean) {
  hidden = value;
  Object.defineProperty(document, 'hidden', {
    configurable: true,
    get: () => hidden,
  });
}

describe('onAppVisible', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    setHidden(false);
  });

  afterEach(() => {
    vi.useRealTimers();
    setHidden(false);
  });

  it('runs the loader on focus', () => {
    const load = vi.fn();
    const stop = onAppVisible(load);

    window.dispatchEvent(new Event('focus'));

    expect(load).toHaveBeenCalledOnce();
    stop();
  });

  it('never runs while the document is hidden', () => {
    const load = vi.fn();
    const stop = onAppVisible(load, { pollMs: 1_000 });
    setHidden(true);

    window.dispatchEvent(new Event('focus'));
    document.dispatchEvent(new Event('visibilitychange'));
    vi.advanceTimersByTime(5_000);

    expect(load).not.toHaveBeenCalled();
    stop();
  });

  it('coalesces the visibility + focus pair inside the cooldown', () => {
    const load = vi.fn();
    const stop = onAppVisible(load, { cooldownMs: 1_500 });

    document.dispatchEvent(new Event('visibilitychange'));
    window.dispatchEvent(new Event('focus'));
    expect(load).toHaveBeenCalledOnce();

    vi.advanceTimersByTime(1_499);
    window.dispatchEvent(new Event('focus'));
    expect(load).toHaveBeenCalledOnce();

    vi.advanceTimersByTime(1);
    window.dispatchEvent(new Event('focus'));
    expect(load).toHaveBeenCalledTimes(2);

    stop();
  });

  it('polls on the slow interval only while visible, and stops on cleanup', () => {
    const load = vi.fn();
    const stop = onAppVisible(load, { pollMs: 1_000 });

    vi.advanceTimersByTime(3_000);
    expect(load).toHaveBeenCalledTimes(3);

    setHidden(true);
    vi.advanceTimersByTime(3_000);
    expect(load).toHaveBeenCalledTimes(3);

    stop();
    setHidden(false);
    vi.advanceTimersByTime(3_000);
    expect(load).toHaveBeenCalledTimes(3);
  });

  it('removes both listeners on cleanup', () => {
    const load = vi.fn();
    const stop = onAppVisible(load);
    stop();

    window.dispatchEvent(new Event('focus'));
    document.dispatchEvent(new Event('visibilitychange'));
    vi.advanceTimersByTime(5_000);

    expect(load).not.toHaveBeenCalled();
  });
});
