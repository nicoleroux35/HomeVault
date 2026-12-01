import { describe, expect, it } from 'vitest';
import { axisMax } from './metricsChart';

describe('axisMax', () => {
  it('keeps the floor when every reading is missing or below it', () => {
    expect(axisMax([], 4)).toBe(4);
    expect(axisMax([null, undefined, 2.1, 0], 4)).toBe(4);
  });

  it('keeps the floor when the peak lands exactly on it', () => {
    expect(axisMax([null, 4, 4], 4)).toBe(4);
    expect(axisMax([100], 100)).toBe(100);
  });

  it('raises the axis above a load average the 4.0 floor would clip', () => {
    // A busy NAS reports load averages far above the old fixed 4.0 ceiling;
    // clipping them at the top of the chart drew a lying flat line.
    expect(axisMax([2.1, 50], 4)).toBe(55);
    expect(axisMax([143.34], 4)).toBe(158);
    expect(axisMax([4.5], 4)).toBe(5);
  });

  it('gives a network scale its slowest series and its fastest one', () => {
    // One scale for rx and tx together: 10 KB/s and 1 KB/s no longer look
    // equally tall just because each was normalised to its own maximum.
    expect(axisMax([10_000, 1_000], 1024)).toBe(11_000);
  });

  it('ignores non-finite values instead of poisoning the whole axis', () => {
    expect(axisMax([Number.NaN, Number.POSITIVE_INFINITY, 30], 4)).toBe(33);
  });
});
