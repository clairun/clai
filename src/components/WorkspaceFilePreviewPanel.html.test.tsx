import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import WorkspaceFilePreviewPanel, { CodeView, MAX_HIGHLIGHT_CHARS } from './WorkspaceFilePreviewPanel';
import type { WorkspaceFileEntry } from '../generated/bindings';

// The real workspace client runs; only the Tauri transport is faked, so the
// assertions see the exact requests the backend would receive.
const mockInvoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: mockInvoke }));

type ReadRequest = { request: { workspaceId: string; path: string; completeHtml?: boolean } };

let files: Record<string, string>;
let assets: Record<string, { mime: string; base64: string } | Promise<{ mime: string; base64: string }>>;

beforeEach(() => {
  mockInvoke.mockReset();
  files = {};
  assets = {};
  mockInvoke.mockImplementation(async (command: string, args: unknown) => {
    if (command === 'workspace_read_file') {
      const { path } = (args as ReadRequest).request;
      if (!(path in files)) throw `File not found: ${path}`;
      return { path, viewer: path.endsWith('.html') ? 'html' : 'text', content: files[path] };
    }
    if (command === 'workspace_read_file_base64') {
      const { path } = (args as ReadRequest).request;
      const asset = assets[path];
      if (!asset) throw `File not found: ${path}`;
      return { path, ...(await asset) };
    }
    if (command === 'open_workspace_path') return undefined;
    throw new Error(`unexpected command ${command}`);
  });
});

const entryFor = (path: string): WorkspaceFileEntry => ({
  path,
  relativePath: path,
  name: path.slice(path.lastIndexOf('/') + 1),
  viewer: path.endsWith('.html') ? 'html' : 'text',
  size: null,
  updatedAt: null,
  preview: null,
});

const renderPanel = (path: string) => (
  <WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor(path)} onClose={() => {}} />
);

const readRequests = () => mockInvoke.mock.calls
  .filter(([command]) => command === 'workspace_read_file')
  .map(([, args]) => (args as ReadRequest).request);

const frameDoc = async (path: string) => {
  const frame = await screen.findByTitle(`${path} preview`);
  return new DOMParser().parseFromString(frame.getAttribute('srcdoc') ?? '', 'text/html');
};

describe('WorkspaceFilePreviewPanel HTML preview', () => {
  it('reads HTML whole and other files with the default request', async () => {
    files['site/index.html'] = '<h1>Hello</h1>';
    files['notes/a.txt'] = 'plain-marker';
    const { rerender } = render(renderPanel('site/index.html'));

    const doc = await frameDoc('site/index.html');
    expect(doc.querySelector('h1')?.textContent).toBe('Hello');
    // The link interceptor is the last element of the page body.
    expect(doc.body.lastElementChild?.textContent).toContain('clai-html-preview-open-artifact');

    rerender(renderPanel('notes/a.txt'));
    expect(await screen.findByText('plain-marker', { exact: false })).toBeInTheDocument();
    expect(readRequests()).toEqual([
      { workspaceId: 'ws-1', path: 'site/index.html', completeHtml: true },
      { workspaceId: 'ws-1', path: 'notes/a.txt' },
    ]);
  });

  it('embeds on-demand media only after Load media, keeping the poster meanwhile', async () => {
    const user = userEvent.setup();
    files['site/index.html'] = '<video preload="none" poster="p.png"><source src="v.mp4" type="video/mp4"></video>';
    assets['site/p.png'] = { mime: 'image/png', base64: 'UE5H' };
    assets['site/v.mp4'] = { mime: 'video/mp4', base64: 'VklE' };
    render(renderPanel('site/index.html'));

    let doc = await frameDoc('site/index.html');
    expect(doc.querySelector('video')?.getAttribute('poster')).toBe('data:image/png;base64,UE5H');
    expect(doc.querySelector('source')?.hasAttribute('src')).toBe(false);
    expect(screen.getByText(/Loading media reloads the page/)).toBeInTheDocument();
    expect(mockInvoke.mock.calls.some(([, args]) => (args as ReadRequest).request?.path === 'site/v.mp4')).toBe(false);

    await user.click(screen.getByRole('button', { name: 'Load media' }));

    await vi.waitFor(async () => {
      doc = await frameDoc('site/index.html');
      expect(doc.querySelector('source')?.getAttribute('src')).toBe('data:video/mp4;base64,VklE');
    });
    expect(screen.queryByRole('button', { name: 'Load media' })).not.toBeInTheDocument();
  });

  it('lists files it could not embed and offers the system app', async () => {
    const user = userEvent.setup();
    files['site/index.html'] = '<img src="missing.png"><p>Body</p>';
    render(renderPanel('site/index.html'));

    await frameDoc('site/index.html');
    expect(screen.getByText('1 local file couldn’t be loaded')).toBeInTheDocument();
    expect(screen.getByText('site/missing.png')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Open with the system app' }));
    expect(mockInvoke).toHaveBeenCalledWith('open_workspace_path', {
      workspaceId: 'ws-1', relPath: 'site/index.html', target: 'system',
    });
  });

  it('never shows a slower bundle for a file the user already left', async () => {
    let releaseSlow: (value: { mime: string; base64: string }) => void = () => {};
    files['a/slow.html'] = '<h1>Slow</h1><img src="big.png">';
    files['b/fast.html'] = '<h1>Fast</h1>';
    assets['a/big.png'] = new Promise((resolve) => { releaseSlow = resolve; });
    const { rerender } = render(renderPanel('a/slow.html'));
    await vi.waitFor(() => expect(mockInvoke).toHaveBeenCalledWith(
      'workspace_read_file_base64', { request: { workspaceId: 'ws-1', path: 'a/big.png' } },
    ));

    rerender(renderPanel('b/fast.html'));
    const doc = await frameDoc('b/fast.html');
    releaseSlow({ mime: 'image/png', base64: 'QklH' });
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(doc.querySelector('h1')?.textContent).toBe('Fast');
    expect(screen.queryByTitle('a/slow.html preview')).not.toBeInTheDocument();
    expect((await frameDoc('b/fast.html')).querySelector('h1')?.textContent).toBe('Fast');
  });

  it('shows why an HTML page could not be read, with the system app action', async () => {
    mockInvoke.mockImplementation(async (command: string) => {
      if (command === 'workspace_read_file') {
        throw '/w/site/huge.html is too large to preview completely (more than 10000000 bytes)';
      }
      return undefined;
    });
    render(renderPanel('site/huge.html'));

    expect(await screen.findByText(/too large to preview completely/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Open with the system app' })).toBeInTheDocument();
  });
});

describe('CodeView size limit', () => {
  it('shows text past the highlighting limit as plain text', () => {
    const content = `${'<p>row</p>\n'.repeat(Math.ceil(MAX_HIGHLIGHT_CHARS / 11))}<p>last-marker</p>`;
    expect(content.length).toBeGreaterThan(MAX_HIGHLIGHT_CHARS);

    const { container } = render(<CodeView content={content} language="markup" line={3} />);

    expect(screen.getByText(/too long to highlight/)).toBeInTheDocument();
    expect(container.querySelector('code')?.textContent).toBe(content);
    expect(container.querySelector('[data-preview-line]')).toBeNull();
  });
});
