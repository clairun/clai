import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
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

const renderPanel = async () => {
  const user = userEvent.setup();
  render(<ConnectedWorkspacesPanel workspaceId="ws-1" title="Reviews" />);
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

    await user.click(acceptSwitch());
    await waitFor(() => expect(acceptSwitch()).not.toBeChecked());
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('claims no state when the saved one cannot be read', async () => {
    api.listWorkspaces.mockRejectedValue('no database');
    render(<ConnectedWorkspacesPanel workspaceId="ws-1" title="Reviews" />);
    expect(await screen.findByRole('alert')).toHaveTextContent('no database');
    expect(screen.queryByRole('switch')).not.toBeInTheDocument();
    expect(screen.queryByText('Not connected to any workspace.')).not.toBeInTheDocument();
  });
});
