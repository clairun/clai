import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useEffect, useState } from 'react';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn().mockResolvedValue(null) }));
vi.mock('../../api/client', () => ({
  getMcpServers: vi.fn().mockResolvedValue([]),
  getSkills: vi.fn().mockResolvedValue([]),
  workspaceAgentDefaultExecution: vi.fn().mockResolvedValue(null),
  workspaceCreateAgent: vi.fn().mockResolvedValue({ id: 'agent-new' }),
  workspaceUpdateAgent: vi.fn().mockResolvedValue(undefined),
}));
vi.mock('../../assistant', () => ({
  assistantClient: { listProviderConnections: vi.fn().mockResolvedValue([]) },
}));
vi.mock('../../workspace/client', () => ({
  setWorkspaceTitle: vi.fn(),
  setWorkspaceServiceDescription: vi.fn(),
}));
// The sections have their own tests; here they are stubs that keep the page
// contract (a handle, dirty on input) so what is under test is the shell.
vi.mock('./WorkspaceTeamSettings', async () => {
  const { useImperativeHandle } = await import('react');
  const DraftPage = ({ ref, onDirtyChange, label }: PageStubProps & { label: string }) => {
    useImperativeHandle(ref, () => ({ validate: () => ({ ok: true }), submit: async () => ({ ok: true }) }));
    return <input aria-label={label} onChange={() => onDirtyChange?.(true)} />;
  };
  return {
    TeamPolicySection: (props: PageStubProps) => <DraftPage {...props} label="Team context" />,
    AssignmentSection: ({ agentId, onUnassigned, ...props }: PageStubProps & {
      agentId?: string;
      onUnassigned?: (id: string) => void;
    }) => (
      <>
        <DraftPage {...props} label="Assignment context" />
        <button type="button" onClick={() => onUnassigned?.(agentId!)}>Remove from crew</button>
      </>
    ),
  };
});
// Same contract as the real form: no agentId means Save creates one, and
// "Open a source" enters an inner level that `back()` leaves.
vi.mock('./AgentBehaviorForm', async () => {
  const { useImperativeHandle, useState } = await import('react');
  const api = await import('../../api/client');
  return {
    AgentBehaviorForm: ({ ref, agentId, saving, onDirtyChange, deps }: PageStubProps & { agentId: string | null; deps: { mcpServers: { name: string }[]; providerConnections: { name: string }[] } }) => {
      const [inner, setInner] = useState(false);
      useImperativeHandle(ref, () => ({
        validate: () => ({ ok: true }),
        submit: async () => {
          if (!agentId) return { ok: true, createdId: (await api.workspaceCreateAgent({} as never)).id };
          await api.workspaceUpdateAgent({ agentId } as never);
          onDirtyChange?.(false);
          return { ok: true };
        },
        back: () => {
          if (!inner) return false;
          setInner(false);
          return true;
        },
      }));
      return (
        <>
          {inner ? <p>Inside a source</p> : <button type="button" onClick={() => setInner(true)}>Open a source</button>}
          <input type="search" aria-label="Search skills" defaultValue="rust" />
          <input aria-label="Agent name" disabled={saving} onChange={() => onDirtyChange?.(true)} />
          <output data-testid="agent-deps">{deps.mcpServers.map((item) => item.name).join(",")} | {deps.providerConnections.map((item) => item.name).join(",")}</output>
        </>
      );
    },
  };
});
// The global modal's tabs are heavy modules this test does not exercise; the
// modal shell itself is real, because its overlay is what stacks.
vi.mock('./AssistantProviderSettings', () => ({ default: () => <div /> }));
vi.mock('./McpServersSettings', () => ({ default: () => <div /> }));
vi.mock('./SkillsSettings', () => ({ default: () => <div /> }));
vi.mock('./AppearanceSettings', () => ({ default: () => <div /> }));
vi.mock('./ApplicationsSettings', () => ({ default: () => <div /> }));
vi.mock('./AboutSettings', () => ({ default: () => <div /> }));
vi.mock('./AgentLibrarySettings', () => ({ default: () => <div data-testid="library" /> }));

import WorkspaceSettingsModal from './WorkspaceSettingsModal';
import SettingsModal, { TABS } from './SettingsModal';
import { OPEN_GLOBAL_SETTINGS_EVENT, openGlobalSettings } from '../../utils/globalSettings';
import type { WorkspaceDetails, WorkspaceListEntry } from '../../generated/bindings';
import type { SectionHandle } from './sectionHandle';
import { invoke } from '@tauri-apps/api/core';
import { setWorkspaceServiceDescription, setWorkspaceTitle } from '../../workspace/client';
import { getMcpServers, workspaceCreateAgent, workspaceUpdateAgent } from '../../api/client';
import { assistantClient } from '../../assistant';

interface PageStubProps {
  ref?: React.Ref<SectionHandle>;
  saving?: boolean;
  onDirtyChange?: (isDirty: boolean) => void;
}

const NO_WORKSPACES = { workspaces: [], workspacesError: '', loadWorkspaces: async () => {} };

const DETAILS = {
  workspaceId: 'ws-1',
  title: 'Backend',
  assignedAgents: [],
  defaultWorkspaceAgentId: 'agent-main',
  scheduleEnabled: false,
} as unknown as WorkspaceDetails;

/**
 * The FleetLayout arrangement: the workspace modal open, and the global
 * Settings modal opened over it by the same event a crew-member link fires.
 */
const renderStack = () => {
  const onClose = vi.fn();
  const onGlobalClose = vi.fn();

  const Host = () => {
    const [globalOpen, setGlobalOpen] = useState(false);
    useEffect(() => {
      const open = () => setGlobalOpen(true);
      window.addEventListener(OPEN_GLOBAL_SETTINGS_EVENT, open);
      return () => window.removeEventListener(OPEN_GLOBAL_SETTINGS_EVENT, open);
    }, []);
    return (
      <>
        <WorkspaceSettingsModal
          isOpen
          onClose={onClose}
          workspaceId="ws-1"
          workspaceList={NO_WORKSPACES}
          details={DETAILS}
          initialSelection={{ kind: 'general' }}
        />
        <SettingsModal
          isOpen={globalOpen}
          onClose={() => {
            onGlobalClose();
            setGlobalOpen(false);
          }}
          initialTab={TABS.AGENTS}
        />
      </>
    );
  };

  render(<Host />);
  return { onClose, onGlobalClose };
};

const LEAVE_PROMPT = 'Save your changes before leaving?';

const globalModalIsUp = () => screen.queryByRole('dialog', { name: 'Settings' }) !== null;

describe('WorkspaceSettingsModal under the global Settings modal', () => {
  it('stays open when a deep link opens the global modal over it', async () => {
    const { onClose } = renderStack();
    await screen.findByLabelText(/Title/);

    act(() => openGlobalSettings({ tab: 'agents', agentDefinitionId: 'def-1' }));

    // It used to hand over by closing itself; the modals stack now, so the
    // workspace draft is still here when the library closes.
    expect(onClose).not.toHaveBeenCalled();
    expect(globalModalIsUp()).toBe(true);
    expect(screen.getByLabelText(/Title/)).toBeInTheDocument();
  });

  it('does not prompt about unsaved changes when the global modal opens', async () => {
    const user = userEvent.setup();
    const { onClose } = renderStack();

    await user.type(await screen.findByLabelText(/Title/), ' rewrite');
    act(() => openGlobalSettings({ tab: 'agents' }));

    expect(screen.queryByText(LEAVE_PROMPT)).not.toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it('leaves Escape to the modal stacked over it, and takes it back after', async () => {
    const user = userEvent.setup();
    const { onClose, onGlobalClose } = renderStack();
    await screen.findByLabelText(/Title/);

    act(() => openGlobalSettings({ tab: 'agents' }));
    expect(globalModalIsUp()).toBe(true);

    await user.keyboard('{Escape}');
    // Only the topmost one: closing both would drop the user out of the
    // workspace settings they never asked to leave.
    expect(onGlobalClose).toHaveBeenCalledTimes(1);
    expect(onClose).not.toHaveBeenCalled();
    expect(globalModalIsUp()).toBe(false);

    // Then the next Escape is this window's, and a clean page just closes.
    await user.keyboard('{Escape}');
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('keeps the page locked while the global modal closes over it', async () => {
    const user = userEvent.setup();
    renderStack();
    await screen.findByLabelText(/Title/);

    act(() => openGlobalSettings({ tab: 'agents' }));
    await user.keyboard('{Escape}');

    // The workspace modal is still up: the last overlay to close owns the
    // unlock, not the first.
    expect(document.body.style.overflow).toBe('hidden');
  });
});

const MAIN = {
  id: 'agent-main',
  isDefault: true,
  displayName: 'Main',
  enabled: true,
  skillIds: ['a', 'b', 'c'],
  selectedMcpServerIds: ['m'],
  providerConnectionIds: [],
};

const CREW = {
  ...MAIN,
  id: 'agent-crew',
  isDefault: false,
  displayName: 'Reviewer',
};

const renderModal = (
  initialSelection?: { kind: 'general' | 'schedule' | 'team' | 'agent'; agentId?: string },
  details: Partial<WorkspaceDetails> = {},
) => {
  const onClose = vi.fn();
  render(
    <WorkspaceSettingsModal
      isOpen
      onClose={onClose}
      workspaceId="ws-1"
      workspaceList={NO_WORKSPACES}
      details={{ ...DETAILS, assignedAgents: [CREW, MAIN], ...details } as unknown as WorkspaceDetails}
      initialSelection={initialSelection}
    />,
  );
  return { onClose };
};

const pageHeading = (name: string) => screen.getByRole('heading', { level: 2, name });
const nav = () => screen.getByRole('navigation', { name: 'Settings pages' });
const navItem = (name: RegExp) => within(nav()).getByRole('button', { name });
const saveBar = () => screen.queryByRole('region', { name: 'Unsaved changes' });

describe('WorkspaceSettingsModal schedule summary', () => {
  const localZone = Intl.DateTimeFormat().resolvedOptions().timeZone;

  it.each([
    [{ type: 'cron', expression: '0 18 * * *', timezone: localZone }, false, 'Daily 18:00'],
    [{ type: 'cron', expression: '0 9 * * 1-5', timezone: localZone }, false, 'Weekdays 09:00'],
    [{ type: 'cron', expression: '0 9 * * 1-5/2', timezone: localZone }, false, 'Cron: 0 9 * * 1-5/2'],
    [{ type: 'interval', intervalMinutes: 90 }, true, 'Every 1 h 30 min · paused'],
  ] as const)('summarises %j (paused: %s) as %j', (scheduleKind, schedulePaused, summary) => {
    renderModal(undefined, { scheduleEnabled: true, schedulePaused, scheduleKind });
    expect(navItem(/^Schedule/)).toHaveTextContent(`Schedule${summary}`);
  });

  it.each([false, true])('summarises an invalid schedule as Invalid (paused: %s)', (schedulePaused) => {
    renderModal(undefined, {
      scheduleEnabled: true,
      schedulePaused,
      scheduleKind: { type: 'cron', expression: '0 9 * * * 2026', timezone: localZone },
      scheduleError: 'Invalid cron expression',
    });
    expect(navItem(/^Schedule/)).toHaveTextContent(/^ScheduleInvalid$/);
  });
});

describe('WorkspaceSettingsModal navigation and per-page save', () => {
  beforeEach(() => {
    vi.mocked(setWorkspaceTitle).mockReset();
    vi.mocked(invoke).mockClear();
  });

  it('opens on General with every page in the sidebar, Main first, and focus on the current item', () => {
    renderModal();

    expect(pageHeading('General')).toBeInTheDocument();
    expect(within(nav()).getAllByRole('button').map((b) => b.textContent)).toEqual([
      // Agent rows keep a blank model line while no connection is known.
      'General', 'ScheduleOff', 'Team1 crew', 'Main\u00a0', 'Reviewer\u00a0', '+Add to crew',
    ]);
    expect(navItem(/^General/)).toHaveAttribute('aria-current', 'page');
    expect(navItem(/^General/)).toHaveFocus();
    expect(screen.getByRole('dialog', { name: 'Backend settings' })).toBeInTheDocument();
  });

  it('switches pages from the sidebar, keeping focus there, and moves with the arrow keys', async () => {
    const user = userEvent.setup();
    renderModal();

    await user.click(navItem(/^Schedule/));
    expect(pageHeading('Schedule')).toBeInTheDocument();
    expect(navItem(/^Schedule/)).toHaveAttribute('aria-current', 'page');
    expect(navItem(/^General/)).not.toHaveAttribute('aria-current');
    expect(navItem(/^Schedule/)).toHaveFocus();

    await user.keyboard('{ArrowDown}');
    expect(navItem(/^Team/)).toHaveFocus();
    await user.keyboard('{ArrowUp}{ArrowUp}{ArrowUp}');
    expect(navItem(/^Add to crew/)).toHaveFocus();
  });

  it('closes on Escape from a page that has no inner level', async () => {
    const user = userEvent.setup();
    const { onClose } = renderModal({ kind: 'schedule' });

    await user.keyboard('{Escape}');

    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('lets a page leave its inner level on Escape before the window closes', async () => {
    const user = userEvent.setup();
    const { onClose } = renderModal({ kind: 'agent', agentId: 'agent-main' });

    await user.click(screen.getByRole('button', { name: 'Open a source' }));
    await user.keyboard('{Escape}');
    expect(screen.queryByText('Inside a source')).not.toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();

    await user.keyboard('{Escape}');
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('lets a focused search field with text take Escape first', async () => {
    const user = userEvent.setup();
    const { onClose } = renderModal({ kind: 'agent', agentId: 'agent-main' });
    const search = screen.getByRole('searchbox', { name: 'Search skills' });

    search.focus();
    await user.keyboard('{Escape}');
    expect(onClose).not.toHaveBeenCalled();

    await user.clear(search);
    await user.keyboard('{Escape}');
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('shows the save bar only while the page has changes, and Discard drops the draft', async () => {
    const user = userEvent.setup();
    renderModal({ kind: 'general' });

    expect(saveBar()).not.toBeInTheDocument();
    await user.type(screen.getByLabelText(/Title/), ' API');
    expect(saveBar()).toBeInTheDocument();

    await user.click(within(saveBar()!).getByRole('button', { name: 'Discard' }));
    expect(saveBar()).not.toBeInTheDocument();
    expect(screen.getByLabelText(/Title/)).toHaveValue('Backend');
    expect(pageHeading('General')).toHaveFocus();
  });

  it('asks before leaving a dirty page from the sidebar: Stay keeps it, Discard goes', async () => {
    const user = userEvent.setup();
    renderModal({ kind: 'general' });
    await user.type(screen.getByLabelText(/Title/), ' API');

    await user.click(navItem(/^Schedule/));
    expect(screen.getByText(LEAVE_PROMPT)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Stay' })).toHaveFocus();
    await user.click(screen.getByRole('button', { name: 'Stay' }));
    expect(pageHeading('General')).toBeInTheDocument();
    expect(screen.getByLabelText(/Title/)).toHaveValue('Backend API');
    // Focus goes back to what asked to leave, not to <body>.
    expect(navItem(/^Schedule/)).toHaveFocus();

    await user.click(navItem(/^Schedule/));
    await user.click(screen.getByRole('button', { name: 'Discard' }));
    expect(pageHeading('Schedule')).toBeInTheDocument();
    expect(navItem(/^Schedule/)).toHaveFocus();
    expect(setWorkspaceTitle).not.toHaveBeenCalled();
  });

  it('asks on Escape and × too; a second Escape answers Stay', async () => {
    const user = userEvent.setup();
    const { onClose } = renderModal({ kind: 'general' });
    await user.type(screen.getByLabelText(/Title/), ' API');

    await user.keyboard('{Escape}');
    expect(screen.getByText(LEAVE_PROMPT)).toBeInTheDocument();
    await user.keyboard('{Escape}');
    expect(screen.queryByText(LEAVE_PROMPT)).not.toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();

    await user.click(screen.getByRole('button', { name: 'Close settings' }));
    await user.click(screen.getByRole('button', { name: 'Discard' }));
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(setWorkspaceTitle).not.toHaveBeenCalled();
  });

  it('saves from the leave prompt, then goes where it was asked to', async () => {
    const user = userEvent.setup();
    renderModal({ kind: 'general' });
    await user.type(screen.getByLabelText(/Title/), ' API');

    await user.click(navItem(/^Team/));
    await user.click(screen.getByRole('button', { name: 'Save' }));

    expect(setWorkspaceTitle).toHaveBeenCalledWith('ws-1', 'Backend API');
    expect(pageHeading('Team')).toBeInTheDocument();
  });

  it('keeps a launcher warning visible after Save and close unmounts the page', async () => {
    const user = userEvent.setup();
    const warning = 'Workspace title was saved, but its app launcher could not be updated: permission denied';
    vi.mocked(setWorkspaceTitle).mockResolvedValue(warning);
    const onClose = vi.fn();
    const Host = () => {
      const [open, setOpen] = useState(true);
      const [launcherWarning, setLauncherWarning] = useState<string | null>(null);
      return <>
        {launcherWarning && <div role="alert">{launcherWarning}</div>}
        <WorkspaceSettingsModal
          isOpen={open}
          onClose={() => { onClose(); setOpen(false); }}
          workspaceId="ws-1"
          workspaceList={NO_WORKSPACES}
          details={DETAILS}
          initialSelection={{ kind: 'general' }}
          onLauncherWarning={setLauncherWarning}
        />
      </>;
    };
    render(<Host />);
    await user.type(screen.getByLabelText(/Title/), ' API');
    await user.click(screen.getByRole('button', { name: 'Close settings' }));
    expect(screen.getByText(LEAVE_PROMPT)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole('dialog', { name: 'Backend settings' })).not.toBeInTheDocument();
    expect(screen.getByRole('alert')).toHaveTextContent(warning);
    expect(setWorkspaceTitle).toHaveBeenCalledWith('ws-1', 'Backend API');
  });

  it('saves only the visible page and puts focus on its title', async () => {
    const user = userEvent.setup();
    renderModal({ kind: 'general' });
    await user.type(screen.getByLabelText(/Title/), ' API');

    await user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));

    expect(setWorkspaceTitle).toHaveBeenCalledTimes(1);
    expect(invoke).not.toHaveBeenCalledWith('workspace_set_schedule', expect.anything());
    expect(pageHeading('General')).toHaveFocus();
  });

  it('keeps the page open and shows why when validation fails', async () => {
    const user = userEvent.setup();
    renderModal({ kind: 'general' });
    await user.clear(screen.getByLabelText(/Title/));

    await user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));

    expect(within(saveBar()!).getByRole('alert')).toHaveTextContent('Workspace title cannot be empty.');
    expect(setWorkspaceTitle).not.toHaveBeenCalled();
  });

  it('asks before an overlay click closes a dirty page', async () => {
    const user = userEvent.setup();
    const { onClose } = renderModal({ kind: 'general' });
    await user.type(screen.getByLabelText(/Title/), ' API');

    await user.click(screen.getByRole('dialog').parentElement!);

    expect(screen.getByText(LEAVE_PROMPT)).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it('stays on the page when Save from the leave prompt fails, and Discard still leaves', async () => {
    const user = userEvent.setup();
    vi.mocked(setWorkspaceTitle).mockRejectedValue(new Error('disk full'));
    const { onClose } = renderModal({ kind: 'general' });
    await user.type(screen.getByLabelText(/Title/), ' API');

    await user.click(screen.getByRole('button', { name: 'Close settings' }));
    await user.click(screen.getByRole('button', { name: 'Save' }));

    expect(onClose).not.toHaveBeenCalled();
    expect(pageHeading('General')).toBeInTheDocument();
    expect(within(saveBar()!).getByRole('alert')).toHaveTextContent('disk full');

    await user.click(screen.getByRole('button', { name: 'Close settings' }));
    await user.click(screen.getByRole('button', { name: 'Discard' }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['Team', { kind: 'team' as const }, 'Team context'],
    ['a crew member', { kind: 'agent' as const, agentId: 'agent-crew' }, 'Assignment context'],
  ])('asks before leaving a dirty %s page', async (_name, selection, field) => {
    const user = userEvent.setup();
    renderModal(selection);
    await user.type(screen.getByLabelText(field), 'x');

    await user.click(navItem(/^General/));

    expect(screen.getByText(LEAVE_PROMPT)).toBeInTheDocument();
    expect(screen.getByLabelText(field)).toBeInTheDocument();
  });

  it('continues on the created Main, so Discard then Save does not create a second one', async () => {
    const user = userEvent.setup();
    vi.mocked(workspaceCreateAgent).mockClear();
    vi.mocked(workspaceUpdateAgent).mockClear();
    const Host = () => {
      const [details, setDetails] = useState({ ...DETAILS, defaultWorkspaceAgentId: null } as unknown as WorkspaceDetails);
      return (
        <WorkspaceSettingsModal
          isOpen
          onClose={() => {}}
          workspaceId="ws-1"
          workspaceList={NO_WORKSPACES}
          details={details}
          onChanged={() => setDetails({
            ...details,
            defaultWorkspaceAgentId: 'agent-new',
            assignedAgents: [{ ...MAIN, id: 'agent-new' }],
          } as unknown as WorkspaceDetails)}
        />
      );
    };
    render(<Host />);

    await user.click(navItem(/^MainNot set up yet/));
    expect(pageHeading('Set up the main agent')).toBeInTheDocument();
    await user.type(screen.getByLabelText('Agent name'), 'Main');
    await user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));
    expect(workspaceCreateAgent).toHaveBeenCalledTimes(1);
    expect(pageHeading('Main')).toHaveFocus();

    await user.type(screen.getByLabelText('Agent name'), ' edit');
    await user.click(within(saveBar()!).getByRole('button', { name: 'Discard' }));
    await user.type(screen.getByLabelText('Agent name'), ' again');
    await user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));

    expect(workspaceCreateAgent).toHaveBeenCalledTimes(1);
    expect(workspaceUpdateAgent).toHaveBeenCalledWith({ agentId: 'agent-new' });
    // The created Main is the current sidebar item; the set-up item is gone.
    expect(navItem(/^Main$/)).toHaveAttribute('aria-current', 'page');
    expect(within(nav()).queryByRole('button', { name: /Not set up yet/ })).toBeNull();
  });

  it('moves to the created Main at once, locked until the refetch is done, and then updates it', async () => {
    const user = userEvent.setup();
    vi.mocked(workspaceCreateAgent).mockClear();
    vi.mocked(workspaceUpdateAgent).mockClear();
    let finishRefetch = () => {};
    render(
      <WorkspaceSettingsModal
        isOpen
        onClose={() => {}}
        workspaceId="ws-1"
        workspaceList={NO_WORKSPACES}
        details={{ ...DETAILS, defaultWorkspaceAgentId: null } as unknown as WorkspaceDetails}
        onChanged={() => new Promise<void>((resolve) => { finishRefetch = resolve; })}
      />,
    );

    await user.click(navItem(/^MainNot set up yet/));
    await user.type(screen.getByLabelText('Agent name'), 'Main');
    await user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));
    expect(pageHeading('Main')).toHaveFocus();
    expect(screen.getByLabelText('Agent name')).toBeDisabled();
    await act(async () => finishRefetch());

    await user.type(screen.getByLabelText('Agent name'), ' edit');
    await user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));
    expect(workspaceCreateAgent).toHaveBeenCalledTimes(1);
    expect(workspaceUpdateAgent).toHaveBeenCalledWith({ agentId: 'agent-new' });
    await act(async () => finishRefetch());
  });

  it('lands on General, with focus in the sidebar, when the crew member on screen is removed', async () => {
    const user = userEvent.setup();
    renderModal({ kind: 'agent', agentId: 'agent-crew' });

    await user.click(screen.getByRole('button', { name: 'Remove from crew' }));

    expect(pageHeading('General')).toBeInTheDocument();
    expect(navItem(/^General/)).toHaveFocus();
  });
});

describe('WorkspaceSettingsModal reopening', () => {
  it('never puts the page it was closed on in the DOM when reopened on another', async () => {
    const props = { onClose: vi.fn(), workspaceId: 'ws-1', workspaceList: NO_WORKSPACES, details: { ...DETAILS, assignedAgents: [MAIN] } as unknown as WorkspaceDetails };
    const { rerender } = render(<WorkspaceSettingsModal {...props} isOpen initialSelection={{ kind: 'agent', agentId: MAIN.id }} />);
    expect(screen.getByRole('button', { name: 'Open a source' })).toBeInTheDocument();
    rerender(<WorkspaceSettingsModal {...props} isOpen={false} initialSelection={{ kind: 'agent', agentId: MAIN.id }} />);

    // Mutation records keep every node that was put in the DOM, including
    // one swapped out again before anyone looked: a page committed for a
    // single frame still shows up here, as an added or a removed node.
    const touched: Node[] = [];
    const observer = new MutationObserver((records) => {
      records.forEach((record) => touched.push(...record.addedNodes, ...record.removedNodes));
    });
    observer.observe(document.body, { childList: true, subtree: true });
    rerender(<WorkspaceSettingsModal {...props} isOpen initialSelection={{ kind: 'general' }} />);
    await act(async () => {});
    observer.disconnect();

    expect(pageHeading('General')).toBeInTheDocument();
    expect(touched.some((node) => node.textContent?.includes('Open a source'))).toBe(false);
  });
});

describe('WorkspaceSettingsModal General page', () => {
  const listed = (id: string, serviceDescription: string) =>
    ({ id, title: 'Backend', serviceDescription, connectedWorkspaceIds: [], refusesWorkspaceWork: false, messageCount: 0n, updatedAt: 1n }) as unknown as WorkspaceListEntry;
  const workspaceList = { ...NO_WORKSPACES, workspaces: [listed('ws-1', 'Reviews PRs.'), listed('ws-2', 'Writes docs.')] };
  const description = () => screen.getByLabelText('Service description');

  it('starts afresh when it is given another workspace, even one of the same name', async () => {
    const user = userEvent.setup();
    const props = { isOpen: true, onClose: vi.fn(), workspaceList };
    const { rerender } = render(<WorkspaceSettingsModal {...props} workspaceId="ws-1" details={DETAILS} />);
    await user.type(screen.getByLabelText(/Title/), ' API');
    await user.type(description(), ' More.');
    await user.click(screen.getByRole('button', { name: 'Connect workspace' }));
    expect(screen.getByRole('combobox')).toBeInTheDocument();

    rerender(<WorkspaceSettingsModal {...props} workspaceId="ws-2" details={{ ...DETAILS, workspaceId: 'ws-2' }} />);
    expect(screen.getByLabelText(/Title/)).toHaveValue('Backend');
    expect(description()).toHaveValue('Writes docs.');
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(saveBar()).toBeNull();
  });

  it('takes no edits until the page is read again after a save, and then does', async () => {
    const user = userEvent.setup();
    let finishRead = () => {};
    render(
      <WorkspaceSettingsModal
        isOpen onClose={vi.fn()} workspaceId="ws-1" details={DETAILS} workspaceList={workspaceList}
        onChanged={() => new Promise<void>((resolve) => { finishRead = resolve; })}
      />
    );
    await user.type(screen.getByLabelText(/Title/), ' API');
    await user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));
    expect(setWorkspaceTitle).toHaveBeenCalledWith('ws-1', 'Backend API');
    expect(screen.getByLabelText(/Title/)).toBeDisabled();
    expect(description()).toBeDisabled();
    expect(pageHeading('General')).toHaveFocus();

    await act(async () => finishRead());
    await user.type(screen.getByLabelText(/Title/), ' 2');
    expect(screen.getByLabelText(/Title/)).toHaveValue('Backend API 2');
  });

  it('leaves the launcher warning alone unless the title was saved', async () => {
    const user = userEvent.setup();
    vi.mocked(setWorkspaceTitle).mockResolvedValue(null);
    const onLauncherWarning = vi.fn();
    render(
      <WorkspaceSettingsModal
        isOpen onClose={vi.fn()} workspaceId="ws-1" details={DETAILS} workspaceList={workspaceList}
        onLauncherWarning={onLauncherWarning}
      />
    );
    const save = () => user.click(within(saveBar()!).getByRole('button', { name: 'Save' }));
    await user.type(description(), ' More.');
    await save();
    expect(setWorkspaceServiceDescription).toHaveBeenCalledWith('ws-1', 'Reviews PRs. More.');
    expect(onLauncherWarning).not.toHaveBeenCalled();

    await user.type(screen.getByLabelText(/Title/), ' API');
    await save();
    expect(onLauncherWarning.mock.calls).toEqual([[null]]);
  });
});

describe('WorkspaceSettingsModal cross-window dependencies', () => {
  it('refreshes MCP servers and providers while the agent page stays open', async () => {
    const servers = vi.mocked(getMcpServers);
    const connections = vi.mocked(assistantClient.listProviderConnections);
    servers.mockResolvedValue([{ id: 'a', name: 'Alpha' }] as never);
    connections.mockResolvedValue([{ id: 'p', name: 'Provider A' }] as never);
    render(<WorkspaceSettingsModal isOpen onClose={vi.fn()} workspaceId="ws-1" workspaceList={NO_WORKSPACES} details={DETAILS} initialSelection={{ kind: 'new-main' }} />);
    await waitFor(() => expect(screen.getByTestId('agent-deps')).toHaveTextContent('Alpha | Provider A'));

    servers.mockResolvedValue([{ id: 'b', name: 'Beta' }] as never);
    act(() => window.dispatchEvent(new CustomEvent('mcp-servers-changed')));
    await waitFor(() => expect(screen.getByTestId('agent-deps')).toHaveTextContent('Beta | Provider A'));

    connections.mockResolvedValue([{ id: 'q', name: 'Provider B' }] as never);
    act(() => window.dispatchEvent(new CustomEvent('assistant-provider-connections-changed')));
    await waitFor(() => expect(screen.getByTestId('agent-deps')).toHaveTextContent('Beta | Provider B'));
  });
});

describe('WorkspaceSettingsModal and the app behind it', () => {
  // The element the app is mounted in, as in index.html.
  const renderInRoot = (ui: React.ReactElement) => {
    const root = document.createElement('div');
    root.id = 'root';
    document.body.append(root);
    return { root, ...render(ui, { container: root }) };
  };
  const settingsOf = (workspaceId: string, isOpen = true) => (
    <WorkspaceSettingsModal isOpen={isOpen} onClose={vi.fn()} workspaceId={workspaceId} workspaceList={NO_WORKSPACES} details={DETAILS} />
  );

  it('keeps the app inert when it restarts for another workspace, until it closes', () => {
    const { root, rerender } = renderInRoot(settingsOf('ws-1', false));
    expect(root).not.toHaveAttribute('inert');
    rerender(settingsOf('ws-1'));
    expect(root).toHaveAttribute('inert');
    rerender(settingsOf('ws-2'));
    expect(root).toHaveAttribute('inert');
    rerender(settingsOf('ws-2', false));
    expect(root).not.toHaveAttribute('inert');
  });

  it('does not leave the app inert when a render error takes it down', () => {
    const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
    const Broken = (): React.ReactElement => { throw new Error('broken'); };
    const { root, rerender } = renderInRoot(settingsOf('ws-1'));
    expect(root).toHaveAttribute('inert');
    expect(() => rerender(<Broken />)).toThrow('broken');
    expect(root).not.toHaveAttribute('inert');
    logged.mockRestore();
  });

  it('leaves the global Settings opened over it usable', () => {
    const { root } = renderInRoot(<>{settingsOf('ws-1')}<SettingsModal isOpen onClose={vi.fn()} /></>);
    expect(root).toHaveAttribute('inert');
    expect(screen.getByRole('dialog', { name: 'Settings' }).closest('[inert]')).toBeNull();
  });

  it('is what makes the app inert, not the global Settings', () => {
    const { root } = renderInRoot(<SettingsModal isOpen onClose={vi.fn()} />);
    expect(root).not.toHaveAttribute('inert');
  });
});
