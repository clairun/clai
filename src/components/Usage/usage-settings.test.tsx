import { StrictMode } from 'react';
import { MemoryRouter } from 'react-router';
import { act, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { UsageQuery, UsageReport } from '../../assistant/usage';
import UsageSettings from './usage-settings';
import { TaskUsage } from './task-usage';

const listen = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/event', () => ({ listen }));
const invoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));

type Query = UsageQuery & { requestId: string };
function fixture(query: Query): UsageReport {
  const counts = { total: '140', input: '115', output: '25', counted: '2', missing: '0',
    cacheRead: { value: '40', reporters: '1' } };
  const parent = { key: ['A', 'p'], label: 'Parent' };
  return {
    requestId: query.requestId, counts, chat: '120', summaries: '20', chatMissing: '0', summaryMissing: '0',
    writeLossPossible: false, sources: [{ id: query.workspaceIds[0], status: 'ok', readMs: 1 }],
    groups: [{ ...parent, counts }], options: { tasks: [parent], models: [{ key: ['api', 'reported', 'M'], label: 'M' }], providers: [] },
  };
}
const reports = vi.fn<(query: Query) => Promise<UsageReport>>();
let removeWorkspace: (id: string) => void;
beforeEach(() => {
  listen.mockReset().mockImplementation(async (name, handler) => {
    expect(name).toBe('workspace://deleted');
    removeWorkspace = (workspaceId) => act(() => handler({ payload: { workspaceId } }));
    return vi.fn();
  });
  reports.mockReset().mockImplementation(async (query) => fixture(query));
  invoke.mockReset().mockImplementation(async (command, args) => {
    if (command === 'assistant_usage_workspaces') return [{ id: 'A', title: 'Alpha' }, { id: 'B', title: 'Beta' }];
    if (command === 'assistant_usage_report') return reports(args.query);
  });
});

const button = (name: string) => screen.getByRole('button', { name });
const select = (name: string) => screen.getByRole('combobox', { name });

describe('Usage', () => {
  it('lists registry titles and reads only the selected ID when names collide', async () => {
    const user = userEvent.setup();
    invoke.mockResolvedValueOnce([
      { id: 'A', title: 'New Workspace' },
      { id: 'B', title: 'New Workspace' },
      { id: 'C', title: 'Select workspace' },
      { id: 'D', title: 'New Workspace · A' },
      { id: 'E', title: 'New Workspace · A (2)' },
    ]);
    render(<MemoryRouter initialEntries={['/fleet']}><UsageSettings /></MemoryRouter>);
    await screen.findByText('Select a workspace.');
    expect(invoke.mock.calls).toEqual([['assistant_usage_workspaces']]);
    const picker = select('Workspace');
    expect(picker).toHaveDisplayValue('Select workspace');
    expect(within(picker).getByRole('option', { name: 'Select workspace · C' })).toHaveValue('C');
    expect(within(picker).getByRole('option', { name: 'New Workspace · B' })).toHaveValue('B');
    expect(within(picker).getByRole('option', { name: 'New Workspace · A' })).toHaveValue('D');
    expect(within(picker).getByRole('option', { name: 'New Workspace · A (2)' })).toHaveValue('E');
    const label = 'New Workspace · A (3)';
    await user.selectOptions(picker, label);
    expect(await screen.findByRole('table')).toHaveAccessibleName(/New Workspace · A \(3\)/);
    expect(screen.getByRole('status')).toHaveTextContent(label);
    reports.mockImplementationOnce(async (query) => {
      const report = fixture(query);
      return { ...report, groups: [{ key: ['A'], label: 'New Workspace', counts: report.counts }] };
    });
    await user.selectOptions(select('Group by'), 'workspace');
    expect(await screen.findByRole('rowheader', { name: label })).toBeVisible();
    expect(reports.mock.calls.map(([query]) => query.workspaceIds)).toEqual([['A'], ['A']]);
    expect(invoke.mock.calls.map(([command]) => command)).toEqual([
      'assistant_usage_workspaces', 'assistant_usage_report', 'assistant_usage_report',
    ]);
  });

  it('drops the deleted Fleet selection and its labels without reloading unrelated workspaces', async () => {
    const user = userEvent.setup();
    render(<MemoryRouter initialEntries={['/fleet']}><UsageSettings /></MemoryRouter>);
    await screen.findByText('Select a workspace.');
    await user.selectOptions(select('Workspace'), 'A');
    await screen.findByRole('table');
    removeWorkspace('B');
    expect(screen.queryByRole('option', { name: 'Beta' })).toBeNull();
    expect(select('Workspace')).toHaveValue('A');
    expect(screen.getByRole('table')).toHaveTextContent('Parent');
    removeWorkspace('A');
    expect(select('Workspace')).toHaveValue('');
    expect(screen.queryByText(/Alpha/)).toBeNull();
    expect(screen.queryByText(/Parent/)).toBeNull();
    expect(screen.queryByText(/140/)).toBeNull();
    expect(reports).toHaveBeenCalledTimes(1);
    expect(invoke.mock.calls.filter(([name]) => name === 'assistant_usage_workspaces')).toHaveLength(1);
  });

  it('cancels a deleted workspace read and ignores its late success', async () => {
    const user = userEvent.setup();
    let finish = () => {};
    reports.mockImplementationOnce((query) => new Promise<UsageReport>((resolve) => {
      finish = () => resolve(fixture(query));
    }));
    render(<MemoryRouter initialEntries={['/fleet']}><UsageSettings /></MemoryRouter>);
    await screen.findByText('Select a workspace.');
    await user.selectOptions(select('Workspace'), 'A');
    removeWorkspace('A');
    expect(invoke).toHaveBeenCalledWith('assistant_cancel_usage_report', {
      requestId: reports.mock.calls[0]?.[0].requestId,
    });
    await act(async () => finish());
    expect(select('Workspace')).toHaveValue('');
    expect(screen.queryByRole('table')).toBeNull();
    expect(screen.queryByText(/Alpha/)).toBeNull();
    expect(reports).toHaveBeenCalledTimes(1);
  });

  it('excludes deletions that arrive while the initial workspace list is pending', async () => {
    let finish = () => {};
    invoke.mockImplementationOnce(() => new Promise((resolve) => {
      finish = () => resolve([{ id: 'A', title: 'Alpha' }, { id: 'B', title: 'Beta' }]);
    }));
    render(<MemoryRouter initialEntries={['/workspace/A']}><UsageSettings /></MemoryRouter>);
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('assistant_usage_workspaces'));
    removeWorkspace('A');
    await act(async () => finish());
    expect(select('Workspace')).toHaveValue('');
    expect(screen.queryByRole('option', { name: 'Alpha' })).toBeNull();
    expect(screen.getByRole('option', { name: 'Beta' })).toBeInTheDocument();
    expect(reports).not.toHaveBeenCalled();
  });

  it('only reads the selected workspace and resets task and model before switching', async () => {
    const user = userEvent.setup();
    render(<MemoryRouter initialEntries={['/fleet']}><UsageSettings /></MemoryRouter>);
    expect(await screen.findByText('Select a workspace.')).toBeVisible();
    expect(reports).not.toHaveBeenCalled();
    await user.selectOptions(select('Workspace'), 'A');
    const table = await screen.findByRole('table');
    expect(within(table).getByText('1 of 2')).toBeVisible();
    await user.selectOptions(select('Task'), 'Parent');
    await user.click(screen.getByRole('radio', { name: 'Including subtasks' }));
    await user.selectOptions(select('Model'), 'M');
    expect(reports).toHaveBeenLastCalledWith(expect.objectContaining({
      task: { ids: ['p'], descendants: true }, model: ['api', 'reported', 'M'],
    }));
    await user.selectOptions(select('Workspace'), 'B');
    expect(reports).toHaveBeenCalledTimes(5);
    expect(reports.mock.calls.at(-1)?.[0]).toEqual(expect.objectContaining({ workspaceIds: ['B'], task: undefined, model: undefined }));
  });

  it('commits custom UTC dates once and keeps the selected key outside the new options', async () => {
    const user = userEvent.setup();
    render(<MemoryRouter initialEntries={['/workspace/A']}><UsageSettings /></MemoryRouter>);
    await screen.findByRole('table');
    await user.selectOptions(select('Model'), 'M');
    await user.selectOptions(select('Time'), 'Custom');
    await user.clear(screen.getByLabelText('From (UTC)'));
    await user.type(screen.getByLabelText('From (UTC)'), '2026-12-02');
    await user.clear(screen.getByLabelText('To (UTC, inclusive)'));
    await user.type(screen.getByLabelText('To (UTC, inclusive)'), '2026-12-01');
    expect(button('Apply')).toBeDisabled();
    expect(screen.queryByRole('table')).toBeNull();
    await user.clear(screen.getByLabelText('To (UTC, inclusive)'));
    await user.type(screen.getByLabelText('To (UTC, inclusive)'), '2026-12-02');
    expect(reports).toHaveBeenCalledTimes(2);
    reports.mockImplementationOnce(async (query) => ({
      ...fixture(query), groups: [], options: { models: [], tasks: [], providers: [] },
      counts: { input: null, output: null, total: null, missing: '0', counted: '0' },
    }));
    await user.click(button('Apply'));
    expect(await screen.findByText('No usage recorded for these filters.')).toBeVisible();
    expect(select('Model')).toHaveDisplayValue(/outside available options/);
    expect(reports).toHaveBeenCalledTimes(3);
    expect(reports).toHaveBeenLastCalledWith(expect.objectContaining({
      fromMs: Date.UTC(2026, 11, 2), toMs: Date.UTC(2026, 11, 3), model: ['api', 'reported', 'M'],
    }));
  });

  it.each([
    ['timeout', 'The read timed out.'],
    ['upgradeRequired', 'Recorded by an older version of Clai.'],
  ])('shows a retryable %s failure', async (code, message) => {
    reports.mockRejectedValueOnce({ code });
    render(<MemoryRouter initialEntries={['/workspace/A']}><UsageSettings /></MemoryRouter>);
    expect(await screen.findByRole('alert')).toHaveTextContent(message);
    expect(button('Try again')).toBeEnabled();
  });

  it('includes the entire last supported UTC day', async () => {
    const user = userEvent.setup();
    render(<MemoryRouter initialEntries={['/workspace/A']}><UsageSettings /></MemoryRouter>);
    await screen.findByRole('table');
    await user.selectOptions(select('Time'), 'Custom');
    const end = screen.getByLabelText('To (UTC, inclusive)');
    await user.clear(end);
    await user.type(end, '9999-12-31');
    await user.click(button('Apply'));
    expect(reports).toHaveBeenLastCalledWith(expect.objectContaining({ toMs: 253402300800000 }));
  });

  it('hides prior range options during loading and after cancellation while retaining the selected key', async () => {
    const user = userEvent.setup();
    render(<MemoryRouter initialEntries={['/workspace/A']}><UsageSettings /></MemoryRouter>);
    await screen.findByRole('table');
    await user.selectOptions(select('Model'), 'M');
    expect(select('Model')).toHaveDisplayValue('M');
    expect(screen.getByRole('option', { name: 'Parent' })).toBeInTheDocument();

    reports.mockImplementationOnce(() => new Promise<UsageReport>(() => {}));
    await user.selectOptions(select('Time'), 'Today');
    expect(screen.queryByRole('option', { name: 'Parent' })).toBeNull();
    expect(select('Model')).toHaveDisplayValue(/outside available options/);
    await user.click(button('Cancel'));
    expect(screen.queryByRole('option', { name: 'Parent' })).toBeNull();
    expect(select('Model')).toHaveValue(JSON.stringify(['api', 'reported', 'M']));
    expect(select('Model')).toHaveDisplayValue(/outside available options/);
  });

  it('cancels the outstanding read and ignores its late failure after retry', async () => {
    const user = userEvent.setup();
    let rejectRead: (error: unknown) => void = () => {};
    reports.mockImplementationOnce(() => new Promise<UsageReport>((_, reject) => { rejectRead = reject; }));
    render(<MemoryRouter initialEntries={['/workspace/A']}><UsageSettings /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Cancel' }));
    expect(invoke).toHaveBeenCalledWith('assistant_cancel_usage_report', { requestId: reports.mock.calls[0]?.[0].requestId });
    expect(button('Load usage')).toHaveFocus();
    await user.click(button('Load usage'));
    await screen.findByRole('table');
    await act(async () => rejectRead({ code: 'unavailable' }));
    expect(screen.queryByRole('alert')).toBeNull();
    expect(button('Refresh')).toHaveFocus();
  });

  it('keeps exact lifetime counts available from the keyboard without another read', async () => {
    const user = userEvent.setup();
    reports.mockImplementationOnce(async (query) => {
      const report = fixture(query);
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
    expect(reports).toHaveBeenCalledTimes(1);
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
    expect(reports).toHaveBeenCalledTimes(1);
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
    rerender(view());
    expect(reports).toHaveBeenCalledTimes(1);
    expect(reports).toHaveBeenCalledWith({ requestId: expect.any(String), workspaceIds: ['A'],
      view: 'taskLifetime', task: { ids: ['p'], descendants: false } });
    reports.mockImplementationOnce(async (query) => ({
      ...fixture(query), chat: null, summaries: null, chatMissing: '2',
      counts: { total: null, input: null, output: null, counted: '0', missing: '2',
        gaps: { unsupported: '1', partial: '1' }, partialInput: { value: '19', reporters: '1' } },
    }));
    await user.click(screen.getByRole('radio', { name: '+ Subtasks' }));
    expect(screen.getByText('Not reported', { selector: '[aria-hidden] > span' })).toBeVisible();
    expect(screen.getByText('Gaps')).toBeVisible();
    expect(screen.getByRole('status')).toHaveTextContent('Not reported tokens');
    expect(screen.getByRole('status')).toHaveTextContent('1 unsupported · 1 partial (input 19 from 1)');
    reports.mockImplementationOnce(async (query) => ({
      ...fixture(query), chat: '0', summaries: null, chatMissing: '1',
      counts: { total: '0', input: '0', output: '0', counted: '1', missing: '1', gaps: { absent: '1' } },
    }));
    await user.click(button('Refresh'));
    expect(screen.getByText('↑ 0')).toBeVisible();
    expect(screen.getByRole('status')).toHaveTextContent('0+');
    expect(reports).toHaveBeenCalledTimes(3);
    expect(reports).toHaveBeenLastCalledWith(expect.objectContaining({ task: { ids: ['p'], descendants: true } }));
  });
});
