import { useRef, useState } from 'react';
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import type { FacetValue, UsageAnalytics } from '../../assistant/usage';
import { noSelection, toggle, type Measure, type Selection } from './analytics-model';
import { FacetRail, FilterChips } from './facet-rail';
import { fixtures } from './fixtures';

type HarnessProps = {
  facets?: UsageAnalytics['facets']; initial?: Partial<Selection>; descendants?: boolean; updating?: boolean; measure?: Measure;
  onToggle?: (...args: unknown[]) => void; onChange?: (selected: Selection) => void;
};
function Harness({ facets, initial, descendants = false, updating = false, measure = 'total', onToggle, onChange }: HarnessProps) {
  const [selected, setSelected] = useState<Selection>({ ...noSelection, ...initial });
  const refresh = useRef<HTMLButtonElement>(null);
  function change(next: Selection) {
    setSelected(next);
    onChange?.(next);
  }
  return <>
    <button ref={refresh} type="button">Refresh</button>
    <FilterChips facets={facets} selected={selected} descendants={descendants} fallback={refresh}
      onRemove={(facet, option) => change(toggle(selected, facet, option))} onClear={() => change(noSelection)} />
    <FacetRail facets={facets} selected={selected} descendants={descendants} measure={measure} updating={updating}
      onDescendantsChange={vi.fn()}
      onToggle={(facet, option) => { onToggle?.(facet, option); change(toggle(selected, facet, option)); }} />
  </>;
}
const button = (name: string | RegExp) => screen.getByRole('button', { name });
const names = (list: string) => within(screen.getByRole('list', { name: list })).queryAllByRole('checkbox')
  .map((box) => box.getAttribute('aria-label'));
// What a sighted user reads beside each value, without the text for screen readers.
const numbers = (list: string) => [...screen.getByRole('list', { name: list }).querySelectorAll('li')].map((row) => {
  const copy = row.cloneNode(true) as HTMLElement;
  copy.querySelectorAll('[class*="sr_"]').forEach((node) => node.remove());
  return copy.textContent;
});
const haiku = { key: ['anthropic', 'reported', 'haiku'], label: 'haiku' };
const opus = { key: ['anthropic', 'reported', 'opus'], label: 'opus' };

function manyTasks(count: number): FacetValue[] {
  return Array.from({ length: count }, (_, index) => {
    const total = String(1000 - index);
    return {
      key: ['A', `t${index}`], label: `Task ${index}`, included: true,
      counts: { input: total, output: '0', total, counted: '1', missing: '0' },
    };
  });
}
function withTasks(count: number, more = 0): UsageAnalytics['facets'] {
  return { ...fixtures.daily.report.facets, task: { values: manyTasks(count), more, restValues: 0 } };
}

describe('FacetRail', () => {
  it('states tokens, gaps and values without matches, and counts observations for the status', () => {
    render(<Harness facets={fixtures.providerByModel.report.facets} />);
    expect(names('Provider')).toEqual(['c2 (CLI), 240 or more tokens', 'c1 (API), 215 tokens']);
    expect(names('Model')).toEqual(['haiku, 240 or more tokens', 'Unknown model, not reported, 1 gap', 'opus, no matches']);
    expect(names('Reporting status')).toEqual([
      'With counts, 1 observation', 'Not reported, 1 observation', 'Partly reported, 1 observation', 'Unsupported, 1 observation',
    ]);
  });

  it('shows lower bounds and gaps beside the values, not only in their names', () => {
    render(<Harness facets={fixtures.daily.report.facets} />);
    expect(numbers('Model')).toEqual(['haiku240+', 'opus215', 'Unknown model— 1 gap']);
    expect(numbers('Provider')).toEqual(['c2 (CLI)240+', 'c1 (API)215']);
  });

  it('says how many observations report a detail, also when others have no counts', () => {
    const { rerender } = render(<Harness facets={fixtures.daily.report.facets} measure="cacheRead" />);
    expect(numbers('Model')).toContain('opus402 of 3');
    expect(names('Model')).toContain('opus, 40 tokens, reported by 2 of 3');
    expect(numbers('Provider')).toContain('c1 (API)402 of 4');
    rerender(<Harness facets={fixtures.daily.report.facets} measure="reasoning" />);
    expect(numbers('Model')).toContain('haiku10+1 of 2');
    expect(names('Model')).toContain('haiku, 10 or more tokens, reported by 1 of 2');
  });

  it('sends the key of the ticked value and keeps the focus on it', async () => {
    const user = userEvent.setup();
    const onToggle = vi.fn();
    const { rerender } = render(<Harness facets={fixtures.daily.report.facets} onToggle={onToggle} />);
    await user.click(screen.getByRole('checkbox', { name: 'c2 (CLI), 240 or more tokens' }));
    expect(onToggle).toHaveBeenCalledExactlyOnceWith('provider', { key: ['c2', 'cli'], label: 'c2 (CLI)' });
    rerender(<Harness facets={fixtures.providerByModel.report.facets} onToggle={onToggle} />);
    const box = screen.getByRole('checkbox', { name: 'c2 (CLI), 240 or more tokens' });
    expect(box).toBeChecked();
    expect(box).toHaveFocus();
  });

  it('keeps a ticked value that the report does not have, also without a report', () => {
    const { rerender } = render(<Harness facets={fixtures.otherWithGaps.report.facets} initial={{ model: [haiku] }} />);
    expect(screen.getByRole('checkbox', { name: 'haiku, no matches' })).toBeChecked();
    rerender(<Harness initial={{ model: [haiku] }} />);
    expect(screen.getByRole('checkbox', { name: 'haiku' })).toBeChecked();
    expect(screen.getAllByRole('checkbox')).toHaveLength(1);
  });

  it('shows subtasks that a ticked parent covers, once the report knows them', () => {
    const { rerender } = render(<Harness facets={fixtures.taskWithSubtasks.report.facets} descendants updating
      initial={{ task: [{ key: ['A', 'P'], label: 'Parent' }] }} />);
    expect(screen.queryByText('via parent')).toBeNull();
    rerender(<Harness facets={fixtures.taskWithSubtasks.report.facets} descendants />);
    expect(names('Task')).toContain('Parent › Child, not reported, 1 gap, included with its parent');
    expect(screen.getAllByText('via parent')).toHaveLength(1);
    expect(screen.getByRole('checkbox', { name: 'Parent, 0 tokens' })).toBeChecked();
    expect(screen.getByRole('radio', { name: 'Including subtasks' })).toBeChecked();
  });

  it('keeps the subtasks choice above the task list, enabled only while a task is ticked', async () => {
    const user = userEvent.setup();
    const facets = withTasks(10);
    facets.task.values.push(...manyTasks(1).map((task) => ({ ...task, key: ['A'], label: 'Workspace chat (no task)' })));
    render(<Harness facets={facets} />);
    const scope = screen.getByRole('radiogroup', { name: 'Task scope' });
    const radios = within(scope).getAllByRole('radio');
    const expectEnabled = (enabled: boolean) => radios.forEach((radio) => expect(radio).toHaveProperty('disabled', !enabled));
    for (const below of [screen.getByRole('searchbox', { name: 'Find task' }), screen.getByRole('list', { name: 'Task' })]) {
      expect(scope.compareDocumentPosition(below)).toBe(Node.DOCUMENT_POSITION_FOLLOWING);
    }
    expect(radios[0]).toBeChecked();
    expectEnabled(false);
    await user.click(screen.getByRole('checkbox', { name: /^Workspace chat/ }));
    expectEnabled(false);
    await user.click(screen.getByRole('checkbox', { name: /^Task 1,/ }));
    expectEnabled(true);
    await user.click(screen.getByRole('checkbox', { name: /^Task 1,/ }));
    expectEnabled(false);
    await user.click(button(/^Task/));
    expect(screen.queryByRole('radiogroup')).toBeNull();
  });

  it('shows six values and the ticked ones until asked for all', async () => {
    const user = userEvent.setup();
    render(<Harness facets={withTasks(10)} initial={{ task: [{ key: ['A', 't8'], label: 'Task 8' }] }} />);
    expect(names('Task')).toHaveLength(7);
    await user.click(button('Show all 10'));
    expect(names('Task')).toHaveLength(10);
    await user.click(button('Show fewer'));
    expect(names('Task')).toHaveLength(7);
  });

  it('stays collapsed or expanded when a value is unticked', async () => {
    const user = userEvent.setup();
    const task = [2, 3, 8].map((index) => ({ key: ['A', `t${index}`], label: `Task ${index}` }));
    render(<Harness facets={withTasks(10)} initial={{ task }} />);
    const box = (index: number) => screen.getByRole('checkbox', { name: new RegExp(`^Task ${index},`) });
    await user.click(box(2));
    expect(names('Task')).toHaveLength(7);
    expect(box(2)).toHaveFocus();
    // Below the first six, only a tick keeps a value in the collapsed list.
    await user.click(box(8));
    expect(names('Task')).toHaveLength(6);
    expect(button(/^Task/)).toHaveFocus();
    await user.click(button('Show all 10'));
    await user.click(box(3));
    expect(names('Task')).toHaveLength(10);
  });

  it('searches the listed values and says when there are others', async () => {
    const user = userEvent.setup();
    const { rerender } = render(<Harness facets={withTasks(10)} />);
    expect(screen.queryByText(/Narrow the range/)).toBeNull();
    rerender(<Harness facets={withTasks(10, 740)} />);
    await user.type(screen.getByRole('searchbox', { name: 'Find task' }), 'task 9');
    expect(names('Task')).toEqual(['Task 9, 991 tokens']);
    expect(screen.getByText('Showing 10 of 750, largest first. Narrow the range to find others.')).toBeInTheDocument();
    await user.type(screen.getByRole('searchbox', { name: 'Find task' }), '9');
    expect(names('Task')).toEqual([]);
    expect(screen.getByText('No match for “task 99”.')).toBeInTheDocument();
  });

  it('keeps the search box in use when the list becomes short', async () => {
    const user = userEvent.setup();
    const { rerender } = render(<Harness facets={withTasks(10)} />);
    const box = screen.getByRole('searchbox', { name: 'Find task' });
    await user.type(box, 'a');
    rerender(<Harness facets={withTasks(3)} />);
    await user.keyboard('{Backspace}');
    expect(box).toHaveFocus();
    expect(names('Task')).toHaveLength(3);
  });

  it('keeps ticked values in view during a search, and the focus when one leaves', async () => {
    const user = userEvent.setup();
    render(<Harness facets={withTasks(10)} initial={{ task: [{ key: ['A', 't8'], label: 'Task 8' }] }} />);
    await user.type(screen.getByRole('searchbox', { name: 'Find task' }), 'task 9');
    expect(names('Task')).toEqual(['Task 8, 992 tokens', 'Task 9, 991 tokens']);
    await user.click(screen.getByRole('checkbox', { name: /^Task 8/ }));
    expect(names('Task')).toEqual(['Task 9, 991 tokens']);
    expect(button(/Task$/)).toHaveFocus();
  });
});

describe('FilterChips', () => {
  const initial = { provider: [{ key: ['c1', 'api'], label: 'c1 (API)' }], model: [haiku, opus] };

  it('removes one value each and moves the focus to the next chip, Clear all and Refresh', async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    render(<Harness facets={fixtures.daily.report.facets} initial={initial} onChange={onChange} />);
    await user.click(button('Remove filter Model: haiku'));
    expect(onChange).toHaveBeenLastCalledWith({ ...noSelection, provider: initial.provider, model: [opus] });
    expect(button('Remove filter Model: opus')).toHaveFocus();
    await user.click(button('Remove filter Model: opus'));
    expect(button('Clear all')).toHaveFocus();
    await user.click(button('Remove filter Provider: c1 (API)'));
    expect(button('Refresh')).toHaveFocus();
    expect(screen.queryByRole('group', { name: 'Active filters' })).toBeNull();
  });

  it('names a value as the report does, and as it was ticked when the report lacks it', () => {
    const task = { key: ['A', 'b1'], label: 'Build' };
    const chip = () => screen.getByRole('button', { name: /^Remove filter/ }).getAttribute('aria-label');
    const { facets } = fixtures.daily.report;
    const named = (...values: { id: string; label: string }[]) => ({ ...facets, task: {
      ...facets.task, values: values.map(({ id, label }) => ({ ...(manyTasks(1)[0] as FacetValue), key: ['A', id], label })),
    } });
    const { rerender } = render(<Harness facets={named({ id: 'b1', label: 'Build' })} initial={{ task: [task] }} />);
    expect(chip()).toBe('Remove filter Task: Build');
    rerender(<Harness facets={named({ id: 'b1', label: 'Build · b1' }, { id: 'b2', label: 'Build · b2' })} />);
    expect(chip()).toBe('Remove filter Task: Build · b1');
    // The report no longer lists the deleted task, or there is no report.
    rerender(<Harness facets={named({ id: 'b2', label: 'Build' })} />);
    expect(chip()).toBe('Remove filter Task: Build');
    rerender(<Harness />);
    expect(chip()).toBe('Remove filter Task: Build');
  });

  it('clears all five filters', async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    render(<Harness facets={fixtures.daily.report.facets} onChange={onChange} descendants initial={{
      ...initial, purpose: [{ key: ['chat'], label: 'Chat' }], status: [{ key: ['absent'], label: 'Not reported' }],
      task: [{ key: ['A', 'P'], label: 'Parent' }, { key: ['A'], label: 'Workspace chat (no task)' }],
    }} />);
    expect(button('Remove filter Task: Parent + subtasks')).toBeInTheDocument();
    expect(button('Remove filter Task: Workspace chat (no task)')).toBeInTheDocument();
    await user.click(button('Clear all'));
    expect(onChange).toHaveBeenCalledExactlyOnceWith(noSelection);
    expect(screen.getAllByRole('checkbox').filter((box) => (box as HTMLInputElement).checked)).toEqual([]);
    expect(button('Refresh')).toHaveFocus();
  });
});
