import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter, Outlet, useLocation } from 'react-router';
import type { WorkspaceDetails, WorkspaceListEntry } from './generated/bindings';

// A notification click arrives as `window://navigate`. The routes, the rail,
// the workspace page and its settings window are the real ones; the backend is
// replaced at `invoke`, and the desktop side that sends the event is not here.
type Handler = (event: { payload: unknown }) => void;
const windowListeners = vi.hoisted(() => new Map<string, Handler>());
const invoke = vi.hoisted(() => vi.fn<(command: string, args?: Record<string, unknown>) => Promise<unknown>>());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}), emit: vi.fn(async () => {}) }));
vi.mock('@tauri-apps/api/webviewWindow', () => ({
  getCurrentWebviewWindow: () => ({
    listen: async (name: string, handler: Handler) => {
      windowListeners.set(name, handler);
      return () => windowListeners.delete(name);
    },
  }),
}));
vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: () => ({ isVisible: async () => true, isMinimized: async () => false, onResized: async () => () => {} }),
}));
vi.mock('./layouts/MainLayout', () => ({ default: () => <Outlet /> }));
vi.mock('./components/TerminalEmulator/WorkspaceTerminal', () => ({ default: () => null }));
vi.mock('./workspace/components/WorkspaceContextBar', () => ({ default: () => null }));
vi.mock('./components/Settings/AgentBehaviorForm', () => ({ AgentBehaviorForm: () => null }));

import AppRoutes from './Routes';
import { WindowUiProvider } from './windowUi';
import { useFleetStore } from './fleet/fleetStore';
import { dispatchWorkspaceUiCommand, FOCUS_TERMINAL_EVENT } from './utils/workspaceUiEvents';

const TITLES: Record<string, string> = { a: 'Alpha', b: 'Beta', c: 'Gamma', new: 'New', fork: 'Fork' };
const entry = (id: string) => ({
  id, kind: 'general', title: TITLES[id], enabled: true, messageCount: 0n, runningTaskCount: 0n,
  connectedWorkspaceIds: [], refusesWorkspaceWork: false, serviceDescription: '', updatedAt: 1n,
}) as unknown as WorkspaceListEntry;
const detailsOf = (id: string) => ({
  workspaceId: id, kind: 'general', title: TITLES[id], tasks: [], taskTotal: 0n, runs: [], memories: [],
  assignedAgents: [{ id: `main-${id}`, workspaceId: id, isDefault: true, displayName: 'Main', enabled: true, providerConnectionIds: [], skillIds: [], selectedMcpServerIds: [] }],
  defaultWorkspaceAgentId: `main-${id}`, rootPath: `/tmp/${id}`, providerConnectionIds: [], providerConnectionNames: [],
  selectedMcpServerIds: [], disabledMcpServerIds: [], session: null, artifactCount: 0n, queuedMessageIds: [], enabled: true,
}) as unknown as WorkspaceDetails;

let saveTitle: () => Promise<unknown>;
let readDetails: (id: string, withFiles: boolean) => Promise<WorkspaceDetails>;
// Most recent first; the backend takes `default` for the first one.
let order: string[];

beforeEach(() => {
  saveTitle = async () => null;
  order = ['a', 'b', 'c'];
  readDetails = async (id) => detailsOf(id);
  useFleetStore.setState({ selectedId: null, buffer: null });
  invoke.mockImplementation(async (command, args) => {
    switch (command) {
      case 'workspace_list': return order.map(entry);
      case 'workspace_get_details': {
        const { workspaceId, options } = args as { workspaceId: string; options: { includeFiles: boolean } };
        return readDetails(workspaceId === 'default' ? order[0]! : workspaceId, options.includeFiles);
      }
      case 'workspace_set_title': return saveTitle();
      case 'workspace_create': return 'new';
      case 'workspace_fork': return 'fork';
      // Never answers: its cards decide which selection stays, and are not the subject.
      case 'fleet_snapshot': return new Promise(() => {});
      case 'get_scheduler_paused': return false;
      case 'get_app_update_status': return { update: null, support: null };
      default: return null;
    }
  });
});

const Path = () => <output data-testid="path">{useLocation().pathname}</output>;
const path = () => screen.getByTestId('path').textContent;
const railRow = (id = 'a') => document.querySelector<HTMLElement>(`[data-workspace-id="${id}"]`);
const settings = () => screen.queryByRole('dialog', { name: /settings$/ });
const title = () => screen.getByLabelText(/^Title/);
const question = () => screen.queryByText('Save your changes before leaving?');
const answer = (name: string) => userEvent.click(within(settings()!).getByRole('button', { name }));
const savedTitles = () => invoke.mock.calls.filter(([command]) => command === 'workspace_set_title').map(([, args]) => args);
const clickNotification = (workspaceId: string) =>
  act(async () => windowListeners.get('window://navigate')!({ payload: { workspaceId } }));

// The app's own root element, as in index.html.
const appIsInert = () => document.getElementById('root')!.hasAttribute('inert');
const renderApp = async () => {
  const container = document.createElement('div');
  container.id = 'root';
  document.body.append(container);
  const view = render(
    <WindowUiProvider><MemoryRouter initialEntries={['/workspace/a']}>
      <Path />
      <AppRoutes />
    </MemoryRouter></WindowUiProvider>,
    { container }
  );
  await waitFor(() => expect(windowListeners.has('window://navigate')).toBe(true));
  await waitFor(() => expect(railRow()).toBeInTheDocument());
  return view;
};

// The two places that open the settings of workspace `a`.
const askTheRail = async () => {
  await userEvent.click(within(railRow()!).getByRole('button', { name: 'More actions' }));
  await userEvent.click(screen.getByRole('menuitem', { name: 'Settings' }));
};
const fromTheRail = async () => {
  await askTheRail();
  await screen.findByRole('dialog', { name: 'Alpha settings' });
};
const fromThePage = async () => {
  await userEvent.click(await screen.findByRole('button', { name: /^1 agents/ }));
  await userEvent.click(await screen.findByRole('button', { name: 'Edit' }));
  await userEvent.click(within(settings()!).getByRole('button', { name: 'General' }));
};

describe('a notification for another workspace', () => {
  it('opens it at once while no settings window is open', async () => {
    await renderApp();
    await clickNotification('b');
    expect(path()).toBe('/workspace/b');
  });

  describe.each([['the rail', fromTheRail], ['the page', fromThePage]])('with settings opened from %s', (_from, openSettings) => {
    const edit = async () => {
      await renderApp();
      await openSettings();
      await userEvent.type(title(), ' API');
    };

    it('closes them and opens it when nothing was edited', async () => {
      await renderApp();
      await openSettings();
      await clickNotification('b');
      expect(path()).toBe('/workspace/b');
      expect(settings()).toBeNull();
    });

    it('leaves them open when this window already shows that workspace', async () => {
      await edit();
      await clickNotification('a');
      expect(question()).toBeNull();
      expect(title()).toHaveValue('Alpha API');
    });

    it('asks first, and Stay keeps the draft, the workspace and the focus', async () => {
      await edit();
      await clickNotification('b');
      expect(question()).toBeInTheDocument();
      expect(path()).toBe('/workspace/a');
      // Again while the question is up: focus is now on its Stay button.
      await clickNotification('c');

      await answer('Stay');
      expect(question()).toBeNull();
      expect(path()).toBe('/workspace/a');
      expect(title()).toHaveValue('Alpha API');
      expect(title()).toHaveFocus();
    });

    it('discards without saving, then opens the one clicked last', async () => {
      await edit();
      await clickNotification('b');
      await clickNotification('c');
      await answer('Discard');
      expect(path()).toBe('/workspace/c');
      expect(settings()).toBeNull();
      expect(savedTitles()).toEqual([]);
    });

    it('saves the workspace that was edited before it opens the other', async () => {
      let finishSave = () => {};
      saveTitle = () => new Promise((resolve) => { finishSave = () => resolve(null); });
      await edit();
      await clickNotification('b');
      await answer('Save');
      expect(path()).toBe('/workspace/a');
      expect(settings()).toBeInTheDocument();

      await act(async () => finishSave());
      await waitFor(() => expect(path()).toBe('/workspace/b'));
      expect(settings()).toBeNull();
      expect(savedTitles()).toEqual([{ workspaceId: 'a', title: 'Alpha API' }]);
      // The re-read of the edited workspace did not land on this page.
      await waitFor(() => expect(document.querySelector('h1')).toHaveTextContent('Beta'));
    });

    it('stays, with the draft and the reason, when the save fails', async () => {
      saveTitle = async () => { throw new Error('disk full'); };
      await edit();
      await clickNotification('b');
      await answer('Save');
      expect(await within(settings()!).findAllByText('disk full')).not.toHaveLength(0);
      expect(path()).toBe('/workspace/a');
      expect(title()).toHaveValue('Alpha API');
    });

    it('takes no edit and no other destination until the save and the read after it finish', async () => {
      let finishSave = () => {};
      let finishRead = () => {};
      saveTitle = () => new Promise((resolve) => { finishSave = () => resolve(null); });
      await edit();
      await clickNotification('b');
      readDetails = (id) => (id === 'a'
        ? new Promise((resolve) => { finishRead = () => resolve({ ...detailsOf('a'), title: 'Alpha API' }); })
        : Promise.resolve(detailsOf(id)));
      const nothingElseStarts = async () => {
        expect(title()).toBeDisabled();
        await clickNotification('c');
        expect(question()).toBeNull();
        expect(path()).toBe('/workspace/a');
      };
      await answer('Save');
      await nothingElseStarts();
      await act(async () => finishSave());
      await nothingElseStarts();

      await act(async () => finishRead());
      expect(path()).toBe('/workspace/b');
      expect(settings()).toBeNull();
    });
  });
});

// Tab reaches the sidebar behind the window.
const pressEnterOn = async (element: HTMLElement) => {
  element.focus();
  await userEvent.keyboard('{Enter}');
};
const openFleetByShortcut = () => userEvent.keyboard('{Control>}{Shift>}M{/Shift}{/Control}');
const forkFromTheRail = async () => {
  await pressEnterOn(within(railRow()!).getByRole('button', { name: 'More actions' }));
  await pressEnterOn(screen.getByRole('menuitem', { name: 'Fork workspace' }));
};
const forkByCommand = () =>
  act(async () => dispatchWorkspaceUiCommand({ action: 'fork', workspaceId: 'a', prompt: 'Go on' }));

// What leaving did: where it went, what it created and what the Fleet has selected.
const effects = () => ({
  path: path(),
  made: invoke.mock.calls.filter(([command]) => command === 'workspace_create' || command === 'workspace_fork').map(([command]) => command),
  fleet: useFleetStore.getState().selectedId,
});
const NOTHING = { path: '/workspace/a', made: [], fleet: null };

describe.each([
  ['choosing another workspace', () => pressEnterOn(railRow('b')!), { ...NOTHING, path: '/workspace/b' }],
  ['opening the Fleet', () => pressEnterOn(screen.getByRole('button', { name: 'Open Fleet' })), { ...NOTHING, path: '/fleet', fleet: 'a' }],
  ['opening the Fleet with Ctrl+Shift+M', openFleetByShortcut, { ...NOTHING, path: '/fleet', fleet: 'a' }],
  ['creating a workspace', () => pressEnterOn(screen.getByRole('button', { name: 'New workspace' })), { ...NOTHING, path: '/workspace/new', made: ['workspace_create'] }],
  ['forking from the rail', forkFromTheRail, { ...NOTHING, path: '/workspace/fork', made: ['workspace_fork'] }],
  ['forking with /fork', forkByCommand, { ...NOTHING, path: '/workspace/fork', made: ['workspace_fork'] }],
])('%s', (_departure, depart, done) => {
  it('happens at once while no settings window is open', async () => {
    await renderApp();
    await depart();
    await waitFor(() => expect(effects()).toEqual(done));
  });

  describe.each([['the rail', fromTheRail], ['the page', fromThePage]])('with settings opened from %s', (_from, openSettings) => {
    it('closes them and happens when nothing was edited', async () => {
      await renderApp();
      await openSettings();
      await depart();
      await waitFor(() => expect(effects()).toEqual(done));
      expect(settings()).toBeNull();
    });

    it('asks first: Stay changes nothing, Discard goes without saving', async () => {
      await renderApp();
      await openSettings();
      await userEvent.type(title(), ' API');
      await depart();
      expect(question()).toBeInTheDocument();
      expect(effects()).toEqual(NOTHING);
      await answer('Stay');
      expect(question()).toBeNull();
      expect(effects()).toEqual(NOTHING);
      expect(title()).toHaveValue('Alpha API');

      await depart();
      await answer('Discard');
      await waitFor(() => expect(effects()).toEqual(done));
      expect(settings()).toBeNull();
      expect(savedTitles()).toEqual([]);
    });

    it('stays when the save fails, and goes once it has saved the workspace that was edited', async () => {
      saveTitle = async () => { throw new Error('disk full'); };
      await renderApp();
      await openSettings();
      await userEvent.type(title(), ' API');
      await depart();
      await answer('Save');
      expect(await within(settings()!).findAllByText('disk full')).not.toHaveLength(0);
      expect(effects()).toEqual(NOTHING);
      expect(title()).toHaveValue('Alpha API');

      let whileSaving: unknown;
      saveTitle = async () => { whileSaving = effects(); };
      await depart();
      await answer('Save');
      await waitFor(() => expect(effects()).toEqual(done));
      expect(settings()).toBeNull();
      expect(whileSaving).toEqual(NOTHING);
      expect(savedTitles().at(-1)).toEqual({ workspaceId: 'a', title: 'Alpha API' });
    });

    it('does nothing while a save runs', async () => {
      let finishSave = () => {};
      saveTitle = () => new Promise((resolve) => { finishSave = () => resolve(null); });
      await renderApp();
      await openSettings();
      await userEvent.type(title(), ' API');
      await answer('Save');
      await depart();
      await act(async () => finishSave());
      expect(question()).toBeNull();
      expect(effects()).toEqual(NOTHING);
      expect(settings()).toBeInTheDocument();
    });
  });
});

describe('choosing the workspace already shown', () => {
  it.each([['the rail', fromTheRail], ['the page', fromThePage]])('asks nothing with settings opened from %s', async (_from, openSettings) => {
    await renderApp();
    await openSettings();
    await userEvent.type(title(), ' API');
    await pressEnterOn(railRow()!);
    expect(question()).toBeNull();
    expect(effects()).toEqual(NOTHING);
    expect(title()).toHaveValue('Alpha API');
  });
});

// jsdom does not enforce `inert`: these check when it is set, not what it stops.
describe('the app behind the settings window', () => {
  describe.each([['the rail', fromTheRail], ['the page', fromThePage]])('opened from %s', (_from, openSettings) => {
    it.each([
      ['the close button', () => answer('Close settings')],
      ['Escape', () => userEvent.keyboard('{Escape}')],
      ['a click beside the window', () => userEvent.click(settings()!.parentElement!)],
      ['a notification for another workspace', () => clickNotification('b')],
      ['the Fleet shortcut', openFleetByShortcut],
    ])('is inert until %s closes it', async (_way, close) => {
      await renderApp();
      expect(appIsInert()).toBe(false);
      await openSettings();
      expect(appIsInert()).toBe(true);
      expect(settings()!.closest('[inert]')).toBeNull();
      await close();
      expect(settings()).toBeNull();
      expect(appIsInert()).toBe(false);
    });

    it('stays inert through the question until Discard', async () => {
      await renderApp();
      await openSettings();
      await userEvent.type(title(), ' API');
      await clickNotification('b');
      await answer('Stay');
      expect(appIsInert()).toBe(true);
      await clickNotification('b');
      await answer('Discard');
      expect(appIsInert()).toBe(false);
    });

    it('stays inert through a failed save until one succeeds and leaves', async () => {
      saveTitle = async () => { throw new Error('disk full'); };
      await renderApp();
      await openSettings();
      await userEvent.type(title(), ' API');
      await clickNotification('b');
      await answer('Save');
      expect(appIsInert()).toBe(true);
      saveTitle = async () => null;
      await clickNotification('b');
      await answer('Save');
      await waitFor(() => expect(settings()).toBeNull());
      expect(appIsInert()).toBe(false);
    });

    it('is usable again before the next workspace gives its message box the keyboard', async () => {
      await renderApp();
      await openSettings();
      const inertAtFocus: boolean[] = [];
      const onFocusRequest = () => inertAtFocus.push(appIsInert());
      window.addEventListener(FOCUS_TERMINAL_EVENT, onFocusRequest);
      await clickNotification('b');
      window.removeEventListener(FOCUS_TERMINAL_EVENT, onFocusRequest);
      expect(inertAtFocus).toEqual([false]);
    });

    it('is not left inert when the app is unmounted', async () => {
      const view = await renderApp();
      const root = document.getElementById('root')!;
      await openSettings();
      view.unmount();
      expect(root).not.toHaveAttribute('inert');
    });
  });
});

describe('the settings window', () => {
  it('stays with the workspace it opened when the default one changes', async () => {
    await renderApp();
    // As /settings does on the page with no workspace chosen.
    await act(async () => dispatchWorkspaceUiCommand({ action: 'settings', workspaceId: 'default' }));
    expect(settings()).toHaveAccessibleName('Alpha settings');
    order = ['b', 'a', 'c'];

    await userEvent.click(screen.getByRole('switch', { name: 'Accept work from other workspaces' }));
    await userEvent.type(title(), ' API');
    await userEvent.type(screen.getByLabelText('Service description'), 'Builds it.');
    await answer('Save');
    const targets = ['workspace_set_refuses_work', 'workspace_set_service_description', 'workspace_set_title']
      .map((name) => invoke.mock.calls.filter(([command]) => command === name).map(([, args]) => args!.workspaceId));
    expect(targets).toEqual([['a'], ['a'], ['a']]);
    expect(settings()).toHaveAccessibleName('Alpha settings');
  });

  it('does not open from the rail once the page has opened its own', async () => {
    let finishRead = () => {};
    await renderApp();
    await screen.findByRole('button', { name: /^1 agents/ });
    readDetails = (id, withFiles) => (withFiles
      ? Promise.resolve(detailsOf(id))
      : new Promise((resolve) => { finishRead = () => resolve(detailsOf(id)); }));
    await askTheRail();
    await fromThePage();
    await userEvent.type(title(), ' API');

    await act(async () => finishRead());
    expect(screen.getAllByRole('dialog', { name: /settings$/ })).toHaveLength(1);
    expect(title()).toHaveValue('Alpha API');
  });

  it('does not open from the page behind the one the rail opened', async () => {
    await renderApp();
    await userEvent.click(await screen.findByRole('button', { name: /^1 agents/ }));
    const editMain = await screen.findByRole('button', { name: 'Edit' });
    await fromTheRail();
    // Tab reaches what is behind the window.
    editMain.focus();
    await userEvent.keyboard('{Enter}');
    expect(screen.getAllByRole('dialog', { name: /settings$/ })).toHaveLength(1);
  });
});
