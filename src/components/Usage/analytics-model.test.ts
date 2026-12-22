import { describe, expect, it } from 'vitest';
import type { UsageCounts } from '../../assistant/usage';
import {
  addCounts, analyticsReducer, assignColors, bucketSize, chartSeries, compactCount, compareCounts, fillSlots, initialState,
  noSelection, offeredBuckets, toggle, type AnalyticsState, type Measure, type Split,
} from './analytics-model';
import { fixtures } from './fixtures';

const DAY = 86400000;
const now = Date.UTC(2026, 11, 22, 18, 40);
const days = (count: number, fromMs = Date.UTC(2026, 11, 21)) => ({ fromMs, toMs: fromMs + count * DAY });

function chart(name: keyof typeof fixtures, measure: Measure = 'total', split: Split = 'none') {
  const { query, report } = fixtures[name];
  if (!report.series) throw new Error('fixture without a series');
  return { slots: fillSlots(report.series, query, now), series: chartSeries(report.series, measure, split) };
}

describe('view state', () => {
  const read = (state: AnalyticsState, change: Partial<AnalyticsState> = {}, at = now) =>
    analyticsReducer(state, { type: 'read', change, now: at });
  const split = (state: AnalyticsState, value: Split) => analyticsReducer(state, { type: 'split', split: value, now });

  it('keeps the query object when only the presentation changes, and replaces it for a refresh', () => {
    const state = initialState('A', now);
    expect(state.query).toEqual(expect.objectContaining({
      workspaceIds: ['A'], view: 'analytics', fromMs: Date.UTC(2026, 11, 16), toMs: Date.UTC(2026, 11, 23),
      series: { bucket: 'day', splitBy: 'model' },
    }));
    const shown = analyticsReducer(state, { type: 'show', change: { measure: 'input', breakdown: 'task' }, now: now + DAY });
    expect(shown).toEqual({ ...state, measure: 'input', breakdown: 'task' });
    expect(shown.query).toBe(state.query);
    const plain = split(state, 'none');
    expect(plain.query).not.toBe(state.query);
    expect(split(plain, 'tokenType').query).toBe(plain.query);
    const refreshed = read(state);
    expect(refreshed.query).not.toBe(state.query);
    expect(refreshed.query).toEqual(state.query);
  });

  it('moves a preset range to the current day but leaves a custom range alone', () => {
    const state = initialState('A', now);
    expect(read(state, {}, now + DAY).toMs).toBe(state.toMs + DAY);
    expect(read(state, { days: 0 }, now + DAY).toMs).toBe(state.toMs);
  });

  it('builds the filters of the subtask example, and combines tasks with chat outside tasks', () => {
    const { query } = fixtures.taskWithSubtasks;
    const parent = { key: ['A', 'P'], label: 'Parent' };
    const model = { key: ['anthropic', 'reported', 'haiku'], label: 'haiku' };
    const state = {
      ...initialState('A', now), days: 0, fromMs: query.fromMs, toMs: query.toMs, split: 'task' as const,
      descendants: true, selected: { ...noSelection, task: [parent], model: [model] },
    };
    expect(JSON.parse(JSON.stringify(read(state).query))).toEqual(query);
    const both = toggle(state.selected, 'task', { key: ['A'], label: 'Workspace chat (no task)' });
    expect(read(state, { selected: both }).query.tasks).toEqual({ ids: ['P'], standalone: true, descendants: true });
    expect(toggle(both, 'task', { ...parent, label: 'Renamed' }).task.map(({ key }) => key)).toEqual([['A']]);
  });
});

describe('limit of a filter', () => {
  const option = (index: number) => ({ key: ['A', `t${index}`], label: `Task ${index}` });
  const full = { ...noSelection, task: Array.from({ length: 100 }, (_, index) => option(index)) };
  const state = { ...initialState('A', now), selected: full };
  const flip = (from: AnalyticsState, key: string[]) =>
    analyticsReducer(from, { type: 'toggle', facet: 'task', option: { key, label: '' }, now });

  it('ignores the 101st task without a read, but takes chat outside tasks', () => {
    expect(flip(state, ['A', 't100'])).toBe(state);
    const both = flip(state, ['A']);
    expect(both.query.tasks).toMatchObject({ standalone: true, ids: full.task.map(({ key }) => key[1]) });
    expect(flip(both, ['A', 't100'])).toBe(both);
    expect(flip(both, ['A']).query.tasks?.standalone).toBe(false);
  });

  it('takes another value after one is removed', () => {
    const { query } = flip(flip(state, ['A', 't0']), ['A', 't100']);
    expect(query.tasks?.ids).toHaveLength(100);
    expect(query.tasks?.ids.at(-1)).toBe('t100');
  });
});

describe('time', () => {
  it.each([[1, 'hour'], [2, 'hour'], [3, 'day'], [62, 'day'], [63, 'week'], [400, 'week'], [3000, undefined]])(
    'chooses bars for %i days', (count, bucket) => {
      expect(bucketSize(days(count), 'auto')).toBe(bucket);
    });

  it('offers only sizes that fit in 400 bars, counting a week the range starts inside', () => {
    expect(offeredBuckets(days(3))).toEqual({ hour: true, day: true, week: true });
    expect(offeredBuckets(days(4)).hour).toBe(false);
    expect(offeredBuckets(days(400)).day).toBe(true);
    expect(offeredBuckets(days(401)).day).toBe(false);
    expect(offeredBuckets(days(2800)).week).toBe(true);
    expect(offeredBuckets(days(2800, Date.UTC(2026, 11, 22))).week).toBe(false);
    expect(bucketSize(days(30), 'hour')).toBe('day');
    expect(bucketSize(days(30), 'week')).toBe('week');
  });

  it('counts every bar the range touches, as the backend does', () => {
    const noon = Date.UTC(2026, 11, 21, 12);
    expect(offeredBuckets(days(399, noon)).day).toBe(true);
    expect(offeredBuckets(days(400, noon)).day).toBe(false);
    expect(bucketSize(days(400, noon), 'day')).toBe('week');
    const friday = Date.UTC(2026, 11, 18);
    expect(offeredBuckets(days(399 * 7, friday)).week).toBe(true);
    expect(offeredBuckets(days(400 * 7, friday)).week).toBe(false);
    expect(bucketSize(days(400 * 7, friday), 'auto')).toBeUndefined();
  });

  it('fills days without usage and starts weeks on Monday', () => {
    const { slots } = chart('daily');
    expect(slots.map(({ title, counts }) => [title, counts?.total])).toEqual([
      ['Fri, Dec 18, 2026', '215'], ['Sat, Dec 19, 2026', undefined], ['Sun, Dec 20, 2026', null], ['Mon, Dec 21, 2026', '240'],
    ]);
    const weeks = fillSlots({ bucket: 'week', keys: [], otherValues: 0, buckets: [] }, fixtures.daily.query, now);
    expect(weeks.map(({ title }) => title)).toEqual(['Week of Dec 14, 2026 (part of week)', 'Week of Dec 21, 2026 (part of week)']);
    expect(weeks[0]?.fromMs).toBe(fixtures.daily.query.fromMs);
  });

  it('tells the current hour and the hours to come apart from empty ones', () => {
    const today = { fromMs: Date.UTC(2026, 11, 22), toMs: Date.UTC(2026, 11, 23) };
    const hours = fillSlots({ bucket: 'hour', keys: [], otherValues: 0, buckets: [] }, today, now);
    expect(hours).toHaveLength(24);
    expect(hours[18]?.title).toBe('Tue, Dec 22, 2026, 18:00 (so far)');
    expect(hours.findIndex(({ future }) => future)).toBe(19);
  });
});

describe('counts', () => {
  it('rounds lower bounds down and exact counts to the nearest', () => {
    expect(compactCount('1260000', true)).toBe('1.2M+');
    expect(compactCount('1260000')).toBe('1.3M');
    expect(compactCount('999999', true)).toBe('999.9K+');
    expect(compactCount('351', true)).toBe('351+');
  });

  it('adds values without losing gaps, reporters or unknown totals', () => {
    const { values } = fixtures.daily.report.facets.model;
    expect(addCounts(values.map(({ counts }) => counts))).toEqual(fixtures.daily.report.counts);
    const unknown = values.filter(({ counts }) => counts.total === null).map(({ counts }) => counts);
    expect(addCounts(unknown)).toMatchObject({ input: null, total: null, missing: '1' });
  });

  it('sorts beyond the safe integer range and keeps unknown last in both directions', () => {
    const counts = (total: string | null): UsageCounts => ({ input: total, output: '0', total, counted: '1', missing: '0' });
    const list = [counts(null), counts('9007199254740993'), counts('9007199254740992')];
    const sorted = (descending: boolean) => [...list].sort((a, b) => compareCounts(a, b, 'total', descending)).map(({ total }) => total);
    expect(sorted(true)).toEqual(['9007199254740993', '9007199254740992', null]);
    expect(sorted(false)).toEqual(['9007199254740992', '9007199254740993', null]);
  });
});

describe('series', () => {
  it('derives token types that add up, with the reporters of each detail', () => {
    const { slots, series } = chart('daily', 'total', 'tokenType');
    const [friday] = slots;
    if (!friday) throw new Error('missing slot');
    expect(series.map(({ label, cell }) => [label, cell(friday)?.value, cell(friday)?.reported])).toEqual([
      ['Cached input', '40', '2 of 3'], ['Cache-written input', null, undefined], ['Other input', '140', undefined],
      ['Reasoning output', '5', '1 of 3'], ['Other output', '30', undefined],
    ]);
  });

  it('keeps the gap of the values folded into Other', () => {
    const { slots, series } = chart('otherWithGaps');
    const other = series.at(-1);
    expect(series).toHaveLength(7);
    expect(other?.label).toBe('Other (3)');
    expect(slots[0] && other?.cell(slots[0])).toMatchObject({ value: '21', missing: '1' });
  });

  it('keeps the colour of a series that stays while others come and go', () => {
    const first = assignColors(['a', 'b', 'c'], {}, 7);
    const second = assignColors(['d', 'c'], first, 7);
    expect(second.c).toBe(first.c);
    expect(second.d).not.toBe(second.c);
  });
});
