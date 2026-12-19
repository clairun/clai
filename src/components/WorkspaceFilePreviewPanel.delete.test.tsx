import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import * as workspaceClient from '../workspace/client';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';
import type { WorkspaceFileEntry } from '../generated/bindings';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
}));

const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);

const entryFor = (path: string): WorkspaceFileEntry => ({
  path,
  relativePath: path,
  name: path,
  viewer: 'text',
  size: null,
  updatedAt: null,
  preview: null,
});

// The page deletes the previewed file of the workspace it shows; record which.
let deleted: string[] = [];
const panelIn = (workspaceId: string, { path = 'notes.txt', navigationId }: { path?: string; navigationId?: number } = {}) => (
  <WorkspaceFilePreviewPanel
    workspaceId={workspaceId}
    kind="artifact"
    entry={entryFor(path)}
    navigationId={navigationId}
    onClose={() => {}}
    onDelete={() => deleted.push(`${workspaceId}/${path}`)}
  />
);

// A keydown as the browser sends it: when nothing prevents its default, Enter
// clicks the focused button with a detail of 0. A held key repeats the
// keydown with `repeat` set.
const pressEnter = (target: HTMLElement, repeat: boolean) => {
  const keydown = new KeyboardEvent('keydown', { key: 'Enter', code: 'Enter', repeat, bubbles: true, cancelable: true });
  fireEvent(target, keydown);
  if (!keydown.defaultPrevented) fireEvent.click(target, { detail: 0 });
  return keydown;
};

describe('WorkspaceFilePreviewPanel delete confirmation', () => {
  beforeEach(() => {
    deleted = [];
    readWorkspaceFile.mockReset();
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: 'notes' }));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('deletes on the second click', async () => {
    render(panelIn('ws-a'));
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(deleted).toEqual([]);
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));
    expect(deleted).toEqual(['ws-a/notes.txt']);
  });

  it('asks again for the same path in another workspace', async () => {
    const { rerender } = render(panelIn('ws-a'));
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(screen.getByRole('button', { name: 'Click again to delete' })).toBeInTheDocument();

    rerender(panelIn('ws-b'));
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(deleted).toEqual([]);

    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));
    expect(deleted).toEqual(['ws-b/notes.txt']);
  });

  it('asks again after the same path is activated again with new bytes', async () => {
    const { rerender } = render(panelIn('ws-a', { navigationId: 1 }));
    await screen.findByText('notes');
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(screen.getByRole('button', { name: 'Click again to delete' })).toBeInTheDocument();

    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: 'replacement' }));
    rerender(panelIn('ws-a', { navigationId: 2 }));
    await screen.findByText('replacement');

    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(deleted).toEqual([]);
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));
    expect(deleted).toEqual(['ws-a/notes.txt']);
  });

  it.each([
    ['another workspace', panelIn('ws-b', { navigationId: 1 })],
    ['another file', panelIn('ws-a', { path: 'other.txt', navigationId: 1 })],
  ])('asks again on a return within 3 s from %s to the same activation', async (_label, elsewhere) => {
    const { rerender } = render(panelIn('ws-a', { navigationId: 1 }));
    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(screen.getByRole('button', { name: 'Click again to delete' })).toBeInTheDocument();

    rerender(elsewhere);
    rerender(panelIn('ws-a', { navigationId: 1 }));

    await userEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(deleted).toEqual([]);
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));
    expect(deleted).toEqual(['ws-a/notes.txt']);
  });

  it('disarms after 3 s', async () => {
    vi.useFakeTimers();
    render(panelIn('ws-a'));
    await act(async () => {});
    fireEvent.click(screen.getByRole('button', { name: 'Delete file' }));

    act(() => {
      vi.advanceTimersByTime(2999);
    });
    expect(screen.getByRole('button', { name: 'Click again to delete' })).toBeInTheDocument();
    act(() => {
      vi.advanceTimersByTime(1);
    });
    fireEvent.click(screen.getByRole('button', { name: 'Delete file' }));
    expect(deleted).toEqual([]);
  });

  it('arms but never deletes while Enter is held', () => {
    render(panelIn('ws-a'));
    const button = screen.getByRole('button', { name: 'Delete file' });
    button.focus();

    expect(pressEnter(button, false).defaultPrevented).toBe(false);
    expect(button).toHaveAccessibleName('Click again to delete');
    expect(pressEnter(button, true).defaultPrevented).toBe(true);
    expect(pressEnter(button, true).defaultPrevented).toBe(true);
    expect(deleted).toEqual([]);

    // A separate press is the second deliberate action.
    fireEvent.keyUp(button, { key: 'Enter', code: 'Enter' });
    expect(pressEnter(button, false).defaultPrevented).toBe(false);
    expect(deleted).toEqual(['ws-a/notes.txt']);
  });
});
