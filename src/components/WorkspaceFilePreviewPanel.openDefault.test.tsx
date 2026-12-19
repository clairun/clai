import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import * as workspaceClient from '../workspace/client';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';
import type { WorkspaceFileEntry } from '../generated/bindings';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
  openWorkspaceArtifact: vi.fn(),
  openWorkspacePath: vi.fn(),
}));

const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);
const openWorkspaceArtifact = vi.mocked(workspaceClient.openWorkspaceArtifact);
const openWorkspacePath = vi.mocked(workspaceClient.openWorkspacePath);

const entryFor = (path: string): WorkspaceFileEntry => ({
  path,
  relativePath: path,
  name: path.slice(path.lastIndexOf('/') + 1),
  viewer: 'text',
  size: null,
  updatedAt: null,
  preview: null,
});

// The panel as the workspace page renders it: the page passes a new
// workspace to the same panel instance on a switch.
const panelIn = (workspaceId: string, path = 'notes/raw data.txt') => (
  <WorkspaceFilePreviewPanel workspaceId={workspaceId} kind="artifact" entry={entryFor(path)} onClose={() => {}} />
);

const renderPanel = (kind: 'artifact' | 'memory' = 'artifact', path = 'notes/raw data.txt') =>
  render(<WorkspaceFilePreviewPanel workspaceId="ws-1" kind={kind} entry={entryFor(path)} onClose={() => {}} />);

describe('WorkspaceFilePreviewPanel — Open in default app', () => {
  beforeEach(() => {
    readWorkspaceFile.mockReset();
    openWorkspaceArtifact.mockReset();
    openWorkspacePath.mockReset();
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: 'marker-text' }));
  });

  it('sits right after the editor button for an artifact', async () => {
    renderPanel();
    await screen.findByText('marker-text', { exact: false });

    const buttons = within(screen.getByRole('region')).getAllByRole('button');
    const editor = buttons.findIndex((button) => button.getAttribute('aria-label') === 'Open in editor');
    expect(buttons[editor + 1]).toHaveAccessibleName('Open in default app');
  });

  it('is not offered for a memory', async () => {
    renderPanel('memory', '.clai/memory/notes.md');
    await screen.findByText('marker-text', { exact: false });

    expect(screen.queryByRole('button', { name: 'Open in default app' })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Open in editor' })).toBeInTheDocument();
  });

  it('opens the artifact once in manual mode and keeps the preview', async () => {
    const user = userEvent.setup();
    openWorkspaceArtifact.mockResolvedValue('opened');
    renderPanel();
    await screen.findByText('marker-text', { exact: false });

    await user.click(screen.getByRole('button', { name: 'Open in default app' }));

    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
    expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', 'notes/raw data.txt', 'manual');
    expect(openWorkspacePath).not.toHaveBeenCalled();
    expect(readWorkspaceFile).toHaveBeenCalledTimes(1);
    expect(screen.getByText('marker-text', { exact: false })).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('opens from the keyboard', async () => {
    const user = userEvent.setup();
    openWorkspaceArtifact.mockResolvedValue('opened');
    renderPanel();
    await screen.findByText('marker-text', { exact: false });

    screen.getByRole('button', { name: 'Open in default app' }).focus();
    await user.keyboard('{Enter}');

    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
  });

  it('shows a refusal above the preview without replacing it', async () => {
    const user = userEvent.setup();
    openWorkspaceArtifact.mockRejectedValue('Refusing to open launchable file: notes/raw data.txt');
    renderPanel();
    await screen.findByText('marker-text', { exact: false });

    await user.click(screen.getByRole('button', { name: 'Open in default app' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('Refusing to open launchable file: notes/raw data.txt');
    expect(screen.getByText('marker-text', { exact: false })).toBeInTheDocument();
    expect(openWorkspacePath).not.toHaveBeenCalled();
  });

  it('drops the failure when another file opens', async () => {
    const user = userEvent.setup();
    openWorkspaceArtifact.mockRejectedValue(new Error('No such file'));
    const { rerender } = renderPanel();
    await screen.findByText('marker-text', { exact: false });
    await user.click(screen.getByRole('button', { name: 'Open in default app' }));
    await screen.findByRole('alert');

    // The new file's read settles inside act.
    await act(async () => {
      rerender(<WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor('other.txt')} onClose={() => {}} />);
    });

    expect(readWorkspaceFile).toHaveBeenLastCalledWith('ws-1', 'other.txt');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('ignores a second click while the first open is pending', async () => {
    const user = userEvent.setup();
    let settle: (value: 'opened') => void = () => {};
    openWorkspaceArtifact.mockImplementation(() => new Promise((resolve) => { settle = resolve; }));
    renderPanel();
    await screen.findByText('marker-text', { exact: false });
    const button = screen.getByRole('button', { name: 'Open in default app' });

    await user.click(button);
    expect(button).toBeDisabled();
    await user.click(button);
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);

    await act(async () => settle('opened'));
    expect(button).toBeEnabled();
  });

  it('dispatches nothing on mount or re-render', async () => {
    const { rerender } = renderPanel();
    await screen.findByText('marker-text', { exact: false });
    rerender(<WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor('notes/raw data.txt')} onClose={() => {}} />);

    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });

  it('keeps the editor button on its own route', async () => {
    const user = userEvent.setup();
    openWorkspacePath.mockResolvedValue(undefined);
    renderPanel();
    await screen.findByText('marker-text', { exact: false });

    await user.click(screen.getByRole('button', { name: 'Open in editor' }));

    expect(openWorkspacePath).toHaveBeenCalledWith('ws-1', 'notes/raw data.txt', 'editor');
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });

  it('opens once for the second click of a double click that lands after the first open settled', async () => {
    const user = userEvent.setup();
    openWorkspaceArtifact.mockResolvedValue('opened');
    renderPanel();
    await screen.findByText('marker-text', { exact: false });
    const button = screen.getByRole('button', { name: 'Open in default app' });

    await user.click(button);
    await act(async () => {});
    expect(button).toBeEnabled();
    fireEvent.click(button, { detail: 2 });
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);

    // A later, separate click is a new request.
    await user.click(button);
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
  });

  describe('the same path in another workspace', () => {
    const path = 'notes/raw data.txt';

    it('is not held up by an open pending in the first workspace, nor released by its answer', async () => {
      const user = userEvent.setup();
      const answers: Array<(value: 'opened') => void> = [];
      openWorkspaceArtifact.mockImplementation(() => new Promise((resolve) => { answers.push(resolve); }));
      const { rerender } = render(panelIn('ws-1'));
      await screen.findByText('marker-text', { exact: false });
      const button = screen.getByRole('button', { name: 'Open in default app' });
      await user.click(button);
      expect(button).toBeDisabled();

      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      expect(button).toBeEnabled();
      expect(button).toHaveAttribute('title', 'Open in default app');
      await user.click(button);
      expect(openWorkspaceArtifact.mock.calls).toEqual([
        ['ws-1', path, 'manual'],
        ['ws-2', path, 'manual'],
      ]);

      await act(async () => answers[0]?.('opened'));
      expect(button).toBeDisabled();
      await act(async () => answers[1]?.('opened'));
      expect(button).toBeEnabled();
    });

    it('does not show a failure that arrives after the switch', async () => {
      const user = userEvent.setup();
      let fail: (reason: string) => void = () => {};
      openWorkspaceArtifact.mockImplementationOnce(() => new Promise((_resolve, reject) => { fail = reject; }));
      const { rerender } = render(panelIn('ws-1'));
      await screen.findByText('marker-text', { exact: false });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));

      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      await act(async () => fail('No application is associated with this file'));
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();

      await act(async () => {
        rerender(panelIn('ws-1'));
      });
      expect(screen.getByRole('alert')).toHaveTextContent('No application is associated with this file');
    });

    it('keeps the failure of each workspace to itself', async () => {
      const user = userEvent.setup();
      let failFirst: (reason: string) => void = () => {};
      openWorkspaceArtifact.mockImplementationOnce(() => new Promise((_resolve, reject) => { failFirst = reject; }));
      openWorkspaceArtifact.mockRejectedValueOnce('Refusing to open launchable file in ws-2');
      const { rerender } = render(panelIn('ws-1'));
      await screen.findByText('marker-text', { exact: false });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));

      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));
      expect(await screen.findByRole('alert')).toHaveTextContent('Refusing to open launchable file in ws-2');

      // The first workspace's late failure leaves this one's in place.
      await act(async () => failFirst('Failed in ws-1'));
      expect(screen.getByRole('alert')).toHaveTextContent('Refusing to open launchable file in ws-2');

      await act(async () => {
        rerender(panelIn('ws-1'));
      });
      expect(screen.getByRole('alert')).toHaveTextContent('Failed in ws-1');
      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      expect(screen.getByRole('alert')).toHaveTextContent('Refusing to open launchable file in ws-2');
    });
  });
});
