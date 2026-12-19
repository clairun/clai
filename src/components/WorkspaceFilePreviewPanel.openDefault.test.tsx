import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, within } from '@testing-library/react';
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
});
