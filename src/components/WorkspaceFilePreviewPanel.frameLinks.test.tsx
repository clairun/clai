import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen } from '@testing-library/react';
import * as workspaceClient from '../workspace/client';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';
import type { WorkspaceFileEntry } from '../generated/bindings';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
  readWorkspaceFileBase64: vi.fn(),
  openWorkspaceArtifact: vi.fn(),
  openWorkspacePath: vi.fn(),
}));

const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);
const openWorkspaceArtifact = vi.mocked(workspaceClient.openWorkspaceArtifact);
const openWorkspacePath = vi.mocked(workspaceClient.openWorkspacePath);

const PATH = 'reports/index.html';
const TITLE = `${PATH} preview`;
const INTERNAL = 'clai-html-preview-open-artifact';

const entry: WorkspaceFileEntry = {
  path: PATH,
  relativePath: PATH,
  name: 'index.html',
  viewer: 'html',
  size: null,
  updatedAt: null,
  preview: null,
};

const onNavigate = vi.fn<(path: string, line?: number) => void>();

const panel = (navigationId: number) => (
  <WorkspaceFilePreviewPanel
    workspaceId="ws-1"
    kind="artifact"
    entry={entry}
    navigationId={navigationId}
    onClose={() => {}}
    onNavigate={onNavigate}
  />
);

// What the injected link script posts when a link in the page is clicked,
// or what any script in any window may post.
const post = (source: MessageEventSource | null, href: string) =>
  act(() => {
    window.dispatchEvent(new MessageEvent('message', { data: { type: INTERNAL, href }, source }));
  });

const frameWindow = (frame: HTMLElement) => (frame as HTMLIFrameElement).contentWindow;

describe('WorkspaceFilePreviewPanel links inside the HTML preview', () => {
  beforeEach(() => {
    onNavigate.mockReset();
    openWorkspaceArtifact.mockReset();
    openWorkspacePath.mockReset();
    readWorkspaceFile.mockReset();
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({
      path,
      viewer: 'html',
      content: '<a href="other.html">Other</a>',
    }));
  });

  it('opens another workspace file linked from the frame showing the current file', async () => {
    render(panel(1));
    const frame = await screen.findByTitle(TITLE);
    expect(frameWindow(frame)).not.toBeNull();

    await post(frameWindow(frame), 'other.html');
    await post(frameWindow(frame), 'sub/../deep/page.html#top');

    expect(onNavigate.mock.calls).toEqual([['reports/other.html'], ['reports/deep/page.html']]);
    // Previewed here, never handed to the OS.
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
    expect(openWorkspacePath).not.toHaveBeenCalled();
  });

  it('ignores link messages from any window but the current preview frame', async () => {
    const { rerender } = render(panel(1));
    const before = await screen.findByTitle(TITLE);
    const staleWindow = frameWindow(before);

    // A new activation reads the file again and mounts a new frame.
    rerender(panel(2));
    const after = await screen.findByTitle(TITLE);
    expect(after).not.toBe(before);
    expect(readWorkspaceFile).toHaveBeenCalledTimes(2);

    const unrelated = document.createElement('iframe');
    document.body.appendChild(unrelated);
    try {
      await post(staleWindow, 'other.html');
      await post(unrelated.contentWindow, 'other.html');
      await post(window, 'other.html');
      await post(null, 'other.html');
      expect(onNavigate).not.toHaveBeenCalled();
    } finally {
      unrelated.remove();
    }

    await post(frameWindow(after), 'other.html');
    expect(onNavigate.mock.calls).toEqual([['reports/other.html']]);
  });

  it('ignores the frame linking to the file it shows, so a self-link cannot reload it forever', async () => {
    const { rerender } = render(panel(1));
    const frame = await screen.findByTitle(TITLE);

    for (const href of ['index.html', './index.html', '/reports/index.html', '../reports/index.html', 'index.html#part', 'index.html?v=2']) {
      await post(frameWindow(frame), href);
    }

    expect(onNavigate).not.toHaveBeenCalled();
    expect(screen.getByTitle(TITLE)).toBe(frame);
    expect(readWorkspaceFile).toHaveBeenCalledTimes(1);

    // A deliberate activation of the same file still reloads it.
    rerender(panel(2));
    expect(await screen.findByTitle(TITLE)).not.toBe(frame);
    expect(readWorkspaceFile).toHaveBeenCalledTimes(2);
  });
});
