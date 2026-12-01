/* =============================================================================
 * File          : metricsChart.ts
 * Author        : Nicolas Le Roux
 * Created       : 28/11/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Axis helpers for the Metrics app's hand-rolled SVG charts. A chart's
 *   ceiling is a floor unless the data really goes above it, so a host whose
 *   load average is 50 is not drawn as a flat line clipped at 4, and two
 *   network series that share one chart share one scale (independent maxima
 *   made 10 KB/s look as tall as 1 MB/s).
 *
 * Dependencies:
 *   - none
 *
 * Usage:
 *   `axisMax(values, floor)` from routes/Metrics.svelte; pure and unit-tested.
 * =============================================================================
 */

/**
 * Upper bound of a chart axis.
 *
 * `floor` is the minimum useful ceiling (4 for load, 100 for a percentage or
 * temperature, 1 KiB/s for a network scale). Values above it raise the axis to
 * the next integer with 10 % headroom, so the peak never sits on the top edge.
 * Non-finite entries (a gap is `null`) and values at or below the floor keep
 * the floor: a chart of idle samples must not collapse its scale.
 */
export function axisMax(values: Array<number | null | undefined>, floor: number): number {
  let peak = floor;
  for (const value of values) {
    if (typeof value === 'number' && Number.isFinite(value) && value > peak) {
      peak = value;
    }
  }
  return peak > floor ? Math.ceil((peak * 11) / 10) : floor;
}
