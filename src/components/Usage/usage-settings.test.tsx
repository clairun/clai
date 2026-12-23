import { StrictMode } from 'react';
import { MemoryRouter } from 'react-router';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { AnalyticsQuery, FacetValue, TaskUsageQuery, UsageAnalytics, UsageReport } from '../../assistant/usage';
import { fixtures } from './fixtures';
import UsageSettings from './usage-settings';
import { TaskUsage } from './task-usage';

const listen = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/event', () => ({ listen }));
const invoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));

type Query = AnalyticsQuery & { requestId: string };
type TaskQuery = TaskUsageQuery & { requestId: string };
// The four example days, answered for any filter and range.
function answer(query: Query, name: keyof typeof fixtures = 'daily'): UsageAnalytics {
  const { report } = fixtures[name];
  return {
    ...report, requestId: query.requestId, series: query.series && report.series,
    sources: [{ id: query.workspaceIds[0], status: 'ok', readMs: Date.UTC(2026, 11, 22, 18, 40, 12) }],
  };
}
function taskReport(query: TaskQuery): UsageReport {
  return {
    requestId: query.requestId, chat: '120', summaries: '20', chatMissing: '0', summaryMissing: '0', writeLossPossible: false,
    counts: { total: '140', input: '115', output: '25', counted: '2', missing: '0', cacheRead: { value: '40', reporters: '1' } },
    sources: [{ id: query.workspaceIds[0], status: 'ok', readMs: 1 }],
  };
}
const reports = vi.fn<(query: Query) => Promise<UsageAnalytics>>();
const taskReports = vi.fn<(query: TaskQuery) => Promise<UsageReport>>();
let removeWorkspace: (id: string) => void;
beforeEach(() => {
  // The example days have to be among the last seven.
  vi.spyOn(Date, 'now').mockReturnValue(Date.UTC(2026, 11, 22, 18, 40, 12));
  listen.mockReset().mockImplementation(async (name, handler) => {
    expect(name).toBe('workspace://deleted');
    removeWorkspace = (workspaceId) => act(() => handler({ payload: { workspaceId } }));
    return vi.fn();
  });
  reports.mockReset().mockImplementation(async (query) => answer(query));
  taskReports.mockReset().mockImplementation(async (query) => taskReport(query));
  invoke.mockReset().mockImplementation(async (command, args) => {
    if (command === 'assistant_usage_workspaces') return [{ id: 'A', title: 'Alpha' }, { id: 'B', title: 'Beta' }];
    if (command === 'assistant_usage_report') return args.query.view === 'analytics' ? reports(args.query) : taskReports(args.query);
  });
});

const button = (name: string | RegExp) => screen.getByRole('button', { name });
const tile = (name: RegExp) => within(screen.getByRole('group', { name: 'Measure shown in the charts' })).getByRole('button', { name });
const checkbox = (name: RegExp) => screen.getByRole('checkbox', { name });
const picker = () => screen.getByRole('combobox', { name: 'Workspace' });
const breakdownTable = () => screen.findByRole('table', { name: /^Usage by/ });
const results = () => screen.getByRole('region', { name: 'Usage' });
const open = (path = '/workspace/A') => render(<MemoryRouter initialEntries={[path]}><UsageSettings /></MemoryRouter>);
async function openLoaded() {
  const view = open();
  await breakdownTable();
  return view;
}
// Holds the next read until the test settles it.
function holdRead() {
  let settle: { resolve: (report: UsageAnalytics) => void; reject: (error: unknown) => void };
  reports.mockImplementationOnce(() => new Promise((resolve, reject) => { settle = { resolve, reject }; }));
  return {
    query: () => reports.mock.lastCall?.[0] as Query,
    resolve: (report: UsageAnalytics) => act(async () => settle.resolve(report)),
    reject: (error: unknown) => act(async () => settle.reject(error)),
  };
}

describe('Usage workspaces', () => {
  it('lists registry titles and reads only the selected ID when names collide', async () => {
    const user = userEvent.setup();
    invoke.mockResolvedValueOnce([
      { id: 'A', title: 'New Workspace' },
      { id: 'B', title: 'New Workspace' },
      { id: 'C', title: 'Select workspace' },
      { id: 'D', title: 'New Workspace · A' },
      { id: 'E', title: 'New Workspace · A (2)' },
    ]);
    open('/fleet');
    await screen.findByText('Select a workspace.');
    expect(invoke.mock.calls).toEqual([['assistant_usage_workspaces']]);
    expect(picker()).toHaveDisplayValue('Select workspace');
    expect(within(picker()).getByRole('option', { name: 'Select workspace · C' })).toHaveValue('C');
    expect(within(picker()).getByRole('option', { name: 'New Workspace · B' })).toHaveValue('B');
    expect(within(picker()).getByRole('option', { name: 'New Workspace · A' })).toHaveValue('D');
    expect(within(picker()).getByRole('option', { name: 'New Workspace · A (2)' })).toHaveValue('E');
    const label = 'New Workspace · A (3)';
    await user.selectOptions(picker(), label);
    expect(await breakdownTable()).toHaveAccessibleName(/New Workspace · A \(3\)/);
    expect(screen.getByRole('status')).toHaveTextContent(label);
    expect(reports.mock.calls.map(([query]) => query.workspaceIds)).toEqual([['A']]);
    expect(invoke.mock.calls.map(([command]) => command)).toEqual(['assistant_usage_workspaces', 'assistant_usage_report']);
  });

  it('drops the deleted Fleet selection and its labels without reloading unrelated workspaces', async () => {
    const user = userEvent.setup();
    open('/fleet');
    await screen.findByText('Select a workspace.');
    await user.selectOptions(picker(), 'A');
    await breakdownTable();
    removeWorkspace('B');
    expect(screen.queryByRole('option', { name: 'Beta' })).toBeNull();
    expect(picker()).toHaveValue('A');
    expect(await breakdownTable()).toHaveTextContent('haiku');
    removeWorkspace('A');
    expect(picker()).toHaveValue('');
    expect(screen.queryByText(/Alpha/)).toBeNull();
    expect(screen.queryByText(/haiku|Parent/)).toBeNull();
    expect(screen.queryByText(/455/)).toBeNull();
    expect(reports).toHaveBeenCalledTimes(1);
    expect(invoke.mock.calls.filter(([name]) => name === 'assistant_usage_workspaces')).toHaveLength(1);
  });

  it('cancels a deleted workspace read and ignores its late success', async () => {
    const user = userEvent.setup();
    const read = holdRead();
    open('/fleet');
    await screen.findByText('Select a workspace.');
    await user.selectOptions(picker(), 'A');
    removeWorkspace('A');
    expect(invoke).toHaveBeenCalledWith('assistant_cancel_usage_report', { requestId: read.query().requestId });
    await read.resolve(answer(read.query()));
    expect(picker()).toHaveValue('');
    expect(screen.queryByRole('table')).toBeNull();
    expect(screen.queryByText(/Alpha/)).toBeNull();
    expect(reports).toHaveBeenCalledTimes(1);
  });

  it('excludes deletions that arrive while the initial workspace list is pending', async () => {
    let finish = () => {};
    invoke.mockImplementationOnce(() => new Promise((resolve) => {
      finish = () => resolve([{ id: 'A', title: 'Alpha' }, { id: 'B', title: 'Beta' }]);
    }));
    open();
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('assistant_usage_workspaces'));
    removeWorkspace('A');
    await act(async () => finish());
    expect(picker()).toHaveValue('');
    expect(screen.queryByRole('option', { name: 'Alpha' })).toBeNull();
    expect(screen.getByRole('option', { name: 'Beta' })).toBeInTheDocument();
    expect(reports).not.toHaveBeenCalled();
  });

  it('only reads the selected workspace and resets task and model before switching', async () => {
    const user = userEvent.setup();
    open('/fleet');
    expect(await screen.findByText('Select a workspace.')).toBeVisible();
    expect(reports).not.toHaveBeenCalled();
    await user.selectOptions(picker(), 'A');
    await breakdownTable();
    await user.click(checkbox(/^Parent, /));
    await user.click(screen.getByRole('radio', { name: 'Including subtasks' }));
    await user.click(checkbox(/^haiku, /));
    expect(reports).toHaveBeenLastCalledWith(expect.objectContaining({
      workspaceIds: ['A'], tasks: { ids: ['P'], standalone: false, descendants: true }, models: [['anthropic', 'reported', 'haiku']],
    }));
    await user.selectOptions(picker(), 'B');
    expect(reports).toHaveBeenCalledTimes(5);
    expect(reports.mock.lastCall?.[0]).toMatchObject({ workspaceIds: ['B'], tasks: undefined, models: undefined });
    expect(screen.queryByRole('group', { name: 'Active filters' })).toBeNull();
  });
});

describe('Usage reads', () => {
  it('commits custom UTC dates once, and shows the earlier range until then', async () => {
    const user = userEvent.setup();
    await openLoaded();
    await user.click(button('Custom'));
    await user.clear(screen.getByLabelText('From (UTC)'));
    await user.type(screen.getByLabelText('From (UTC)'), '2026-12-02');
    await user.clear(screen.getByLabelText('To (UTC, inclusive)'));
    await user.type(screen.getByLabelText('To (UTC, inclusive)'), '2026-12-01');
    expect(button('Apply')).toBeDisabled();
    expect(screen.getByRole('alert')).toHaveTextContent('End date is before start date.');
    await user.clear(screen.getByLabelText('To (UTC, inclusive)'));
    await user.type(screen.getByLabelText('To (UTC, inclusive)'), '2026-12-02');
    expect(reports).toHaveBeenCalledTimes(1);
    expect(results()).not.toHaveAttribute('inert');
    await user.click(button('Apply'));
    expect(reports).toHaveBeenCalledTimes(2);
    expect(reports).toHaveBeenLastCalledWith(expect.objectContaining({
      fromMs: Date.UTC(2026, 11, 2), toMs: Date.UTC(2026, 11, 3), series: { bucket: 'hour', splitBy: 'model' },
    }));
    expect(screen.getByRole('status')).toHaveTextContent('Alpha · Dec 2, 2026 (UTC) · As of 18:40:12 UTC');
  });

  it('includes the entire last supported UTC day, and leaves out a chart that would be too long', async () => {
    const user = userEvent.setup();
    await openLoaded();
    await user.click(button('Custom'));
    const end = screen.getByLabelText('To (UTC, inclusive)');
    await user.clear(end);
    await user.type(end, '9999-12-31');
    await user.click(button('Apply'));
    expect(reports).toHaveBeenLastCalledWith(expect.objectContaining({ toMs: 253402300800000, series: undefined }));
    expect(screen.getByText('Range too long to chart. Choose about 7 and a half years or less.')).toBeVisible();
    expect(tile(/^Total tokens/)).toHaveTextContent('455+');
  });

  it.each([
    ['timeout', 'The read timed out. Narrow the range.'],
    ['upgradeRequired', 'Recorded by an older version of Clai.'],
  ])('shows a retryable %s failure', async (code, message) => {
    reports.mockRejectedValueOnce({ code });
    open();
    expect(await screen.findByRole('alert')).toHaveTextContent(message);
    expect(button('Try again')).toBeEnabled();
  });

  it('cancels the outstanding read and ignores its late failure after retry', async () => {
    const user = userEvent.setup();
    const read = holdRead();
    open();
    await user.click(await screen.findByRole('button', { name: 'Cancel' }));
    expect(invoke).toHaveBeenCalledWith('assistant_cancel_usage_report', { requestId: reports.mock.calls[0]?.[0].requestId });
    expect(button('Load usage')).toHaveFocus();
    await user.click(button('Load usage'));
    await breakdownTable();
    await read.reject({ code: 'unavailable' });
    expect(screen.queryByRole('alert')).toBeNull();
    expect(button('Refresh')).toHaveFocus();
  });

  it('ends four quick ticks with one completed read of the final selection', async () => {
    const user = userEvent.setup();
    await openLoaded();
    const reads = Array.from({ length: 4 }, () => holdRead());
    for (const name of [/^haiku, /, /^opus, /, /^c1 \(API\), /, /^c2 \(CLI\), /]) await user.click(checkbox(name));
    const queries = reports.mock.calls.slice(1).map(([query]) => query);
    expect(queries).toHaveLength(4);
    const cancelled = invoke.mock.calls.flatMap(([command, args]) => (command === 'assistant_cancel_usage_report' ? [args.requestId] : []));
    expect(cancelled).toEqual(queries.slice(0, 3).map(({ requestId }) => requestId));
    expect(queries[3]).toMatchObject({
      models: [['anthropic', 'reported', 'haiku'], ['anthropic', 'reported', 'opus']], providers: [['c1', 'api'], ['c2', 'cli']],
    });
    await reads[3]?.resolve(answer(queries[3] as Query, 'providerByModel'));
    expect(results()).toHaveAttribute('aria-busy', 'false');
    expect(tile(/^Total tokens/)).toHaveTextContent('240+');
  });

  it('makes one read per change of range, bar size or split, and none for a change of presentation', async () => {
    const user = userEvent.setup();
    await openLoaded();
    const table = within(await breakdownTable());
    await user.click(tile(/^Input/));
    await user.click(table.getByRole('button', { name: 'Observations' }));
    await user.click(within(screen.getByRole('group', { name: 'Break down by' })).getByRole('button', { name: 'Task' }));
    await user.click(button('Show as table'));
    await user.click(button('Custom'));
    expect(reports).toHaveBeenCalledTimes(1);
    const split = screen.getByRole('combobox', { name: 'Split by' });
    await user.selectOptions(split, 'Nothing');
    expect(reports).toHaveBeenCalledTimes(2);
    await user.selectOptions(split, 'Token type');
    expect(reports).toHaveBeenCalledTimes(2);
    await user.click(button('Week'));
    expect(reports).toHaveBeenCalledTimes(3);
    expect(reports.mock.lastCall?.[0].series).toEqual({ bucket: 'week', splitBy: undefined });
    await user.click(button('Today'));
    expect(reports).toHaveBeenCalledTimes(4);
    // A new range chooses its own bar size again.
    expect(reports.mock.lastCall?.[0].series).toEqual({ bucket: 'hour', splitBy: undefined });
  });

  it('forgets unsent dates when a preset is chosen', async () => {
    const user = userEvent.setup();
    await openLoaded();
    await user.click(button('Custom'));
    const from = screen.getByLabelText<HTMLInputElement>('From (UTC)').value;
    await user.clear(screen.getByLabelText('From (UTC)'));
    await user.type(screen.getByLabelText('From (UTC)'), '2020-01-01');
    await user.click(button('30 days'));
    await user.click(button('7 days'));
    await user.click(button('Custom'));
    expect(screen.getByLabelText('From (UTC)')).toHaveValue(from);
  });

  it('makes no call while the page sits open', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      await openLoaded();
      const calls = invoke.mock.calls.length;
      await act(() => vi.advanceTimersByTimeAsync(5 * 60000));
      act(() => { window.dispatchEvent(new Event('focus')); });
      expect(invoke).toHaveBeenCalledTimes(calls);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('Usage results during a read', () => {
  it('dims the earlier results and takes them out of reach, but not the filters or Cancel', async () => {
    const user = userEvent.setup();
    await openLoaded();
    const read = holdRead();
    await user.click(checkbox(/^haiku, /));
    expect(results()).toHaveAttribute('aria-busy', 'true');
    expect(results()).toHaveAttribute('inert');
    const inside = within(results());
    expect(inside.getByRole('table')).toBeInTheDocument();
    expect(inside.getByRole('button', { name: /^Fri, Dec 18, 2026/ })).toBeInTheDocument();
    expect(inside.getAllByTitle(/^Filter by/)).not.toHaveLength(0);
    for (const outside of [button('Cancel'), button('Today'), button('Remove filter Model: haiku'), checkbox(/^haiku, /)]) {
      expect(outside.closest('[inert]')).toBeNull();
    }
    expect(checkbox(/^haiku, /)).toHaveFocus();
    await read.resolve(answer(read.query()));
    expect(results()).not.toHaveAttribute('inert');
    expect(checkbox(/^haiku, /)).toHaveFocus();
  });

  it('reads "Updating…" instead of naming the new range until its results arrive', async () => {
    const user = userEvent.setup();
    await openLoaded();
    const caption = async () => (await breakdownTable()).querySelector('caption')?.textContent;
    const earlier = await caption();
    const read = holdRead();
    await user.click(button('Today'));
    expect(screen.getByRole('status')).toHaveTextContent(/^Updating…$/);
    expect(await caption()).toBe(earlier);
    await read.resolve(answer(read.query()));
    expect(screen.getByRole('status')).toHaveTextContent(/^Alpha · .* · As of 18:40:12 UTC$/);
    expect(await caption()).not.toBe(earlier);
  });

  it.each(['cancel', 'failure'])('leaves no number of the earlier results after a %s', async (end) => {
    const user = userEvent.setup();
    const { container } = await openLoaded();
    const read = holdRead();
    await user.click(checkbox(/^haiku, /));
    expect(container).toHaveTextContent('455+');
    if (end === 'cancel') await user.click(button('Cancel'));
    else await read.reject({ code: 'unavailable' });
    expect(within(results()).queryAllByRole('button')).toEqual([]);
    expect(screen.queryByRole('table')).toBeNull();
    // Only the ticked value is left, without a number.
    expect(screen.getAllByRole('checkbox').map((box) => box.getAttribute('aria-label'))).toEqual(['haiku']);
    expect(container).not.toHaveTextContent(/455|240|215/);
    // Nor do they come back with the next read.
    holdRead();
    await user.click(button(end === 'cancel' ? 'Load usage' : 'Try again'));
    expect(container).not.toHaveTextContent(/455|240|215/);
  });

  it('clears at once when the workspace changes or is deleted', async () => {
    const user = userEvent.setup();
    const { container } = await openLoaded();
    const read = holdRead();
    await user.selectOptions(picker(), 'B');
    expect(container).not.toHaveTextContent(/455|haiku/);
    expect(screen.getByRole('status')).toHaveTextContent(/Beta .* Loading usage…/);
    await read.resolve(answer(read.query()));
    expect(container).toHaveTextContent('455+');
    holdRead();
    await user.click(button('Refresh'));
    expect(container).toHaveTextContent('455+');
    removeWorkspace('B');
    expect(container).not.toHaveTextContent(/455|haiku|Beta/);
  });

  it('keeps a ticked value and its chip when the new range does not have it', async () => {
    const user = userEvent.setup();
    await openLoaded();
    await user.click(checkbox(/^haiku, /));
    reports.mockImplementationOnce(async (query) => answer(query, 'otherWithGaps'));
    await user.click(button('Today'));
    expect(checkbox(/^haiku, no matches$/)).toBeChecked();
    expect(button('Remove filter Model: haiku')).toBeInTheDocument();
    expect(reports.mock.lastCall?.[0].models).toEqual([['anthropic', 'reported', 'haiku']]);
  });

  it('names a chip as the latest report does, also while the next one loads', async () => {
    const user = userEvent.setup();
    await openLoaded();
    await user.click(checkbox(/^Parent, /));
    reports.mockImplementationOnce(async (query) => {
      const report = answer(query);
      const { task } = report.facets;
      const values = task.values.map((value) => (value.label === 'Parent' ? { ...value, label: 'Parent · P' } : value));
      return { ...report, facets: { ...report.facets, task: { ...task, values } } };
    });
    await user.click(button('30 days'));
    expect(button('Remove filter Task: Parent · P')).toBeInTheDocument();
    holdRead();
    await user.click(button('Today'));
    expect(button('Remove filter Task: Parent · P')).toBeInTheDocument();
  });

  it('explains what a model filter leaves out while a model is ticked', async () => {
    const user = userEvent.setup();
    await openLoaded();
    const notice = 'Only matching labels included. Unknown and requested models are separate.';
    await user.click(checkbox(/^c1 \(API\), /));
    expect(screen.queryByText(notice)).toBeNull();
    await user.click(checkbox(/^haiku, /));
    await user.click(checkbox(/^opus, /));
    await user.click(button('Remove filter Model: haiku'));
    expect(screen.getByText(notice)).toBeVisible();
    await user.click(button('Remove filter Model: opus'));
    expect(screen.queryByText(notice)).toBeNull();
  });

  it.each(['reply', 'failure'])('moves the focus of an unticked value that leaves with the %s to its section', async (end) => {
    const user = userEvent.setup();
    const model = { key: ['anthropic', 'reported', 'idle'], label: 'idle', included: true,
      counts: { input: null, output: null, total: null, counted: '0', missing: '0' } };
    // As the backend does, a value without rows is listed only while it is ticked.
    reports.mockImplementation(async (query) => {
      const report = answer(query);
      const { model: facet } = report.facets;
      return query.models ? { ...report, facets: { ...report.facets, model: { ...facet, values: [...facet.values, model] } } } : report;
    });
    await openLoaded();
    await user.click(checkbox(/^haiku, /));
    await user.click(checkbox(/^idle, no matches/));
    await user.click(button('Remove filter Model: haiku'));
    const read = holdRead();
    act(() => checkbox(/^idle, no matches/).focus());
    await user.keyboard(' ');
    expect(checkbox(/^idle, no matches/)).toHaveFocus();
    if (end === 'reply') await read.resolve(answer(read.query()));
    else await read.reject({ code: 'timeout' });
    expect(screen.queryByRole('checkbox', { name: /^idle/ })).toBeNull();
    expect(within(screen.getByRole('group', { name: 'Filters' })).getByRole('button', { name: /Model$/ })).toHaveFocus();
  });

  it('starts another workspace without the search text of the last one', async () => {
    const user = userEvent.setup();
    const values = Array.from({ length: 10 }, (_, index) => ({
      ...(fixtures.daily.report.facets.task.values[0] as FacetValue), key: ['A', `t${index}`], label: `Task ${index}`,
    }));
    reports.mockImplementation(async (query) => {
      const report = answer(query);
      return { ...report, facets: { ...report.facets, task: { values, more: 0, restValues: 0 } } };
    });
    await openLoaded();
    await user.type(screen.getByRole('searchbox', { name: 'Find task' }), 'task 9');
    expect(within(screen.getByRole('list', { name: 'Task' })).getAllByRole('checkbox')).toHaveLength(1);
    await user.selectOptions(picker(), 'B');
    await breakdownTable();
    expect(screen.getByRole('searchbox', { name: 'Find task' })).toHaveValue('');
    expect(within(screen.getByRole('list', { name: 'Task' })).getAllByRole('checkbox')).toHaveLength(6);
  });

  it('ignores a slow reply that arrives after the reply to a later query', async () => {
    const user = userEvent.setup();
    const slow = holdRead();
    open();
    await screen.findByRole('button', { name: 'Cancel' });
    const query = slow.query();
    reports.mockImplementationOnce(async (next) => answer(next, 'otherWithGaps'));
    await user.click(button('30 days'));
    expect(tile(/^Total tokens/)).toHaveTextContent('351+');
    await slow.resolve(answer(query));
    expect(tile(/^Total tokens/)).toHaveTextContent('351+');
    expect(screen.getByRole('status')).toHaveTextContent('As of');
  });
});

// A hundred rows take jsdom seconds, near the default limit on a busy machine.
describe('Limit of 100 values per filter', { timeout: 20000 }, () => {
  const counts = { input: '1', output: '0', total: '1', counted: '1', missing: '0' };
  const model = (index: number) => ({ key: ['anthropic', 'reported', `m${index}`], label: `m${index}` });
  // By attribute: roles are slow to resolve for this many rows.
  const box = (index: number) => document.querySelector(`input[aria-label^="m${index},"]`) as HTMLInputElement;
  // 99 ticked models of 103. Only the free ones have usage here, so they alone are in the breakdown and the chart.
  async function openAlmostFull() {
    const values = Array.from({ length: 103 }, (_, index) => ({
      ...model(index), included: true, counts: index < 99 ? { ...counts, input: null, output: null, total: null, counted: '0' } : counts,
    }));
    const free = [99, 100, 101, 102].map(model);
    reports.mockImplementation(async (query) => {
      const report = answer(query);
      const parts = free.map(({ key }) => ({ key, counts }));
      return { ...report, facets: { ...report.facets, model: { values, more: 0, restValues: 0 } }, series: {
        bucket: 'day', splitBy: 'model', keys: free, otherValues: 0,
        buckets: [{ startMs: Date.UTC(2026, 11, 18), counts: { ...counts, total: '4' }, parts }],
      } };
    });
    const view = await openLoaded();
    await userEvent.click(button('Show all 103'));
    // One batch, as fast as clicks can come.
    act(() => { for (let index = 0; index < 99; index += 1) box(index).click(); });
    await waitFor(() => expect(results()).not.toHaveAttribute('inert'));
    expect(reports.mock.lastCall?.[0].models).toHaveLength(99);
    return { ...view, segment: (index: number) => view.container.querySelectorAll('rect[data-series]')[index] as Element };
  }
  const largest = () => Math.max(...reports.mock.calls.map(([query]) => query.models?.length ?? 0));

  it('says so at the limit and sends nothing for one more, from the list, the breakdown or the chart', async () => {
    const user = userEvent.setup();
    const { segment } = await openAlmostFull();
    expect(screen.getByRole('status')).not.toHaveTextContent('the most one filter takes');
    await user.click(box(99));
    expect(screen.getByRole('status')).toHaveTextContent('Model: 100 selected, the most one filter takes. Remove one to add another.');
    const calls = reports.mock.calls.length;
    expect(box(100)).toBeDisabled();
    expect(screen.getByTitle('Filter by m100')).toBeDisabled();
    await user.click(box(100));
    await user.click(screen.getByTitle('Filter by m100'));
    await user.click(segment(1));
    expect(reports).toHaveBeenCalledTimes(calls);
    expect(results()).not.toHaveAttribute('inert');
    // Other filters are not affected.
    expect(checkbox(/^c1 \(API\), /)).toBeEnabled();
    await user.click(box(0));
    expect(screen.getByRole('status')).not.toHaveTextContent('the most one filter takes');
    await user.click(segment(1));
    expect(reports.mock.lastCall?.[0].models?.at(-1)).toEqual(model(100).key);
    expect(largest()).toBe(100);
  });

  it('keeps the limit when several values are added at once', async () => {
    await openAlmostFull();
    act(() => { for (const index of [99, 100, 101, 102]) box(index).click(); });
    await waitFor(() => expect(results()).not.toHaveAttribute('inert'));
    expect(largest()).toBe(100);
    expect(box(99)).toBeChecked();
    expect(box(100)).not.toBeChecked();
    expect(screen.queryByRole('alert')).toBeNull();
  });
});

describe('Usage results', () => {
  const statusRow = () => screen.getByRole('group', { name: 'Report' });
  const cancels = () => invoke.mock.calls.filter(([command]) => command === 'assistant_cancel_usage_report');

  it('filters by a breakdown bar, ignores a second Enter during the read, and returns the focus', async () => {
    const user = userEvent.setup();
    const { container } = await openLoaded();
    const read = holdRead();
    act(() => screen.getByTitle('Filter by haiku').focus());
    await user.keyboard('{Enter}');
    expect(reports.mock.lastCall?.[0].models).toEqual([['anthropic', 'reported', 'haiku']]);
    expect(statusRow()).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(cancels()).toEqual([]);
    expect(container).toHaveTextContent('455+');
    await read.resolve(answer(read.query()));
    expect(screen.getByTitle('Filter by haiku')).toHaveFocus();
  });

  it('returns the focus to a select, but not from where the user moved it', async () => {
    const user = userEvent.setup();
    await openLoaded();
    const split = screen.getByRole('combobox', { name: 'Split by' });
    let read = holdRead();
    await user.selectOptions(split, 'Provider');
    expect(statusRow()).toHaveFocus();
    await read.resolve(answer(read.query()));
    expect(split).toHaveFocus();
    read = holdRead();
    await user.selectOptions(split, 'Purpose');
    await user.tab();
    expect(button('Cancel')).toHaveFocus();
    await read.resolve(answer(read.query()));
    expect(button('Refresh')).toHaveFocus();
  });

  it('keeps the focus on the status row when the control is gone, and when the chips are cleared', async () => {
    const user = userEvent.setup();
    await openLoaded();
    act(() => button('Show only these').focus());
    await user.keyboard('{Enter}');
    expect(screen.queryByRole('button', { name: 'Show only these' })).toBeNull();
    expect(statusRow()).toHaveFocus();
    holdRead();
    act(() => button('Clear all').focus());
    await user.keyboard('{Enter}{Enter}');
    expect(statusRow()).toHaveFocus();
    expect(cancels()).toEqual([]);
  });

  it('does not send the focus back to the control of an earlier read', async () => {
    const user = userEvent.setup();
    await openLoaded();
    const read = holdRead();
    act(() => screen.getByTitle('Filter by haiku').focus());
    await user.keyboard('{Enter}');
    await user.tab();
    await read.resolve(answer(read.query()));
    expect(button('Refresh')).toHaveFocus();
    await user.tab();
    await user.tab();
    expect(button('Clear all')).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(reports).toHaveBeenCalledTimes(3);
    expect(results()).not.toHaveAttribute('inert');
    expect(statusRow()).toHaveFocus();
  });

  it('shows no tooltip after a mouse click on a segment until the pointer moves', async () => {
    const user = userEvent.setup();
    reports.mockImplementation(async (query) => answer(query, 'otherWithGaps'));
    const { container } = await openLoaded();
    const tip = () => container.querySelector('[class*="tip_"]');
    const segment = container.querySelector('rect[data-series]') as Element;
    const read = holdRead();
    await user.hover(segment);
    expect(tip()).not.toBeNull();
    await user.click(segment);
    expect(tip()).toBeNull();
    await read.resolve(answer(read.query(), 'otherWithGaps'));
    // Browsers can send this for a pointer that rests where the results stop being inert.
    fireEvent.mouseEnter(segment.parentElement as Element);
    expect(tip()).toBeNull();
    await user.pointer({ target: segment, coords: { x: 1, y: 1 } });
    expect(tip()).not.toBeNull();
  });

  it('returns the focus to a bar with its tooltip after Enter', async () => {
    const user = userEvent.setup();
    const { container } = await openLoaded();
    const bar = button(/^Fri, Dec 18, 2026/);
    const read = holdRead();
    act(() => bar.focus());
    await user.keyboard('{Enter}');
    expect(statusRow()).toHaveFocus();
    await read.resolve(answer(read.query()));
    expect(bar).toHaveFocus();
    expect(container.querySelector('[class*="tip_"]')).toHaveTextContent(/^Fri, Dec 18, 2026/);
  });

  it('adds and removes a filter by its chart segment', async () => {
    const user = userEvent.setup();
    reports.mockImplementation(async (query) => answer(query, 'otherWithGaps'));
    const { container } = await openLoaded();
    const segment = () => container.querySelector('rect[data-series]') as Element;
    await user.click(segment());
    expect(reports.mock.lastCall?.[0].models).toEqual([['anthropic', 'reported', 'm1']]);
    await user.click(segment());
    expect(reports.mock.lastCall?.[0].models).toBeUndefined();
    expect(reports).toHaveBeenCalledTimes(3);
  });

  it('warns when observations could not be saved', async () => {
    reports.mockImplementationOnce(async (query) => ({ ...answer(query), writeLossPossible: true }));
    await openLoaded();
    expect(screen.getByRole('alert')).toHaveTextContent('Some observations could not be saved.');
  });

  it('zooms into a day from the chart', async () => {
    const user = userEvent.setup();
    await openLoaded();
    await user.click(button(/^Fri, Dec 18, 2026/));
    expect(reports.mock.lastCall?.[0]).toMatchObject({
      fromMs: Date.UTC(2026, 11, 18), toMs: Date.UTC(2026, 11, 19), series: { bucket: 'hour' },
    });
    expect(button('Custom')).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByLabelText('From (UTC)')).toHaveValue('2026-12-18');
  });

  it('explains the gaps, shows only them on request, and says what a status filter hides', async () => {
    const user = userEvent.setup();
    const { container } = await openLoaded();
    expect(container).toHaveTextContent('3 observations without counts: ');
    const statuses = fixtures.daily.report.facets.status.values.map(({ key }) => key[0]).filter((key) => key !== 'counted');
    reports.mockImplementationOnce(async (query) => {
      const report = answer(query);
      const { status } = report.facets;
      const values = status.values.map((value) => ({ ...value, included: value.key[0] !== 'counted' }));
      return { ...report, facets: { ...report.facets, status: { ...status, values } } };
    });
    await user.click(button('Show only these'));
    expect(reports).toHaveBeenCalledTimes(2);
    expect(reports.mock.lastCall?.[0].statuses).toEqual(statuses);
    expect(tile(/^Observations/)).toHaveAttribute('aria-pressed', 'true');
    expect(container).toHaveTextContent('Filtered by reporting status. 5 observations are not shown.');
    expect(screen.queryByRole('button', { name: 'Show only these' })).toBeNull();
  });

  it('does not call an empty result zero, and offers to clear the filters', async () => {
    const user = userEvent.setup();
    await openLoaded();
    reports.mockImplementationOnce(async (query) => ({
      ...answer(query), counts: { input: null, output: null, total: null, missing: '0', counted: '0' },
    }));
    await user.click(checkbox(/^haiku, /));
    expect(screen.getByText('No usage recorded for these filters. This does not mean zero.')).toBeVisible();
    await user.click(button('Clear filters'));
    expect(reports.mock.lastCall?.[0].models).toBeUndefined();
    await waitFor(() => expect(tile(/^Total tokens/)).toHaveTextContent('455+'));
  });

  it('keeps "Not a bill" in view and folds the coverage text', async () => {
    await openLoaded();
    expect(screen.getByText('Not a bill.')).toBeVisible();
    expect(screen.getByText('What these numbers cover').closest('details')).not.toHaveAttribute('open');
  });
});

describe('Task usage', () => {
  it('keeps exact lifetime counts available from the keyboard without another read', async () => {
    const user = userEvent.setup();
    taskReports.mockImplementationOnce(async (query) => {
      const report = taskReport(query);
      return { ...report, writeLossPossible: true, chat: '8350',
        counts: { ...report.counts, input: '8345', total: '8370' } };
    });
    render(<TaskUsage workspaceId="A" taskId="p" />);
    expect(await screen.findByText('↑ 8.3k')).toBeVisible();
    expect(screen.getByText('↓ 25')).toBeVisible();
    expect(screen.getByText('Unsaved')).toBeVisible();
    await user.tab();
    const snapshot = screen.getByRole('group', { name: 'Token counts' });
    expect(snapshot).toHaveFocus();
    expect(snapshot).toHaveAccessibleDescription(/All recorded history · As of 00:00:00 UTC/);
    expect(snapshot).toHaveAccessibleDescription(/Input sent 8.?345/);
    expect(snapshot).toHaveAccessibleDescription(/Input read from cache 40 \(1 of 2\)/);
    await user.keyboard('{Escape}');
    expect(screen.getByRole('tooltip')).toHaveAttribute('data-visible', 'false');
    expect(taskReports).toHaveBeenCalledTimes(1);
  });

  it('scrolls overflowing details from the focused counts until dismissed', async () => {
    const user = userEvent.setup();
    render(<TaskUsage workspaceId="A" taskId="p" />);
    const tooltip = await screen.findByRole('tooltip');
    // jsdom has no layout. Simulate a short transcript with overflowing details.
    Object.defineProperties(tooltip, { clientHeight: { value: 80 }, scrollHeight: { value: 240 } });
    await user.tab();
    await user.keyboard('{ArrowDown}');
    expect(tooltip.scrollTop).toBeGreaterThan(0);
    await user.keyboard('{Home}');
    expect(tooltip.scrollTop).toBe(0);
    await user.keyboard('{End}');
    expect(tooltip.scrollTop).toBeGreaterThanOrEqual(160);
    const position = tooltip.scrollTop;
    await user.keyboard('{Escape}{ArrowUp}');
    expect(tooltip.scrollTop).toBe(position);
    expect(screen.getByRole('group', { name: 'Token counts' })).toHaveFocus();
    expect(taskReports).toHaveBeenCalledTimes(1);
  });

  it('consumes Escape only while the hovered tooltip is visible and leaves focus in place', async () => {
    const user = userEvent.setup();
    const close = vi.fn();
    render(
      <div onKeyDown={(event) => { if (event.key === 'Escape') close(); }}>
        <input aria-label="Message" />
        <TaskUsage workspaceId="A" taskId="p" />
      </div>
    );
    const snapshot = await screen.findByRole('group', { name: 'Token counts' });
    const tooltip = screen.getByRole('tooltip');
    const message = screen.getByRole('textbox');
    await user.click(message);
    await user.hover(snapshot);
    expect(tooltip).toHaveAttribute('data-visible', 'true');
    await user.keyboard('{Escape}');
    expect(tooltip).toHaveAttribute('data-visible', 'false');
    expect(message).toHaveFocus();
    expect(close).not.toHaveBeenCalled();
    await user.keyboard('{Escape}');
    expect(close).toHaveBeenCalledTimes(1);
    await user.unhover(snapshot);
    await user.hover(snapshot);
    expect(tooltip).toHaveAttribute('data-visible', 'true');
    await user.unhover(snapshot);
    await user.keyboard('{Escape}');
    expect(close).toHaveBeenCalledTimes(2);
  });

  it('loads retained task history once, then distinguishes missing usage from measured zero on refresh', async () => {
    const user = userEvent.setup();
    const view = () => <StrictMode><TaskUsage workspaceId="A" taskId="p" /></StrictMode>;
    const { rerender } = render(view());
    await screen.findByText('140 tokens');
    expect(screen.getByRole('tooltip')).toHaveTextContent('140 tokens · Chat 120 · Compaction 20');
    rerender(view());
    expect(taskReports).toHaveBeenCalledTimes(1);
    expect(taskReports).toHaveBeenCalledWith({ requestId: expect.any(String), workspaceIds: ['A'],
      view: 'taskLifetime', task: { ids: ['p'], descendants: false } });
    taskReports.mockImplementationOnce(async (query) => ({
      ...taskReport(query), chat: null, summaries: null, chatMissing: '2',
      counts: { total: null, input: null, output: null, counted: '0', missing: '2',
        gaps: { unsupported: '1', partial: '1' }, partialInput: { value: '19', reporters: '1' } },
    }));
    await user.click(screen.getByRole('radio', { name: '+ Subtasks' }));
    expect(screen.getByText('Not reported', { selector: '[aria-hidden] > span' })).toBeVisible();
    expect(screen.getByText('Gaps')).toBeVisible();
    expect(screen.getByRole('status')).toHaveTextContent('Not reported tokens');
    expect(screen.getByRole('status')).toHaveTextContent('1 unsupported · 1 partial (input 19 from 1)');
    taskReports.mockImplementationOnce(async (query) => ({
      ...taskReport(query), chat: '0', summaries: null, chatMissing: '1',
      counts: { total: '0', input: '0', output: '0', counted: '1', missing: '1', gaps: { absent: '1' } },
    }));
    await user.click(button('Refresh'));
    expect(screen.getByText('↑ 0')).toBeVisible();
    expect(screen.getByRole('status')).toHaveTextContent('0+');
    expect(taskReports).toHaveBeenCalledTimes(3);
    expect(taskReports).toHaveBeenLastCalledWith(expect.objectContaining({ task: { ids: ['p'], descendants: true } }));
  });
});
