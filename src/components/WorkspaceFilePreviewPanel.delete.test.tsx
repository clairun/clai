import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import * as workspaceClient from '../workspace/client';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';
import type { WorkspaceFileEntry } from '../generated/bindings';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
}));

const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);

const entry: WorkspaceFileEntry = {
  path: 'notes.txt',
  relativePath: 'notes.txt',
  name: 'notes.txt',
  viewer: 'text',
  size: null,
  updatedAt: null,
  preview: null,
};

// The page deletes the previewed file of the workspace it shows; record which.
let deleted: string[] = [];
const panelIn = (workspaceId: string) => (
  <WorkspaceFilePreviewPanel
    workspaceId={workspaceId}
    kind="artifact"
    entry={entry}
    onClose={() => {}}
    onDelete={() => deleted.push(workspaceId)}
  />
);

describe('WorkspaceFilePreviewPanel delete confirmation', () => {
  beforeEach(() => {
    deleted = [];
    readWorkspaceFile.mockReset();
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: 'notes' }));
  });

  it('deletes on the second click', async () => {
    render(panelIn('ws-a'));
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(deleted).toEqual([]);
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));
    expect(deleted).toEqual(['ws-a']);
  });

  it('asks again for the same path in another workspace', async () => {
    const { rerender } = render(panelIn('ws-a'));
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(screen.getByRole('button', { name: 'Click again to delete' })).toBeInTheDocument();

    rerender(panelIn('ws-b'));
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(deleted).toEqual([]);

    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));
    expect(deleted).toEqual(['ws-b']);
  });
});
