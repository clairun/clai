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
    if (cmd === 'workspace_preview_schedule') return Promise.resolve([Date.now() + 3_600_000]);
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
    expect(await screen.findByText('in 1h')).toBeInTheDocument();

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

    const runs = (await screen.findAllByRole('listitem')).map((run) => run.textContent);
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

    it('saves UTC when it is typed on a host in another timezone', async () => {
      const { ref, user } = renderSchedule(MADRID_CRON);
      await user.clear(timezone());
      await user.type(timezone(), 'UTC');
      expect(screen.getByRole('button', { name: 'Use system timezone (Europe/Madrid)' })).toBeEnabled();
      await expectSaved(ref, { type: 'cron', expression: '0 9 * * *', timezone: 'UTC' });
    });

    it.each([
      ['the webview timezone', 'America/New_York', 'America/New_York'],
      ['UTC when the webview has none', '', 'UTC'],
    ])('falls back to %s when the lookup fails', async (_name, webviewZone, expected) => {
      const options = new Intl.DateTimeFormat().resolvedOptions();
      const spy = vi.spyOn(Intl.DateTimeFormat.prototype, 'resolvedOptions')
        .mockReturnValue({ ...options, timeZone: webviewZone });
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
});
