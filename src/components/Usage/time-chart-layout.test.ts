import { describe, expect, it } from 'vitest';
import type { UsageCounts } from '../../assistant/usage';
import { chartSeries, fillSlots, type Measure, type Slot, type Split } from './analytics-model';
import { fixtures } from './fixtures';
import { layoutChart, plot } from './time-chart-layout';

function layout(name: keyof typeof fixtures, measure: Measure = 'total', split: Split = 'none', drop?: number) {
  const { query, report } = fixtures[name];
  if (!report.series) throw new Error('fixture without a series');
  const slots = fillSlots(report.series, query, query.toMs).filter((_, index) => index !== drop);
  return layoutChart(slots, chartSeries(report.series, measure, split), measure, 600);
}
const heights = ({ bars }: ReturnType<typeof layout>) =>
  bars.map(({ segments }) => segments.reduce((sum, { height }) => sum + height, 0));

function single(total: string) {
  const counts: UsageCounts = { input: total, output: '0', total, counted: '1', missing: '0' };
  const slot: Slot = { counts, title: '', label: '', future: false, fromMs: 0, toMs: 1 };
  return layoutChart([slot], [{ id: 'total', label: '', cell: () => ({ value: total, missing: '0' }) }], 'total', 600);
}

describe('layoutChart', () => {
  it('gives reported, capped, unknown and empty days their own state', () => {
    const { bars } = layout('daily');
    expect(bars.map(({ state }) => state)).toEqual(['capped', 'empty', 'unknown', 'solid']);
    expect(bars.map(({ gaps }) => gaps)).toEqual(['1', undefined, '2', undefined]);
  });

  it('never lets a gap change the height of a bar', () => {
    const [friday, , sunday, monday] = heights(layout('daily'));
    expect(monday).toBeCloseTo(plot.height);
    expect(friday).toBeCloseTo((215 / 240) * plot.height);
    expect(sunday).toBe(0);
    // Without the day that holds only gaps, the others are as tall as before.
    const [fridayAlone, , mondayAlone] = heights(layout('daily', 'total', 'none', 2));
    expect([fridayAlone, mondayAlone]).toEqual([friday, monday]);
  });

  it.each([['daily', 'tokenType', 215 / 240], ['otherWithGaps', 'none', 1]] as const)(
    'stacks the segments of %s up to the whole bar', (name, split, share) => {
      const chart = layout(name, 'total', split);
      expect(chart.bars[0]?.segments.length).toBeGreaterThan(1);
      expect(heights(chart)[0]).toBeCloseTo(share * plot.height);
      expect(chart.bars[0]?.top).toBeCloseTo(plot.top + (1 - share) * plot.height);
    });

  it('draws observations without counts to scale', () => {
    const { bars } = layout('daily', 'observations');
    expect(bars.map(({ state }) => state)).toEqual(['solid', 'empty', 'solid', 'solid']);
    expect(bars[2]?.segments).toEqual([expect.objectContaining({ id: 'missing' })]);
  });

  it('caps a measured zero with a gap, and leaves a plain measured zero empty', () => {
    expect(layout('taskWithSubtasks').bars.map(({ state }) => state)).toEqual(['unknown', 'empty', 'empty', 'empty']);
    const counts: UsageCounts = { input: '0', output: '0', total: '0', counted: '1', missing: '1' };
    const slot: Slot = { counts, title: '', label: '', future: false, fromMs: 0, toMs: 1 };
    expect(layoutChart([slot], [], 'total', 600).bars[0]?.state).toBe('capped');
  });

  it.each([
    ['0', [0]],
    ['1', [0, 1]],
    ['999', [0, 200, 400, 600, 800]],
    ['1000', [0, 200, 400, 600, 800, 1000]],
    ['9007199254740993', [0, 2e15, 4e15, 6e15, 8e15]],
  ])('places whole ticks inside the plot for a maximum of %s', (total, values) => {
    const { ticks } = single(total);
    expect(ticks.map(({ value }) => value)).toEqual(values);
    for (const { y } of ticks) {
      expect(y).toBeGreaterThanOrEqual(plot.top - 0.001);
      expect(y).toBeLessThanOrEqual(plot.top + plot.height);
    }
  });
});
