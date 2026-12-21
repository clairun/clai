import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, waitFor } from '@testing-library/react';
import * as workspaceClient from '../workspace/client';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';
import styles from './WorkspaceFilePreviewPanel.module.css';
import type { WorkspaceFileContent, WorkspaceFileEntry } from '../generated/bindings';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
  readWorkspaceFileBase64: vi.fn(),
}));

const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);
const readWorkspaceFileBase64 = vi.mocked(workspaceClient.readWorkspaceFileBase64);

const entryFor = (path: string, viewer = 'text'): WorkspaceFileEntry => ({
  path,
  relativePath: path,
  name: path.slice(path.lastIndexOf('/') + 1),
  viewer,
  size: null,
  updatedAt: null,
  preview: null,
});

// What the panel receives from the page. Each call builds a fresh entry, as
// the page's details poll does; only `navigationId` marks an activation.
const panel = (navigationId: number, { workspaceId = 'ws-1', path = 'notes.txt', viewer = 'text', line }: {
  workspaceId?: string;
  path?: string;
  viewer?: string;
  line?: number;
} = {}) => (
  <WorkspaceFilePreviewPanel
    workspaceId={workspaceId}
    kind="artifact"
    entry={entryFor(path, viewer)}
    line={line}
    navigationId={navigationId}
    onClose={() => {}}
  />
);

// The file on disk, per workspace: every read returns what is there now.
let disk: Record<string, string> = {};
const onDisk = async (workspaceId: string, path: string): Promise<WorkspaceFileContent> => {
  const content = disk[`${workspaceId}/${path}`];
  if (content === undefined) throw new Error(`File not found: ${path}`);
  const viewer = path.endsWith('.html') ? 'html' : path.endsWith('.md') ? 'markdown' : 'text';
  return { path, viewer, content };
};

// A read the test answers later, with the content as it was when it was asked.
const heldRead = () => {
  let answer: (content: string) => void = () => {};
  readWorkspaceFile.mockImplementationOnce(
    (_workspaceId, path) => new Promise((resolve) => {
      answer = (content) => resolve({ path, viewer: 'text', content });
    }),
  );
  return (content: string) => act(async () => answer(content));
};

const reads = () => readWorkspaceFile.mock.calls.length;

describe('WorkspaceFilePreviewPanel refresh on activation', () => {
  beforeEach(() => {
    disk = {};
    readWorkspaceFile.mockReset();
    readWorkspaceFile.mockImplementation(onDisk);
    readWorkspaceFileBase64.mockReset();
    Element.prototype.scrollIntoView = vi.fn();
  });

  it('reads the open file again on each activation, and only then', async () => {
    disk['ws-1/notes.txt'] = 'version one';
    const { rerender } = render(panel(1));
    expect(await screen.findByText('version one', { exact: false })).toBeInTheDocument();
    const region = screen.getByRole('region', { name: 'Artifact: notes.txt' });

    // An agent rewrites the file with the same length; the page re-renders.
    disk['ws-1/notes.txt'] = 'version two';
    rerender(panel(1));
    rerender(panel(1));
    expect(reads()).toBe(1);
    expect(screen.getByText('version one', { exact: false })).toBeInTheDocument();

    rerender(panel(2));

    expect(await screen.findByText('version two', { exact: false })).toBeInTheDocument();
    expect(screen.queryByText('version one', { exact: false })).toBeNull();
    expect(screen.getByRole('region', { name: 'Artifact: notes.txt' })).toBe(region);
    expect(readWorkspaceFile).toHaveBeenCalledTimes(2);
    expect(readWorkspaceFile).toHaveBeenLastCalledWith('ws-1', 'notes.txt', { completeHtml: true });
  });

  it('keeps the linked line on a refresh, showing its new text', async () => {
    disk['ws-1/notes.txt'] = 'first\nsecond\nthird';
    const { rerender } = render(panel(1, { line: 2 }));
    expect(await screen.findByText('second')).toBeInTheDocument();

    disk['ws-1/notes.txt'] = 'first\nchanged\nthird';
    rerender(panel(2, { line: 2 }));

    const target = (await screen.findByText('changed')).closest('[data-preview-line]');
    expect(target).toHaveAttribute('data-preview-line', '2');
    expect(target).toHaveClass(styles.targetLine!);
    expect(Element.prototype.scrollIntoView).toHaveBeenLastCalledWith({ block: 'center' });
  });

  it('never lets an older read replace the content of a newer activation', async () => {
    disk['ws-1/notes.txt'] = 'version one';
    const { rerender } = render(panel(1));
    expect(await screen.findByText('version one', { exact: false })).toBeInTheDocument();

    const second = heldRead();
    rerender(panel(2));
    const third = heldRead();
    rerender(panel(3));

    await third('version three');
    expect(screen.getByText('version three', { exact: false })).toBeInTheDocument();
    await second('version two');

    expect(screen.getByText('version three', { exact: false })).toBeInTheDocument();
    expect(screen.queryByText('version two', { exact: false })).toBeNull();
  });

  it('drops a read for the workspace it left', async () => {
    const alpha = heldRead();
    const { rerender } = render(panel(1, { workspaceId: 'ws-a' }));
    disk['ws-b/notes.txt'] = 'beta notes';
    rerender(panel(1, { workspaceId: 'ws-b' }));
    expect(await screen.findByText('beta notes', { exact: false })).toBeInTheDocument();

    await alpha('alpha notes');

    expect(screen.getByText('beta notes', { exact: false })).toBeInTheDocument();
    expect(screen.queryByText('alpha notes', { exact: false })).toBeNull();
    expect(readWorkspaceFile.mock.calls).toEqual([
      ['ws-a', 'notes.txt', { completeHtml: true }],
      ['ws-b', 'notes.txt', { completeHtml: true }],
    ]);
  });

  it('shows why a file deleted since it opened can no longer be read', async () => {
    disk['ws-1/notes.txt'] = 'version one';
    const { rerender } = render(panel(1));
    expect(await screen.findByText('version one', { exact: false })).toBeInTheDocument();

    delete disk['ws-1/notes.txt'];
    rerender(panel(2));

    expect(await screen.findByText('File not found: notes.txt')).toBeInTheDocument();
    expect(screen.queryByText('version one', { exact: false })).toBeNull();
  });

  it('rebuilds an HTML preview when only an image it links changed', async () => {
    disk['ws-1/reports/page.html'] = '<img src="chart.png">';
    let chart = 'QUFBQQ'; // the chart as first drawn
    readWorkspaceFileBase64.mockImplementation(async (_workspaceId, path) => ({ path, mime: 'image/png', base64: chart }));
    const html = { path: 'reports/page.html', viewer: 'html' };
    const { rerender } = render(panel(1, html));
    const frame = () => screen.getByTitle('reports/page.html preview');
    await waitFor(() => expect(frame().getAttribute('srcdoc')).toContain('data:image/png;base64,QUFBQQ'));

    chart = 'QkJCQg'; // redrawn by an agent; the page itself is unchanged
    rerender(panel(1, html));
    expect(readWorkspaceFileBase64).toHaveBeenCalledTimes(1);
    rerender(panel(2, html));

    await waitFor(() => expect(frame().getAttribute('srcdoc')).toContain('data:image/png;base64,QkJCQg'));
    expect(frame().getAttribute('srcdoc')).not.toContain('QUFBQQ');
    expect(readWorkspaceFileBase64).toHaveBeenCalledTimes(2);
    expect(readWorkspaceFileBase64).toHaveBeenLastCalledWith('ws-1', 'reports/chart.png');
  });

  // The page keeps the panel mounted when it switches to a workspace that
  // has a file open too: the first commit with the new workspace still holds
  // the old workspace's read.
  it.each([
    { path: 'reports/page.html', viewer: 'html', content: '<img src="chart.png">' },
    { path: 'reports/page.md', viewer: 'markdown', content: '![chart](chart.png)' },
  ])('never shows $viewer from the workspace it left, nor reads its assets in the new one', async (file) => {
    disk[`ws-a/${file.path}`] = file.content;
    readWorkspaceFileBase64.mockImplementation(async (_workspaceId, path) => ({ path, mime: 'image/png', base64: 'QUFBQQ' }));
    // Workspace A's page: the bundled frame, or the image in the Markdown.
    const shownFromA = () => screen.queryByTitle(`${file.path} preview`) ?? screen.queryByAltText('chart');
    const { rerender } = render(panel(1, { workspaceId: 'ws-a', path: file.path, viewer: file.viewer }));
    await waitFor(() => expect(shownFromA()).not.toBeNull());
    expect(readWorkspaceFileBase64).toHaveBeenCalledWith('ws-a', 'reports/chart.png');
    const before = readWorkspaceFileBase64.mock.calls.length;

    // Workspace B has the same file open; its read has not answered yet.
    heldRead();
    rerender(panel(1, { workspaceId: 'ws-b', path: file.path, viewer: file.viewer }));

    expect(shownFromA()).toBeNull();
    expect(screen.getByText('Loading…')).toBeInTheDocument();
    await act(async () => {});
    await act(async () => {});
    expect(readWorkspaceFileBase64.mock.calls.slice(before)).toEqual([]);
    expect(readWorkspaceFile).toHaveBeenLastCalledWith('ws-b', file.path, { completeHtml: true });
  });
});
