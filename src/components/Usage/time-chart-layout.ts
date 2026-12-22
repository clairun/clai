import { ticks } from 'd3';
import { cellOf, type ChartSeries, type Measure, type Slot } from './analytics-model';

// Pixels. A gap has no size, so its cap and box have fixed heights that never reach the scale.
export const plot = { left: 48, right: 6, top: 28, height: 184, lane: 22, cap: 8, unknown: 26, axis: 22 };
const baseline = plot.top + plot.height;

export type Bar = {
  x: number;
  width: number;
  top: number;
  segments: { id: string; y: number; height: number }[];
  state: 'solid' | 'capped' | 'unknown' | 'empty';
  gaps?: string; // Observations without counts, for the lane under the axis.
};

export function layoutChart(slots: Slot[], series: ChartSeries[], measure: Measure, width: number) {
  const totals = slots.map(({ counts }) => counts && cellOf(counts, measure));
  const max = Math.max(0, ...totals.map((total) => Number(total?.value ?? 0)));
  const scale = (value: number) => (value / (max || 1)) * plot.height;
  const step = Math.max(0, width - plot.left - plot.right) / slots.length;
  const barWidth = Math.min(44, Math.max(1, step * 0.68));

  const bars = slots.map((slot, index): Bar => {
    const total = totals[index];
    let top = baseline;
    const segments = series.flatMap(({ id, cell }) => {
      const height = scale(Number(cell(slot)?.value ?? 0));
      top -= height;
      return height ? [{ id, y: top, height }] : [];
    });
    let state: Bar['state'] = 'empty';
    if (total?.value === null) state = 'unknown';
    else if (total && total.missing !== '0') state = 'capped';
    else if (segments.length) state = 'solid';
    const gaps = measure !== 'observations' && slot.counts?.missing !== '0' ? slot.counts?.missing : undefined;
    return { x: plot.left + index * step + (step - barWidth) / 2, width: barWidth, top, segments, state, gaps };
  });

  return {
    bars, step, baseline,
    ticks: ticks(0, max, 4).filter(Number.isInteger).map((value) => ({ value, y: baseline - scale(value) })),
    labelEvery: Math.max(1, Math.ceil(64 / (step || 1))),
  };
}
