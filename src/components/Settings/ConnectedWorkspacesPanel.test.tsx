import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useEffect } from 'react';
import type { WorkspaceListEntry } from '../../generated/bindings';

const api = vi.hoisted(() => ({
  listWorkspaces: vi.fn(),
  setWorkspacesConnected: vi.fn(),
  setRefusesWorkspaceWork: vi.fn(),
}));
vi.mock('../../workspace/client', () => api);
const ask = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/plugin-dialog', () => ({ ask }));

import ConnectedWorkspacesPanel from './ConnectedWorkspacesPanel';
import { useListedWorkspaces } from '../../test/useListedWorkspaces';
import type { WorkspaceList } from '../../layouts/FleetLayout';

const entry = (id: string, title: string, connectedWorkspaceIds: string[] = []): WorkspaceListEntry =>
  ({ id, title, connectedWorkspaceIds, refusesWorkspaceWork: false, updatedAt: 1n, messageCount: 3n }) as unknown as WorkspaceListEntry;

// What the backend has saved, most recent first, and changes as it would.
let saved: WorkspaceListEntry[];

beforeEach(() => {
  saved = [
    entry('ws-1', 'Reviews', ['zeta', 'clai', 'half']),
    entry('zeta', 'Zeta', ['ws-1']),
    entry('qa', 'CLAI QA'),
    entry('clai', 'CLAI', ['ws-1']),
    entry('half', 'Halfway'),
    entry('docs', 'Docs'),
  ];
  for (const mock of [...Object.values(api), ask]) mock.mockReset();
  api.listWorkspaces.mockImplementation(async () => saved);
  api.setWorkspacesConnected.mockImplementation(async (a: string, b: string, connected: boolean) => {
    const link = (w: WorkspaceListEntry, id: string) => ({
      ...w,
      connectedWorkspaceIds: [...w.connectedWorkspaceIds.filter((other) => other !== id), ...(connected ? [id] : [])],
    });
    saved = saved.map((w) => (w.id === a ? link(w, b) : w.id === b ? link(w, a) : w));
  });
  api.setRefusesWorkspaceWork.mockImplementation(async (id: string, refuses: boolean) => {
    saved = saved.map((w) => (w.id === id ? { ...w, refusesWorkspaceWork: refuses } : w));
  });
});

const connections = () => screen.getByRole('list', { name: 'Connected with' });
const connectedNames = () =>
  within(connections()).getAllByRole('listitem').map((row) => row.firstChild?.textContent);
const optionNames = () => screen.queryAllByRole('option').map((o) => o.firstChild?.textContent);
const acceptSwitch = () => screen.getByRole('switch', { name: 'Accept work from other workspaces' });

let list: WorkspaceList;
const Panel = () => {
  const shared = useListedWorkspaces(api.listWorkspaces);
  useEffect(() => { list = shared; });
  return <ConnectedWorkspacesPanel workspaceId="ws-1" title="Reviews" workspaceList={shared} />;
};
// What the shared list's own refresh brings.
const refresh = () => act(() => list.loadWorkspaces());

/** Holds the next call of `mock` until released; then it does what it would have done. */
const hold = (mock: { getMockImplementation: () => unknown; mockImplementationOnce: (fn: never) => unknown }) => {
  let release = () => {};
  const held = new Promise<void>((resolve) => { release = resolve; });
  const run = mock.getMockImplementation() as (...args: unknown[]) => Promise<unknown>;
  mock.mockImplementationOnce((async (...args: unknown[]) => { await held; return run(...args); }) as never);
  return () => act(async () => release());
};

const renderPanel = async () => {
  const user = userEvent.setup();
  render(<Panel />);
  await screen.findByRole('switch');
  return user;
};

const openSearch = async () => {
  const user = await renderPanel();
  await user.click(screen.getByRole('button', { name: 'Connect workspace' }));
  return user;
};

describe('ConnectedWorkspacesPanel', () => {
  it('lists only the current connections, alphabetically', async () => {
    await renderPanel();
    // "Halfway" does not list this workspace back, so the two are not connected.
    expect(connectedNames()).toEqual(['CLAI', 'Zeta']);
  });

  it('says so when nothing is connected', async () => {
    saved = [entry('ws-1', 'Reviews')];
    const user = await openSearch();
    expect(screen.getByText('Not connected to any workspace.')).toBeInTheDocument();
    expect(screen.getByRole('status')).toHaveTextContent('No workspaces to connect.');
    await user.keyboard('{ArrowDown}{Enter}');
    expect(api.setWorkspacesConnected).not.toHaveBeenCalled();
  });

  it('searches the workspaces not yet connected, most recent first, by name', async () => {
    const user = await openSearch();
    expect(optionNames()).toEqual(['CLAI QA', 'Halfway', 'Docs']);
    expect(screen.getByRole('combobox')).toHaveAccessibleDescription(
      'Choosing one connects both ways: either workspace can then start work in the other.'
    );

    await user.keyboard('clai');
    expect(optionNames()).toEqual(['CLAI QA']);
  });

  it('connects the chosen workspace at once, without a question', async () => {
    const user = await openSearch();
    await user.keyboard('clai{Enter}');

    expect(api.setWorkspacesConnected.mock.calls).toEqual([['ws-1', 'qa', true]]);
    expect(ask).not.toHaveBeenCalled();
    await waitFor(() => expect(connectedNames()).toEqual(['CLAI', 'CLAI QA', 'Zeta']));
    expect(screen.queryByRole('combobox')).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Connect workspace' })).toHaveFocus();
  });

  it('connects on a click too', async () => {
    const user = await openSearch();
    await user.click(screen.getByRole('option', { name: /Docs/ }));
    expect(api.setWorkspacesConnected.mock.calls).toEqual([['ws-1', 'docs', true]]);
  });

  it('does nothing on Enter in an empty search, even under a resting pointer', async () => {
    const user = await openSearch();
    await user.hover(screen.getByRole('option', { name: /Docs/ }));
    await user.keyboard('{Enter}');

    expect(screen.queryByRole('option', { selected: true })).not.toBeInTheDocument();
    expect(api.setWorkspacesConnected).not.toHaveBeenCalled();
    expect(screen.getByRole('combobox')).toHaveFocus();
  });

  it('connects the row highlighted with the arrow keys on Enter, also in an empty search', async () => {
    const user = await openSearch();
    await user.keyboard('{ArrowDown}{ArrowDown}{Enter}');
    expect(api.setWorkspacesConnected.mock.calls).toEqual([['ws-1', 'half', true]]);
  });

  it('picks nothing on the Enter that ends an input-method composition', async () => {
    const user = await openSearch();
    await user.keyboard('clai');
    fireEvent.keyDown(screen.getByRole('combobox'), { key: 'Enter', isComposing: true });
    expect(api.setWorkspacesConnected).not.toHaveBeenCalled();
    expect(screen.getByRole('combobox')).toBeInTheDocument();
  });

  it('shows a short id with the names that more than one workspace has, and only there', async () => {
    saved = [
      entry('ws-1', 'Reviews', ['aaaaaaaa-1111', 'zeta']),
      entry('aaaaaaaa-1111', 'CLAI', ['ws-1']),
      entry('bbbbbbbb-2222', 'CLAI'),
      entry('zeta-0000', 'Docs'),
      entry('zeta', 'Zeta', ['ws-1']),
    ];
    const user = await openSearch();
    expect(screen.getAllByRole('option').map((o) => o.lastChild?.textContent)).toEqual([
      expect.stringMatching(/^bbbbbbbb · 3 messages · /),
      expect.stringMatching(/^3 messages · /),
    ]);
    expect(within(connections()).getAllByRole('listitem').map((row) => row.textContent)).toEqual([
      'CLAIaaaaaaaaDisconnect', 'ZetaDisconnect',
    ]);
    expect(screen.getByRole('button', { name: 'Disconnect Zeta' })).toBeInTheDocument();

    ask.mockResolvedValueOnce(false);
    await user.click(screen.getByRole('button', { name: 'Disconnect CLAI aaaaaaaa' }));
    expect(ask).toHaveBeenCalledWith(
      expect.stringMatching(/^CLAI aaaaaaaa and Reviews will/),
      expect.objectContaining({ title: 'Disconnect CLAI aaaaaaaa?' })
    );
  });

  it('closes on Escape, without a call and without closing what is around it', async () => {
    const user = await openSearch();
    const outside = vi.fn();
    document.addEventListener('keydown', outside);
    await user.keyboard('clai{Escape}');
    document.removeEventListener('keydown', outside);

    expect(screen.queryByRole('combobox')).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Connect workspace' })).toHaveFocus();
    expect(api.setWorkspacesConnected).not.toHaveBeenCalled();
    expect(outside.mock.calls.map(([e]) => (e as KeyboardEvent).key)).not.toContain('Escape');
  });

  it('closes on a click elsewhere, and on its own button', async () => {
    const user = await openSearch();
    await user.click(acceptSwitch());
    expect(screen.queryByRole('combobox')).not.toBeInTheDocument();
    // What was clicked still works and keeps the focus.
    expect(acceptSwitch()).toHaveFocus();
    expect(api.setRefusesWorkspaceWork).toHaveBeenCalledTimes(1);

    const button = screen.getByRole('button', { name: 'Connect workspace' });
    await user.click(button);
    expect(screen.getByRole('combobox')).toHaveFocus();
    await user.click(button);
    expect(screen.queryByRole('combobox')).not.toBeInTheDocument();
    expect(api.setWorkspacesConnected).not.toHaveBeenCalled();
  });

  it('asks before disconnecting, and only then disconnects', async () => {
    const user = await renderPanel();
    ask.mockResolvedValueOnce(false);
    await user.click(screen.getByRole('button', { name: 'Disconnect CLAI' }));
    expect(ask).toHaveBeenCalledWith(
      'CLAI and Reviews will no longer be able to ask each other for work. Work in progress continues, but its answer is not delivered unless you reconnect them before it ends.',
      { title: 'Disconnect CLAI?', kind: 'warning', okLabel: 'Disconnect', cancelLabel: 'Cancel' }
    );
    expect(api.setWorkspacesConnected).not.toHaveBeenCalled();

    ask.mockResolvedValueOnce(true);
    await user.click(screen.getByRole('button', { name: 'Disconnect CLAI' }));
    await waitFor(() => expect(connectedNames()).toEqual(['Zeta']));
    expect(api.setWorkspacesConnected.mock.calls).toEqual([['ws-1', 'clai', false]]);
    expect(screen.getByRole('button', { name: 'Connect workspace' })).toHaveFocus();
  });

  it('switches accepting work at once', async () => {
    const user = await renderPanel();
    expect(acceptSwitch()).toBeChecked();
    expect(screen.getByText('Turn off to refuse new requests for a while. The connections stay.')).toBeInTheDocument();

    await user.click(acceptSwitch());
    expect(api.setRefusesWorkspaceWork.mock.calls).toEqual([['ws-1', true]]);
    await waitFor(() => expect(acceptSwitch()).not.toBeChecked());
    expect(screen.getByText('New requests are refused, not stored. Work already accepted continues.')).toBeInTheDocument();
    expect(connectedNames()).toEqual(['CLAI', 'Zeta']);
  });

  it('shows why a change failed, over the state as it is saved now', async () => {
    const user = await renderPanel();
    api.setRefusesWorkspaceWork.mockImplementationOnce(async () => {
      // Changed elsewhere meanwhile: a copy kept from before would miss it.
      saved = saved.map((w) => (w.id === 'zeta' ? { ...w, title: 'Alpha' } : w));
      throw 'disk full';
    });
    await user.click(acceptSwitch());

    expect(await screen.findByRole('alert')).toHaveTextContent('disk full');
    expect(acceptSwitch()).toBeChecked();
    expect(connectedNames()).toEqual(['Alpha', 'CLAI']);

    // Not a message for the next refresh to erase.
    await refresh();
    expect(screen.getByRole('alert')).toHaveTextContent('disk full');

    await user.click(acceptSwitch());
    await waitFor(() => expect(acceptSwitch()).not.toBeChecked());
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('shows a failed read beside the failed change before it', async () => {
    const user = await renderPanel();
    api.setRefusesWorkspaceWork.mockRejectedValueOnce('disk full');
    api.listWorkspaces.mockRejectedValueOnce('no database');
    await user.click(acceptSwitch());
    await waitFor(() => expect(screen.getAllByRole('alert').map((a) => a.textContent)).toEqual(['disk full', 'no database']));
  });

  it('claims no state when the saved one cannot be read', async () => {
    api.listWorkspaces.mockRejectedValue('no database');
    render(<Panel />);
    expect(await screen.findByRole('alert')).toHaveTextContent('no database');
    expect(screen.queryByRole('switch')).not.toBeInTheDocument();
    expect(screen.queryByText('Not connected to any workspace.')).not.toBeInTheDocument();
  });

  it('shows a disconnect that failed half way as not connected, with the error', async () => {
    const user = await renderPanel();
    ask.mockResolvedValueOnce(true);
    api.setWorkspacesConnected.mockImplementationOnce(async () => {
      saved = saved.map((w) => (w.id === 'clai' ? { ...w, connectedWorkspaceIds: [] } : w));
      throw 'disk full';
    });
    await user.click(screen.getByRole('button', { name: 'Disconnect CLAI' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('disk full');
    expect(connectedNames()).toEqual(['Zeta']);
  });

  it('follows changes made elsewhere', async () => {
    await renderPanel();
    saved = [{ ...entry('ws-1', 'Reviews', ['zeta']), refusesWorkspaceWork: true }, entry('zeta', 'Alpha', ['ws-1'])];
    await refresh();
    expect(acceptSwitch()).not.toBeChecked();
    expect(connectedNames()).toEqual(['Alpha']);
  });

  it.each([['write', api.setWorkspacesConnected], ['read after it', api.listWorkspaces]])(
    'starts nothing else until the %s has finished',
    async (_, held) => {
      const user = await openSearch();
      const release = hold(held);
      await user.keyboard('qa{Enter}');

      await user.click(acceptSwitch());
      await user.click(screen.getByRole('button', { name: 'Disconnect CLAI' }));
      // The list still holds QA here, so an open search could change under a choice.
      await user.click(screen.getByRole('button', { name: 'Connect workspace' }));
      expect(screen.queryByRole('combobox')).toBeNull();
      expect(ask).not.toHaveBeenCalled();
      expect(api.setRefusesWorkspaceWork).not.toHaveBeenCalled();

      await release();
      expect(connectedNames()).toEqual(['CLAI', 'CLAI QA', 'Zeta']);
      await user.click(screen.getByRole('button', { name: 'Connect workspace' }));
      await user.keyboard('{ArrowDown}{Enter}');
      expect(api.setWorkspacesConnected.mock.calls).toEqual([['ws-1', 'qa', true], ['ws-1', 'half', true]]);
    }
  );

  it('changes nothing else while the disconnect question is open', async () => {
    const user = await renderPanel();
    let answer = (_: boolean) => {};
    ask.mockImplementationOnce(() => new Promise<boolean>((resolve) => { answer = resolve; }));
    await user.click(screen.getByRole('button', { name: 'Disconnect CLAI' }));
    await user.click(acceptSwitch());
    expect(api.setRefusesWorkspaceWork).not.toHaveBeenCalled();
    await act(async () => answer(false));
    await user.click(acceptSwitch());
    expect(api.setRefusesWorkspaceWork).toHaveBeenCalledTimes(1);
  });

  describe('when the list changes under an open search', () => {
    const remove = async (id: string) => {
      saved = saved.filter((w) => w.id !== id);
      await refresh();
    };
    const selected = () => screen.queryByRole('option', { selected: true })?.firstChild?.textContent;

    it('keeps the highlight on its workspace', async () => {
      const user = await openSearch();
      await user.keyboard('{ArrowDown}{ArrowDown}');
      expect(selected()).toBe('Halfway');
      await remove('qa');
      expect(selected()).toBe('Halfway');
      await user.keyboard('{Enter}');
      expect(api.setWorkspacesConnected.mock.calls).toEqual([['ws-1', 'half', true]]);
    });

    it.each([['arrowed', '{ArrowDown}'], ['first match', 'a']])('drops the highlight with its workspace (%s)', async (_, keys) => {
      const user = await openSearch();
      await user.keyboard(keys);
      expect(selected()).toBe('CLAI QA');
      await remove('qa');
      expect(selected()).toBeUndefined();
      await user.keyboard('{Enter}');
      expect(api.setWorkspacesConnected).not.toHaveBeenCalled();
    });
  });

  it('keeps the highlight when rows move under a resting pointer', async () => {
    const user = await openSearch();
    await user.keyboard('a');
    // Rows that move send enter and over, but no move.
    const rest = (name: RegExp) => {
      fireEvent.mouseOver(screen.getByRole('option', { name }));
      fireEvent.mouseEnter(screen.getByRole('option', { name }));
    };
    rest(/Halfway/);
    expect(screen.getByRole('option', { selected: true })).toHaveTextContent('CLAI QA');
    await user.keyboard('{ArrowDown}');
    rest(/CLAI QA/);
    await user.keyboard('{Enter}');
    expect(api.setWorkspacesConnected.mock.calls).toEqual([['ws-1', 'half', true]]);
  });

  it('highlights the row the pointer moves over', async () => {
    const user = await openSearch();
    await user.keyboard('a');
    await user.hover(screen.getByRole('option', { name: /Halfway/ }));
    expect(screen.getByRole('option', { selected: true })).toHaveTextContent('Halfway');
  });

  it('connects one workspace when Enter is held', async () => {
    const user = await openSearch();
    await user.keyboard('a{Enter>8/}');
    await waitFor(() => expect(connectedNames()).toContain('CLAI QA'));
    expect(api.setWorkspacesConnected).toHaveBeenCalledTimes(1);
  });

  it('does not reopen the search once a failed read recovers', async () => {
    await openSearch();
    api.listWorkspaces.mockRejectedValueOnce('no database');
    await refresh();
    expect(screen.queryByRole('switch')).toBeNull();
    await refresh();
    expect(acceptSwitch()).toBeInTheDocument();
    expect(screen.queryByRole('combobox')).toBeNull();
  });
});
