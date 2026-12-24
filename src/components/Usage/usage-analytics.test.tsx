import { useState, type ComponentProps } from 'react';
import { act, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import type { UsageFacet } from '../../assistant/usage';
import { fixtures } from './fixtures';
import { TimeChart } from './time-chart';
import { UsageBreakdown } from './usage-breakdown';
import { UsageHeadline } from './usage-headline';

type ChartProps = ComponentProps<typeof TimeChart>;
function chart(name: keyof typeof fixtures, change: Partial<ChartProps> = {}) {
  const { query, report } = fixtures[name];
  const props: ChartProps = {
    report, range: query, measure: 'total', split: query.series?.splitBy ?? 'none', bucket: 'auto',
    onSplitChange: vi.fn(), onBucketChange: vi.fn(), onPick: vi.fn(), onZoom: vi.fn(), ...change,
  };
  return { ...render(<TimeChart {...props} />), props };
}
const plot = (name = /^Total tokens per day/) => within(screen.getByRole('group', { name }));
const twoDays = { fromMs: Date.UTC(2026, 11, 17), toMs: Date.UTC(2026, 11, 19) };
const rowTexts = () => screen.getAllByRole('row').slice(1).map(({ textContent }) => textContent);

describe('TimeChart', () => {
  it('shows a full, a capped, an unknown and an empty day, and says the same in the table', async () => {
    const user = userEvent.setup();
    const { container } = chart('daily');
    const states = [...container.querySelectorAll('[data-state]')].map((slot) => slot.getAttribute('data-state'));
    expect(states).toEqual(['capped', 'empty', 'unknown', 'solid']);
    expect(plot().getByRole('button', { name: 'Fri, Dec 18, 2026: 215 or more, 1 not reported' })).toHaveTextContent('+');
    expect(plot().getByRole('img', { name: 'Sat, Dec 19, 2026: Nothing recorded' })).toHaveTextContent('');
    expect(plot().getByRole('button', { name: /^Sun, Dec 20, 2026: Total unknown, .*1 partial \(input 12 from 1\)/ }))
      .toHaveTextContent('?');
    expect(plot().getByRole('button', { name: 'Mon, Dec 21, 2026: 240' })).toHaveTextContent('');
    await user.click(screen.getByRole('button', { name: 'Show as table' }));
    const [friday, saturday, sunday, monday] = rowTexts();
    expect(friday).toMatch(/^Fri, Dec 18, 2026215\+215 or more1 not reported$/);
    expect(saturday).toBe('Sat, Dec 19, 2026Nothing recorded');
    expect(sunday).toMatch(/^Sun, Dec 20, 2026—Not reported.*1 unsupported/);
    expect(monday).toBe('Mon, Dec 21, 2026240—');
  });

  it('names the input that is neither cached nor written, with the reporters of each detail', async () => {
    const user = userEvent.setup();
    chart('daily', { split: 'tokenType' });
    expect(plot().getByRole('button', { name: /^Fri.*Cached input 40 or more \(2 of 3\).*Other input 140 or more/ })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Show as table' }));
    expect(screen.getByRole('columnheader', { name: 'Other input' })).toBeInTheDocument();
    const friday = within(screen.getByRole('row', { name: /^Fri/ }));
    expect(friday.getByText('140+')).toBeInTheDocument();
    expect(friday.getByText('2 of 3')).toBeInTheDocument();
  });

  it('is one tab stop, reads bars with the arrow keys and zooms with Enter', async () => {
    const user = userEvent.setup();
    const { props } = chart('daily');
    expect(plot().getAllByRole('button').filter((bar) => bar.getAttribute('tabindex') === '0')).toHaveLength(1);
    act(() => plot().getByRole('button', { name: /^Fri/ }).focus());
    await user.keyboard('{ArrowRight}');
    expect(plot().getByRole('img', { name: /^Sat/ })).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(props.onZoom).not.toHaveBeenCalled();
    await user.keyboard('{End}{ArrowRight}');
    expect(plot().getByRole('button', { name: /^Mon/ })).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(props.onZoom).toHaveBeenCalledExactlyOnceWith({ fromMs: Date.UTC(2026, 11, 21), toMs: Date.UTC(2026, 11, 22) });
    await user.keyboard('{Home}');
    expect(plot().getByRole('button', { name: /^Fri/ })).toHaveFocus();
  });

  it('filters by a split segment, and zooms from Other', async () => {
    const user = userEvent.setup();
    const { container, props } = chart('otherWithGaps', { range: twoDays });
    expect(plot().getByRole('button', { name: /^Fri.*351 or more.*Other \(3\) 21 or more/ })).toBeInTheDocument();
    const segments = [...container.querySelectorAll('rect[data-series]')];
    expect(segments).toHaveLength(7);
    await user.click(segments[0] as Element);
    expect(props.onPick).toHaveBeenCalledExactlyOnceWith({ key: ['anthropic', 'reported', 'm1'], label: 'm1' });
    expect(props.onZoom).not.toHaveBeenCalled();
    await user.click(segments[6] as Element);
    expect(props.onPick).toHaveBeenCalledTimes(1);
    expect(props.onZoom).toHaveBeenCalledTimes(1);
  });

  it('offers no zoom into a bar that is the whole range', async () => {
    const user = userEvent.setup();
    const { props } = chart('otherWithGaps');
    const bar = plot().getByRole('img', { name: /^Fri/ });
    act(() => bar.focus());
    await user.keyboard('{Enter}');
    await user.click(bar);
    expect(props.onZoom).not.toHaveBeenCalled();
  });

  it('keeps the tooltip after a click that starts nothing', async () => {
    const user = userEvent.setup();
    const { container, props } = chart('otherWithGaps');
    const tip = () => container.querySelector('[class*="tip_"]');
    const segments = container.querySelectorAll('rect[data-series]');
    // Above the segments, and on Other.
    for (const target of [container.querySelector('[class*="column_"]'), segments[6]]) {
      await user.click(target as Element);
      expect(tip()).toHaveTextContent(/^Fri, Dec 18, 2026/);
    }
    expect(props.onPick).not.toHaveBeenCalled();
    await user.click(segments[0] as Element);
    expect(props.onPick).toHaveBeenCalledOnce();
    expect(tip()).toBeNull();
  });

  it('shows lower bounds and gaps in the tooltip', async () => {
    const user = userEvent.setup();
    const { container } = chart('otherWithGaps');
    const tip = () => container.querySelector('[class*="tip_"]');
    await user.hover(plot().getByRole('img', { name: /^Fri/ }));
    expect(tip()).toHaveTextContent(/^Fri, Dec 18, 2026Total tokens 351\+/);
    expect(tip()).toHaveTextContent(/Other \(3\)21\+/);
    expect(tip()).toHaveTextContent(/Without counts: 1 interrupted$/);
  });

  it.each([
    ['absent', 'interrupted', '1 not reported', '1 interrupted'],
    ['interrupted', 'absent', '1 interrupted', '1 not reported'],
  ])('gives each part its own gaps when they are %s and %s', async (first, second, opus, haiku) => {
    const user = userEvent.setup();
    const { report } = fixtures.otherWithGaps;
    const counts = (total: string, ...kinds: string[]) => ({
      input: total, output: '0', total, counted: '1', missing: String(kinds.length),
      gaps: Object.fromEntries(kinds.map((kind) => [kind, '1'])),
    });
    const keys = ['opus', 'haiku'].map((label) => ({ key: ['anthropic', 'reported', label], label }));
    const parts = [counts('20', first), counts('30', second)].map((part, index) => ({ key: keys[index]?.key ?? null, counts: part }));
    const { container } = chart('otherWithGaps', { report: { ...report, series: {
      bucket: 'day', splitBy: 'model', keys, otherValues: 0,
      buckets: [{ startMs: Date.UTC(2026, 11, 18), counts: counts('50', 'absent', 'interrupted'), parts }],
    } } });
    const all = '1 not reported · 1 interrupted';
    const bar = plot().getByRole('img', { name:
      `Fri, Dec 18, 2026: 50 or more, opus 20 or more (${opus}), haiku 30 or more (${haiku}), ${all}` });
    await user.hover(bar);
    const [opusTip, haikuTip] = container.querySelectorAll('[class*="tip_"] dd');
    expect(opusTip).toHaveTextContent(`20+20 or more${opus}`);
    expect(haikuTip).toHaveTextContent(`30+30 or more${haiku}`);
    await user.click(screen.getByRole('button', { name: 'Show as table' }));
    expect(screen.getAllByRole('cell').map(({ textContent }) => textContent)).toEqual([
      `20+20 or more${opus}`, `30+30 or more${haiku}`, '50+50 or more', all,
    ]);
  });

  it('tells empty hours from hours to come, and does not zoom into an hour', async () => {
    const user = userEvent.setup();
    const start = Date.UTC(2026, 11, 21);
    const { report } = fixtures.daily;
    const [recorded] = report.series?.buckets ?? [];
    if (!recorded) throw new Error('fixture without a bucket');
    const { container, props } = chart('daily', {
      range: { fromMs: start, toMs: start + 86400000 },
      report: {
        ...report, sources: [{ id: 'A', status: 'ok', readMs: start + 2.5 * 3600000 }],
        series: { bucket: 'hour', keys: [], otherValues: 0, buckets: [{ ...recorded, startMs: start }] },
      },
    });
    const hours = plot(/^Total tokens per hour/);
    expect(hours.getByRole('img', { name: 'Mon, Dec 21, 2026, 01:00: Nothing recorded' })).toBeInTheDocument();
    expect(hours.getByRole('img', { name: 'Mon, Dec 21, 2026, 03:00: Not yet' })).toBeInTheDocument();
    await user.hover(hours.getByRole('img', { name: /01:00/ }));
    expect(container.querySelector('[class*="tip_"]')).toHaveTextContent('Nothing recorded. This is not a measured zero.');
    await user.click(hours.getByRole('img', { name: /00:00/ }));
    expect(props.onZoom).not.toHaveBeenCalled();
  });

  it('dims the other series when one is highlighted, without removing any', async () => {
    const user = userEvent.setup();
    const { container } = chart('otherWithGaps');
    await user.click(screen.getByRole('button', { name: 'm2' }));
    const opacity = [...container.querySelectorAll('rect[data-series]')].map((segment) => segment.getAttribute('opacity'));
    expect(opacity).toEqual(['0.2', '1', '0.2', '0.2', '0.2', '0.2', '0.2']);
  });

  it('offers the bar sizes that fit and explains a range that cannot be charted', () => {
    const { rerender, props } = chart('daily');
    expect(screen.getByRole('button', { name: 'Hour' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Week' })).toBeEnabled();
    rerender(<TimeChart {...props} report={{ ...props.report, series: undefined }} />);
    expect(screen.getByText('Range too long to chart. Choose about 7 and a half years or less.')).toBeInTheDocument();
  });
});

describe('UsageHeadline', () => {
  it('marks every token total with gaps as a lower bound, but not the number of observations', async () => {
    const user = userEvent.setup();
    const onMeasureChange = vi.fn();
    render(<UsageHeadline counts={fixtures.daily.report.counts} measure="total" onMeasureChange={onMeasureChange} />);
    const tile = (name: RegExp) => screen.getByRole('button', { name });
    expect(tile(/^Total tokens/)).toHaveTextContent('455+');
    expect(tile(/^Total tokens/)).toHaveAttribute('aria-pressed', 'true');
    expect(tile(/^Input/)).toHaveTextContent('380+');
    expect(tile(/^Output/)).toHaveTextContent('75+');
    expect(tile(/^Cached/)).toHaveTextContent('2 of 5');
    expect(tile(/^Observations/)).toHaveTextContent(/^Observations83 without counts$/);
    await user.click(tile(/^Input/));
    expect(onMeasureChange).toHaveBeenCalledExactlyOnceWith('input');
  });

  it('gives the exact number behind each short one, as a title and in the name', () => {
    // The separator depends on the locale.
    const counts = { ...fixtures.daily.report.counts, total: '1262345', output: null, cacheRead: { value: '1262345', reporters: '2' } };
    const { rerender } = render(<UsageHeadline counts={counts} measure="total" onMeasureChange={vi.fn()} />);
    const tile = (name: RegExp) => screen.getByRole('button', { name });
    expect(tile(/^Total tokens.*1.262.345 or more/)).toHaveTextContent('1.2M+');
    expect(within(tile(/^Total/)).getByTitle(/^1.262.345\+$/)).toBeInTheDocument();
    expect(within(tile(/^Cached.*1.262.345 or more.*2 of 5/)).getByTitle(/^1.262.345\+$/)).toBeInTheDocument();
    expect(tile(/^Output.*Not reported/).querySelector('[title]')).toBeNull();
    rerender(<UsageHeadline counts={{ ...counts, missing: '0' }} measure="total" onMeasureChange={vi.fn()} />);
    expect(within(tile(/^Total tokens.*1.262.345(?! or more)/)).getByTitle(/^1.262.345$/)).toHaveTextContent('1.3M');
  });
});

describe('UsageBreakdown', () => {
  function breakdown(name: keyof typeof fixtures, change: Partial<ComponentProps<typeof UsageBreakdown>> = {}) {
    const onToggle = vi.fn();
    function Harness() {
      const [facet, setFacet] = useState<UsageFacet>('model');
      return <UsageBreakdown facet={facet} values={fixtures[name].report.facets[facet]} selected={[]} measure="total"
        caption="Alpha" onFacetChange={setFacet} onToggle={onToggle} {...change} />;
    }
    return { ...render(<Harness />), onToggle };
  }
  const bars = () => screen.getAllByTitle(/^Filter by/).map((bar) => bar.getAttribute('aria-label'));

  it('reports the key of the bar that was clicked, and leaves out values without matches', async () => {
    const user = userEvent.setup();
    const { onToggle } = breakdown('providerByModel');
    expect(bars()).toEqual(['haiku, 240 or more tokens', 'Unknown model, not reported, 1 gap']);
    await user.click(screen.getByRole('button', { name: /^haiku/ }));
    expect(onToggle).toHaveBeenCalledExactlyOnceWith({ key: ['anthropic', 'reported', 'haiku'], label: 'haiku' });
    await user.click(screen.getByRole('button', { name: 'Provider' }));
    expect(bars()).toEqual(['c2 (CLI), 240 or more tokens']);
  });

  it('says how many observations report a detail, also when others have no counts', () => {
    const { unmount } = breakdown('daily', { measure: 'cacheRead' });
    expect(screen.getByRole('button', { name: 'opus, 40 tokens, reported by 2 of 3' })).toHaveTextContent(/402 of 3$/);
    unmount();
    breakdown('daily', { measure: 'reasoning' });
    expect(screen.getByRole('button', { name: 'haiku, 10 or more tokens, reported by 1 of 2' }))
      .toHaveTextContent(/10\+.*1 of 22 gaps$/);
  });

  it('marks a ticked value and one that is only covered by its parent', () => {
    breakdown('taskWithSubtasks', {
      values: fixtures.taskWithSubtasks.report.facets.task, selected: [{ key: ['A', 'P'], label: 'Parent' }],
    });
    expect(screen.getByRole('button', { name: 'Parent, 0 tokens' })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByRole('button', { name: 'Parent › Child, not reported, 1 gap' })).toHaveAttribute('aria-pressed', 'false');
  });

  it('folds everything after the first seven into Other, including the values that are not listed', () => {
    const { container, unmount } = breakdown('otherWithGaps');
    expect(bars()).toHaveLength(7);
    expect(container.querySelector('[data-other]')).toHaveTextContent(/^Other \(2\)1\+1 or more1 gap$/);
    unmount();
    const { model } = fixtures.otherWithGaps.report.facets;
    const rest = { input: '5', output: '0', total: '5', counted: '1', missing: '0' };
    const cut = breakdown('otherWithGaps', { values: { ...model, more: 740, rest, restValues: 12 } });
    expect(cut.container.querySelector('[data-other]')).toHaveTextContent(/^Other \(14\)6\+/);
    expect(rowTexts().at(-1)).toMatch(/^Other \(12\)5/);
  });

  it('has no Other when no unlisted value has observations', () => {
    const { model } = fixtures.daily.report.facets;
    const { container } = breakdown('daily', { values: { ...model, more: 100 } });
    expect(bars()).toHaveLength(3);
    expect(container).not.toHaveTextContent('Other');
    expect(rowTexts()).toHaveLength(3);
  });

  it('sorts the table by any column and keeps unknown totals last', async () => {
    const user = userEvent.setup();
    breakdown('daily');
    const names = () => screen.getAllByRole('rowheader').map(({ textContent }) => textContent);
    const table = within(screen.getByRole('table'));
    expect(names()).toEqual(['haiku', 'opus', 'Unknown model']);
    expect(table.getByRole('row', { name: /^haiku/ })).toHaveTextContent('200+');
    await user.click(table.getByRole('button', { name: /^Total/ }));
    expect(names()).toEqual(['opus', 'haiku', 'Unknown model']);
    expect(table.getByRole('columnheader', { name: /^Total/ })).toHaveAttribute('aria-sort', 'ascending');
    await user.click(table.getByRole('button', { name: 'Model' }));
    expect(names()).toEqual(['haiku', 'opus', 'Unknown model']);
    await user.click(table.getByRole('button', { name: 'Observations' }));
    expect(names()).toEqual(['haiku', 'opus', 'Unknown model']);
    expect(table.getByRole('columnheader', { name: /^Observations/ })).toHaveAttribute('aria-sort', 'descending');
  });

  it('keeps tied table rows in the order of the report for every measure', () => {
    const { model } = fixtures.daily.report.facets;
    const tied = (label: string, input: string, counted: string) => ({
      key: ['anthropic', 'reported', label], label, included: true,
      counts: { input, output: String(100 - Number(input)), total: '100', counted, missing: '0' },
    });
    const values = { ...model, values: [tied('A', '10', '2'), tied('B', '90', '1')] };
    const names = () => screen.getAllByRole('rowheader').map(({ textContent }) => textContent);
    const { unmount } = breakdown('daily', { values });
    expect(names()).toEqual(['A', 'B']);
    unmount();
    breakdown('daily', { values, measure: 'input' });
    expect(bars()[0]).toMatch(/^B, 90/);
    expect(names()).toEqual(['A', 'B']);
  });

  it('never calls an observation a request', () => {
    const { container } = breakdown('daily', { measure: 'observations' });
    expect(screen.getByRole('button', { name: 'haiku, 4 observations' })).toBeInTheDocument();
    expect(container).not.toHaveTextContent(/request/i);
  });
});
