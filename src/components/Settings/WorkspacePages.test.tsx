import { beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createRef, type ComponentProps } from 'react';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('../../workspace/client', () => ({
  listWorkspaces: vi.fn(),
  setRefusesWorkspaceWork: vi.fn(),
  setWorkspaceServiceDescription: vi.fn(),
  setWorkspaceTitle: vi.fn(),
  setWorkspacesConnected: vi.fn(),
}));

import { invoke } from '@tauri-apps/api/core';
import { GeneralPage, SchedulePage } from './WorkspacePages';
import { useListedWorkspaces } from '../../test/useListedWorkspaces';
import {
  listWorkspaces,
  setRefusesWorkspaceWork,
  setWorkspaceServiceDescription,
  setWorkspaceTitle,
  setWorkspacesConnected,
} from '../../workspace/client';
import type { SectionHandle } from './sectionHandle';
import type { WorkspaceDetails, WorkspaceListEntry } from '../../generated/bindings';
import { useFleetActivityStore } from '../../stores/fleetActivityStore';

const mockInvoke = vi.mocked(invoke);

const DETAILS = {
  workspaceId: 'ws-1',
  title: 'Backend',
  rootPath: '/home/u/backend',
  scheduleEnabled: false,
  schedulePaused: false,
  scheduleKind: null,
} as unknown as WorkspaceDetails;

const General = (props: Omit<ComponentProps<typeof GeneralPage>, 'workspaceList'>) => (
  <GeneralPage {...props} workspaceList={useListedWorkspaces(listWorkspaces)} />
);

const submit = async (ref: React.RefObject<SectionHandle | null>) => {
  let result: { ok: boolean; error?: string } | undefined;
  await act(async () => { result = await ref.current!.submit(); });
  return result;
};

let saved: WorkspaceListEntry;

beforeEach(() => {
  vi.mocked(setWorkspaceTitle).mockReset();
  vi.mocked(setWorkspaceServiceDescription).mockReset();
  vi.mocked(setRefusesWorkspaceWork).mockReset();
  vi.mocked(setWorkspacesConnected).mockReset();
  saved = { id: 'ws-1', title: 'Backend', serviceDescription: 'Reviews PRs.', connectedWorkspaceIds: [], refusesWorkspaceWork: false } as unknown as WorkspaceListEntry;
  vi.mocked(listWorkspaces).mockReset().mockImplementation(async () => [saved]);
  vi.mocked(setWorkspaceServiceDescription).mockImplementation(async (_id, serviceDescription) => {
    saved = { ...saved, serviceDescription };
  });
  useFleetActivityStore.setState({ runNowSkipped: [] });
  mockInvoke.mockReset();
  mockInvoke.mockImplementation((cmd: string) => {
    if (cmd === 'workspace_host_timezone') return Promise.resolve('Europe/Madrid');
    if (cmd === 'workspace_preview_schedule') return Promise.resolve([Date.now() + 5_400_000]);
    return Promise.resolve(null);
  });
});

describe('GeneralPage', () => {
  it('treats a launcher failure as a saved rename and shows its warning', async () => {
    const warning = 'Workspace title was saved, but its app launcher could not be updated: permission denied';
    vi.mocked(setWorkspaceTitle).mockResolvedValue(warning);
    const ref = createRef<SectionHandle>();
    render(<General ref={ref} workspaceId="ws-1" details={DETAILS} saving={false} />);

    await userEvent.clear(screen.getByLabelText(/Title/));
    await userEvent.type(screen.getByLabelText(/Title/), 'Renamed');
    expect(await submit(ref)).toEqual({ ok: true, warning });
    expect(screen.getByRole('alert')).toHaveTextContent(warning);
  });

  it('shows where the workspace lives and rejects an empty title', async () => {
    const user = userEvent.setup();
    const ref = createRef<SectionHandle>();
    render(<General ref={ref} workspaceId="ws-1" details={DETAILS} saving={false} />);
    expect(screen.getByText('/home/u/backend')).toBeInTheDocument();

    await user.clear(screen.getByLabelText(/Title/));
    let verdict: { ok: boolean; error?: string } | undefined;
    act(() => { verdict = ref.current!.validate(); });

    expect(verdict).toEqual({ ok: false, error: 'Workspace title cannot be empty.' });
    expect(screen.getByLabelText(/Title/)).toHaveAttribute('aria-invalid', 'true');
  });

  const description = () => screen.getByLabelText('Service description');
  const renderGeneral = async () => {
    const ref = createRef<SectionHandle>();
    const onDirtyChange = vi.fn();
    render(<General ref={ref} workspaceId="ws-1" details={DETAILS} saving={false} onDirtyChange={onDirtyChange} />);
    await waitFor(() => expect(description()).toHaveValue('Reviews PRs.'));
    return { ref, onDirtyChange, user: userEvent.setup() };
  };

  it('saves only the title and the description, and the description on one line', async () => {
    const { ref, onDirtyChange, user } = await renderGeneral();
    expect(onDirtyChange).not.toHaveBeenCalledWith(true);

    await user.type(description(), '{Enter}Send a PR number. ');
    expect(onDirtyChange).toHaveBeenLastCalledWith(true);
    expect(await submit(ref)).toEqual({ ok: true });

    expect(vi.mocked(setWorkspaceServiceDescription).mock.calls).toEqual([['ws-1', 'Reviews PRs. Send a PR number.']]);
    expect(description()).toHaveValue('Reviews PRs. Send a PR number.');
    expect(onDirtyChange).toHaveBeenLastCalledWith(false);
    // The title did not change, and the panel is no part of Save.
    expect(setWorkspaceTitle).not.toHaveBeenCalled();
    expect(setRefusesWorkspaceWork).not.toHaveBeenCalled();
    expect(setWorkspacesConnected).not.toHaveBeenCalled();
  });

  it('checks the title only when it was edited, as a fork can inherit one over the limit', async () => {
    const ref = createRef<SectionHandle>();
    render(<General ref={ref} workspaceId="ws-1" details={{ ...DETAILS, title: 'x'.repeat(110) }} saving={false} />);
    await waitFor(() => expect(description()).toHaveValue('Reviews PRs.'));
    const validate = () => {
      let verdict: { ok: boolean; error?: string } | undefined;
      act(() => { verdict = ref.current!.validate(); });
      return verdict;
    };
    await userEvent.type(description(), ' More.');
    expect(validate()).toEqual({ ok: true });
    expect(await submit(ref)).toEqual({ ok: true });
    expect(setWorkspaceServiceDescription).toHaveBeenCalledWith('ws-1', 'Reviews PRs. More.');
    expect(setWorkspaceTitle).not.toHaveBeenCalled();

    await userEvent.type(screen.getByLabelText(/Title/), '{Backspace}');
    expect(validate()).toEqual({ ok: false, error: 'Workspace title must be 100 characters or less.' });
  });

  it('shows why a description was refused, keeps the draft and saves nothing', async () => {
    const refusal = 'The service description can have at most 300 characters.';
    vi.mocked(setWorkspaceServiceDescription).mockRejectedValueOnce(refusal).mockRejectedValueOnce(refusal);
    const { ref, onDirtyChange, user } = await renderGeneral();
    await user.type(screen.getByLabelText(/Title/), ' API');
    await user.type(description(), ' More.');

    expect(await submit(ref)).toEqual({ ok: false, error: refusal });
    expect(screen.getByRole('alert')).toHaveTextContent(refusal);
    expect(description()).toHaveValue('Reviews PRs. More.');
    expect(description()).toHaveAttribute('aria-invalid', 'true');
    expect(setWorkspaceTitle).not.toHaveBeenCalled();
    expect(onDirtyChange).toHaveBeenLastCalledWith(true);

    await user.type(description(), '{Backspace}');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(description()).toHaveAttribute('aria-invalid', 'false');

    // It also goes when the same text is saved on another try.
    expect(await submit(ref)).toEqual({ ok: false, error: refusal });
    expect(screen.getByRole('alert')).toHaveTextContent(refusal);
    expect(await submit(ref)).toMatchObject({ ok: true });
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('shows the saved description as saved when the title save then fails', async () => {
    vi.mocked(setWorkspaceTitle).mockRejectedValue('disk full');
    const { ref, onDirtyChange, user } = await renderGeneral();
    await user.type(screen.getByLabelText(/Title/), ' API');
    await user.type(description(), ' More.');

    expect(await submit(ref)).toEqual({ ok: false, error: 'disk full' });
    expect(description()).toHaveValue('Reviews PRs. More.');
    expect(description()).toHaveAttribute('aria-invalid', 'false');
    // Only the title is still unsaved.
    await user.clear(screen.getByLabelText(/Title/));
    await user.type(screen.getByLabelText(/Title/), 'Backend');
    expect(onDirtyChange).toHaveBeenLastCalledWith(false);
  });

  it('keeps an unsaved title and description while the panel is used', async () => {
    const { onDirtyChange, user } = await renderGeneral();
    await user.type(screen.getByLabelText(/Title/), ' API');
    await user.type(description(), ' More.');

    // The re-read after the change also brings what others changed.
    saved = { ...saved, refusesWorkspaceWork: true, serviceDescription: 'Changed elsewhere.' };
    await user.click(screen.getByRole('switch', { name: 'Accept work from other workspaces' }));
    await waitFor(() => expect(screen.getByRole('switch')).not.toBeChecked());

    expect(setRefusesWorkspaceWork).toHaveBeenCalledWith('ws-1', true);
    expect(screen.getByLabelText(/Title/)).toHaveValue('Backend API');
    expect(description()).toHaveValue('Reviews PRs. More.');
    expect(onDirtyChange).toHaveBeenLastCalledWith(true);
    expect(setWorkspaceServiceDescription).not.toHaveBeenCalled();
  });

  it('cannot overwrite a description it could not read', async () => {
    vi.mocked(listWorkspaces).mockRejectedValue('no database');
    render(<General ref={createRef()} workspaceId="ws-1" details={DETAILS} saving={false} />);
    expect(await screen.findByRole('alert')).toHaveTextContent('no database');
    expect(description()).toBeDisabled();
  });
});

describe('SchedulePage', () => {
  it('shows skipped run feedback beside the Run now control and clears it on retry', async () => {
    useFleetActivityStore.setState({ runNowSkipped: ['ws-1'] });
    render(<SchedulePage ref={createRef()} workspaceId="ws-1" details={{ ...DETAILS, scheduleEnabled: true } as WorkspaceDetails} saving={false} />);
    expect(screen.getByRole('status')).toHaveTextContent('Run now skipped: session busy');
    await userEvent.click(screen.getByRole('button', { name: 'Run now' }));
    expect(screen.queryByRole('status')).not.toBeInTheDocument();
  });

  it('saves an interval schedule once it is switched on', async () => {
    const user = userEvent.setup();
    const ref = createRef<SectionHandle>();
    const onDirtyChange = vi.fn();
    render(<SchedulePage ref={ref} workspaceId="ws-1" details={DETAILS} saving={false} onDirtyChange={onDirtyChange} />);

    await user.click(screen.getByRole('switch', { name: 'Run on a recurring schedule' }));
    expect(onDirtyChange).toHaveBeenLastCalledWith(true);

    expect(await submit(ref)).toEqual({ ok: true });
    expect(mockInvoke).toHaveBeenCalledWith('workspace_set_schedule', {
      workspaceId: 'ws-1',
      kind: { type: 'interval', intervalMinutes: 30 },
    });
  });

  it('switches to cron in the host timezone, previews the next runs and validates the expression', async () => {
    const user = userEvent.setup();
    const ref = createRef<SectionHandle>();
    render(<SchedulePage ref={ref} workspaceId="ws-1" details={{ ...DETAILS, scheduleEnabled: true } as WorkspaceDetails} saving={false} />);

    await user.click(screen.getByRole('button', { name: 'Cron' }));
    expect(screen.getByRole('button', { name: 'Cron' })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByLabelText('Timezone')).toHaveValue('Europe/Madrid');
    await user.click(screen.getByRole('button', { name: 'Weekdays 9am' }));
    expect(screen.getByLabelText('Cron expression')).toHaveValue('0 9 * * 1-5');
    expect(await screen.findByText('in 1 h')).toBeInTheDocument();

    await user.clear(screen.getByLabelText('Cron expression'));
    let verdict: { ok: boolean; error?: string } | undefined;
    act(() => { verdict = ref.current!.validate(); });
    expect(verdict).toEqual({ ok: false, error: 'Cron expression is required.' });
    expect(screen.getByRole('alert')).toHaveTextContent('Cron expression is required.');
  });

  it('explains the optional seconds field under the cron input', () => {
    const details = {
      ...DETAILS,
      scheduleEnabled: true,
      scheduleKind: { type: 'cron', expression: '0 9 * * *', timezone: 'Europe/Madrid' },
    } as WorkspaceDetails;
    render(<SchedulePage ref={createRef()} workspaceId="ws-1" details={details} saving={false} />);

    expect(screen.getByText(
      '[second ·] minute · hour · day of month · month · day of week. Seconds: 0, 15, 30, 45 or */15.'
    )).toBeInTheDocument();
  });

  it('shows seconds only for previewed runs that are off the whole minute', async () => {
    const onMinute = new Date(2099, 0, 5, 9, 0, 0).getTime();
    mockInvoke.mockImplementation((cmd: string) => Promise.resolve(
      cmd === 'workspace_preview_schedule' ? [onMinute, onMinute + 15_000, onMinute + 30_000] : null
    ));
    const details = {
      ...DETAILS,
      scheduleEnabled: true,
      scheduleKind: { type: 'cron', expression: '*/15 * * * * *', timezone: 'Europe/Madrid' },
    } as WorkspaceDetails;
    render(<SchedulePage ref={createRef()} workspaceId="ws-1" details={details} saving={false} />);

    const runs = (await screen.findAllByRole('listitem')).map((run) => run.firstElementChild?.textContent);
    expect(runs).toHaveLength(3);
    expect(runs[0]).toBe(new Date(onMinute).toLocaleString(undefined, {
      year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit',
    }));
    expect(runs[1]).toMatch(/00.15\b/);
    expect(runs[2]).toMatch(/00.30\b/);
  });

  it('pauses at once, without going through the save bar', async () => {
    const user = userEvent.setup();
    const onDetailsRefresh = vi.fn();
    const onDirtyChange = vi.fn();
    render(
      <SchedulePage
        ref={createRef()}
        workspaceId="ws-1"
        details={{ ...DETAILS, scheduleEnabled: true, scheduleKind: { type: 'interval', intervalMinutes: 60 } } as WorkspaceDetails}
        saving={false}
        onDirtyChange={onDirtyChange}
        onDetailsRefresh={onDetailsRefresh}
      />
    );
    expect(screen.getByText('Running')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Pause' }));

    expect(mockInvoke).toHaveBeenCalledWith('workspace_set_schedule_paused', { workspaceId: 'ws-1', paused: true });
    expect(onDetailsRefresh).toHaveBeenCalledTimes(1);
    expect(onDirtyChange).not.toHaveBeenCalledWith(true);
  });
  it('keeps an unsaved edit when details are re-fetched with the same schedule', async () => {
    const user = userEvent.setup();
    const ref = createRef<SectionHandle>();
    const onDirtyChange = vi.fn();
    const onDetailsRefresh = vi.fn();
    const saved = (extra: Partial<WorkspaceDetails> = {}) => ({
      ...DETAILS,
      scheduleEnabled: true,
      scheduleKind: { type: 'cron', expression: '0 9 * * *', timezone: 'Europe/Madrid' },
      ...extra,
    }) as WorkspaceDetails;
    const page = (details: WorkspaceDetails) => (
      <SchedulePage ref={ref} workspaceId="ws-1" details={details} saving={false}
        onDirtyChange={onDirtyChange} onDetailsRefresh={onDetailsRefresh} />
    );
    const { rerender } = render(page(saved()));

    const input = screen.getByLabelText('Cron expression');
    await user.clear(input);
    await user.type(input, '0 10 * * *');
    expect(onDirtyChange).toHaveBeenLastCalledWith(true);

    // The 5 s poll: same values, new object.
    await act(async () => { rerender(page(saved())); });
    expect(screen.getByLabelText('Cron expression')).toHaveValue('0 10 * * *');

    // Pause refreshes details with only the paused flag changed.
    await user.click(screen.getByRole('button', { name: 'Pause' }));
    expect(onDetailsRefresh).toHaveBeenCalledTimes(1);
    await act(async () => { rerender(page(saved({ schedulePaused: true }))); });
    expect(screen.getByLabelText('Cron expression')).toHaveValue('0 10 * * *');
    expect(onDirtyChange).toHaveBeenLastCalledWith(true);
  });

  describe('host timezone', () => {
    const cronButton = () => screen.getByRole('button', { name: 'Cron' });
    const timezone = () => screen.getByLabelText('Timezone');
    const useSystemTimezone = () => screen.queryByRole('button', { name: /Use system timezone/ });
    const INTERVAL = { ...DETAILS, scheduleEnabled: true } as WorkspaceDetails;
    const MADRID_CRON = {
      ...INTERVAL,
      scheduleKind: { type: 'cron', expression: '0 9 * * *', timezone: 'Europe/Madrid' },
    } as WorkspaceDetails;

    const answerHostTimezone = (answer: () => Promise<unknown>) => {
      const others = mockInvoke.getMockImplementation()!;
      mockInvoke.mockImplementation((cmd, args) => (cmd === 'workspace_host_timezone' ? answer() : others(cmd, args)));
    };
    const holdHostTimezone = () => {
      let resolve!: (tz: string) => void;
      const answer = new Promise<string>((r) => { resolve = r; });
      answerHostTimezone(() => answer);
      return (tz: string) => act(async () => { resolve(tz); });
    };
    const renderSchedule = (details: WorkspaceDetails) => {
      const ref = createRef<SectionHandle>();
      const onDirtyChange = vi.fn();
      render(<SchedulePage ref={ref} workspaceId="ws-1" details={details} saving={false} onDirtyChange={onDirtyChange} />);
      return { ref, onDirtyChange, user: userEvent.setup() };
    };
    const expectSaved = async (ref: React.RefObject<SectionHandle | null>, kind: unknown) => {
      expect(await submit(ref)).toEqual({ ok: true });
      expect(mockInvoke).toHaveBeenLastCalledWith('workspace_set_schedule', { workspaceId: 'ws-1', kind });
    };

    it('offers Cron only once the host timezone is known, and saves in that timezone', async () => {
      const reply = holdHostTimezone();
      const { ref, user } = renderSchedule(INTERVAL);
      expect(cronButton()).toBeDisabled();
      await user.click(cronButton());

      await reply('Europe/Madrid');
      await user.click(cronButton());
      expect(timezone()).toHaveValue('Europe/Madrid');
      await user.click(screen.getByRole('button', { name: 'Daily 9am' }));

      const kind = { type: 'cron', expression: '0 9 * * *', timezone: 'Europe/Madrid' };
      expect(mockInvoke).toHaveBeenLastCalledWith('workspace_preview_schedule', { kind, count: 3 });
      await expectSaved(ref, kind);
    });

    it('leaves a saved cron schedule editable and unchanged while the host timezone is looked up', async () => {
      const reply = holdHostTimezone();
      const { onDirtyChange } = renderSchedule(MADRID_CRON);
      expect(useSystemTimezone()).not.toBeInTheDocument();
      expect(cronButton()).toBeEnabled();
      expect(timezone()).toBeEnabled();
      expect(screen.getByLabelText('Cron expression')).toBeEnabled();

      await reply('Europe/Madrid');
      expect(timezone()).toHaveValue('Europe/Madrid');
      expect(useSystemTimezone()).not.toBeInTheDocument();
      expect(onDirtyChange).not.toHaveBeenCalledWith(true);
    });

    it('keeps and saves edits made to a cron schedule before the host timezone is known', async () => {
      const reply = holdHostTimezone();
      const { ref, user } = renderSchedule(MADRID_CRON);
      await user.clear(timezone());
      await user.type(timezone(), 'America/New_York');
      await user.click(screen.getByRole('button', { name: 'Weekdays 9am' }));
      const kind = { type: 'cron', expression: '0 9 * * 1-5', timezone: 'America/New_York' };
      await expectSaved(ref, kind);

      await reply('Europe/Madrid');
      expect(timezone()).toHaveValue('America/New_York');
      expect(screen.getByRole('button', { name: 'Use system timezone (Europe/Madrid)' })).toBeEnabled();
      await expectSaved(ref, kind);
    });

    it('keeps and saves UTC typed before a host in another timezone answers', async () => {
      const reply = holdHostTimezone();
      const { ref, user } = renderSchedule(MADRID_CRON);
      await user.clear(timezone());
      await user.type(timezone(), 'UTC');

      await reply('Europe/Madrid');
      expect(timezone()).toHaveValue('UTC');
      expect(screen.getByRole('button', { name: 'Use system timezone (Europe/Madrid)' })).toBeEnabled();
      await expectSaved(ref, { type: 'cron', expression: '0 9 * * *', timezone: 'UTC' });
    });

    it.each([
      ['the webview timezone', () => 'America/New_York', 'America/New_York'],
      ['UTC when the webview has none', () => '', 'UTC'],
      ['UTC when the webview cannot be asked', () => { throw new Error('no Intl'); }, 'UTC'],
    ])('falls back to %s when the lookup fails', async (_name, webviewZone, expected) => {
      const options = new Intl.DateTimeFormat().resolvedOptions();
      const spy = vi.spyOn(Intl.DateTimeFormat.prototype, 'resolvedOptions')
        .mockImplementation(() => ({ ...options, timeZone: webviewZone() }));
      onTestFinished(() => spy.mockRestore());
      answerHostTimezone(() => Promise.reject(new Error('unavailable')));
      const { user } = renderSchedule(INTERVAL);

      await waitFor(() => expect(cronButton()).toBeEnabled());
      await user.click(cronButton());
      expect(timezone()).toHaveValue(expected);
    });

    it.each([['UTC'], [''], [null]])('uses UTC when the host answers %j', async (answer) => {
      answerHostTimezone(() => Promise.resolve(answer));
      const { user } = renderSchedule(INTERVAL);

      await waitFor(() => expect(cronButton()).toBeEnabled());
      await user.click(cronButton());
      expect(timezone()).toHaveValue('UTC');
      expect(useSystemTimezone()).not.toBeInTheDocument();
    });
  });

  const INVALID = 'Invalid cron expression: `2026` is not a valid day of the week (0-7 or Sun-Sat).';

  it.each([false, true])('says why an invalid schedule cannot run and keeps its buttons (paused: %s)', async (schedulePaused) => {
    const details = {
      ...DETAILS,
      scheduleEnabled: true,
      schedulePaused,
      scheduleKind: { type: 'cron', expression: '0 9 * * * 2026', timezone: 'UTC' },
      scheduleError: INVALID,
    } as WorkspaceDetails;
    await act(async () => {
      render(<SchedulePage ref={createRef()} workspaceId="ws-1" details={details} saving={false} />);
    });

    expect(screen.getByText('Invalid schedule')).toBeInTheDocument();
    expect(screen.getByText(
      'No next run can be planned. Correct the schedule and save. If a run was already scheduled, it may still start once.'
    )).toBeInTheDocument();
    expect(screen.getByText(INVALID)).toBeInTheDocument();
    expect(screen.queryByText('Running')).toBeNull();
    expect(screen.queryByText('Paused')).toBeNull();
    expect(screen.queryAllByRole('button', { name: 'Run now' })).toHaveLength(schedulePaused ? 0 : 1);
    expect(screen.getByRole('button', { name: schedulePaused ? 'Resume' : 'Pause' })).toBeEnabled();
  });

  describe('next runs as time passes', () => {
    const NOW = Date.UTC(2026, 5, 1, 9, 0, 0);

    // `answer` stands in for the backend, called at each fetch.
    const renderPreview = async (answer: () => number[]) => {
      vi.useFakeTimers({ now: NOW });
      onTestFinished(() => { vi.useRealTimers(); });
      mockInvoke.mockImplementation(async (cmd: string) => (cmd === 'workspace_preview_schedule' ? answer() : null));
      const details = {
        ...DETAILS,
        scheduleEnabled: true,
        scheduleKind: { type: 'cron', expression: '*/15 * * * * *', timezone: 'UTC' },
      } as WorkspaceDetails;
      let view!: ReturnType<typeof render>;
      await act(async () => {
        view = render(<SchedulePage ref={createRef()} workspaceId="ws-1" details={details} saving={false} />);
      });
      // The page previews more than once while it opens; the tests count from here.
      mockInvoke.mockClear();
      return view;
    };
    const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
    const fetches = () => mockInvoke.mock.calls.filter(([cmd]) => cmd === 'workspace_preview_schedule').length;
    const relativeTimes = () => screen.getAllByRole('listitem').map((run) => run.lastElementChild?.textContent);

    it('counts in seconds, then fetches again when the first run passes', async () => {
      const runs = [20_000, 80_000, 140_000, 200_000].map((offset) => NOW + offset);
      await renderPreview(() => runs.filter((ms) => ms > Date.now()).slice(0, 3));
      expect(relativeTimes()).toEqual(['in 20 s', 'in 1 min', 'in 2 min']);

      await advance(19_999);
      expect(fetches()).toBe(0);
      await advance(1);
      expect(fetches()).toBe(1);
      expect(relativeTimes()).toEqual(['in 1 min', 'in 2 min', 'in 3 min']);

      // The new list has its own timer.
      await advance(60_000);
      expect(fetches()).toBe(2);
      expect(relativeTimes()).toEqual(['in 1 min', 'in 2 min']);
    });

    it.each([
      ['an error', () => { throw 'Invalid cron expression'; }],
      ['no runs', () => []],
    ])('stops fetching after %s', async (_result, later) => {
      await renderPreview(() => (Date.now() < NOW + 20_000 ? [NOW + 20_000] : later()));
      await advance(20_000);
      expect(fetches()).toBe(1);
      expect(screen.queryByRole('listitem')).toBeNull();
      await advance(3_600_000);
      expect(fetches()).toBe(1);
    });

    it('does not fetch in a tight loop when the first run is already past', async () => {
      await renderPreview(() => [NOW - 1]);
      expect(relativeTimes()).toEqual(['due now']);
      await advance(3000);
      expect(fetches()).toBe(3);
    });

    it('waits for a run further away than a timer can be set', async () => {
      await renderPreview(() => [NOW + 45 * 86_400_000]);
      expect(relativeTimes()).toEqual(['in 45 d']);
      await advance(60_000);
      expect(fetches()).toBe(0);
    });

    it('drops the timer when the draft changes or the page closes', async () => {
      const { unmount } = await renderPreview(() => [NOW + 20_000]);
      await act(async () => { screen.getByRole('button', { name: 'Hourly' }).click(); });
      expect(fetches()).toBe(1);
      expect(vi.getTimerCount()).toBe(1);
      unmount();
      expect(vi.getTimerCount()).toBe(0);
    });
  });
});
