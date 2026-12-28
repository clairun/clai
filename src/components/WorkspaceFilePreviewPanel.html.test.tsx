import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import WorkspaceFilePreviewPanel, { CodeView, MAX_HIGHLIGHT_CHARS } from './WorkspaceFilePreviewPanel';
import { MAX_ELEMENTS, MAX_REFERENCES } from '../utils/htmlBundle';
import styles from './WorkspaceFilePreviewPanel.module.css';
import type { WorkspaceFileEntry } from '../generated/bindings';

// The real workspace client runs; only the Tauri transport is faked, so the
// assertions see the exact requests the backend would receive.
const mockInvoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: mockInvoke }));
// Charts render through a stand-in; only which view the panel picks matters here.
vi.mock('./Chat/VegaChart', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./Chat/VegaChart')>()),
  default: ({ source }: { source: string }) => <div data-testid="vega-chart">{source}</div>,
}));

type ReadRequest = { request: { workspaceId: string; path: string; completeHtml?: boolean } };

let files: Record<string, string>;
// The viewer the backend reports, by the file a path resolves to.
let viewers: Record<string, string>;
let assets: Record<string, { mime: string; base64: string } | Promise<{ mime: string; base64: string }>>;

beforeEach(() => {
  mockInvoke.mockReset();
  files = {};
  viewers = {};
  assets = {};
  mockInvoke.mockImplementation(async (command: string, args: unknown) => {
    if (command === 'workspace_read_file') {
      const { path } = (args as ReadRequest).request;
      if (!(path in files)) throw `File not found: ${path}`;
      return { path, viewer: viewers[path] ?? (path.endsWith('.html') ? 'html' : 'text'), content: files[path] };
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
  it('asks for complete HTML on every read and lets the backend decide', async () => {
    files['site/index.html'] = '<h1>Hello</h1>';
    files['notes/a.txt'] = 'plain-marker';
    const { rerender } = render(renderPanel('site/index.html'));

    const doc = await frameDoc('site/index.html');
    expect(doc.querySelector('h1')?.textContent).toBe('Hello');
    // The link interceptor is the last element of the page body.
    expect(doc.body.lastElementChild?.textContent).toContain('clai-html-preview-open-artifact');
    expect(doc.body.lastElementChild?.textContent).toContain('clai-html-preview-selection');

    rerender(renderPanel('notes/a.txt'));
    expect(await screen.findByText('plain-marker', { exact: false })).toBeInTheDocument();
    expect(readRequests()).toEqual([
      { workspaceId: 'ws-1', path: 'site/index.html', completeHtml: true },
      { workspaceId: 'ws-1', path: 'notes/a.txt', completeHtml: true },
    ]);
  });

  it('previews a non-HTML name that resolves to a page, in full', async () => {
    // A `.txt` link to a page: the backend reports it as HTML and, asked for
    // complete HTML, returns all of it rather than the first 200,000 bytes.
    // Text, not elements, makes it long: elements only slow the bundle.
    files['site/link.txt'] = `<h1>Linked</h1><p>${'row '.repeat(50_000)}</p><p id="end">end-marker</p>`;
    viewers['site/link.txt'] = 'html';
    render(renderPanel('site/link.txt'));

    const doc = await frameDoc('site/link.txt');
    expect(doc.querySelector('h1')?.textContent).toBe('Linked');
    expect(doc.getElementById('end')?.textContent).toBe('end-marker');
    expect(readRequests()).toEqual([{ workspaceId: 'ws-1', path: 'site/link.txt', completeHtml: true }]);
  });

  it('shows the backend error for a non-HTML name that resolves to a page too large to read', async () => {
    // Tauri rejects with the command's `Err(String)` as a plain string.
    mockInvoke.mockImplementation(async (command: string) => {
      if (command === 'workspace_read_file') {
        throw '/w/site/page.html is too large to preview completely (more than 10000000 bytes)';
      }
      return undefined;
    });
    render(renderPanel('site/link.txt'));

    expect(await screen.findByText(/too large to preview completely/)).toBeInTheDocument();
    expect(screen.queryByTitle('site/link.txt preview')).not.toBeInTheDocument();
  });

  it.each([
    ['a Markdown name resolving to HTML', 'notes/doc.md', 'html', '# Doc-marker\n<script>window.ran = 1</script>'],
    ['an HTML name resolving to Markdown', 'site/page.html', 'markdown', '# Doc-marker'],
  ])('renders %s as Markdown, never in the script frame', async (_case, path, viewer, content) => {
    files[path] = content;
    viewers[path] = viewer;
    const { container } = render(renderPanel(path));

    expect(await screen.findByRole('heading', { name: 'Doc-marker' })).toBeInTheDocument();
    expect(container.querySelector('iframe')).toBeNull();
    expect(container.querySelector('[data-quote-source]')).not.toBeNull();
    expect(readRequests()).toEqual([{ workspaceId: 'ws-1', path, completeHtml: true }]);
  });

  it.each([
    ['a chart spec name resolving to HTML', 'charts/c.vl.json', 'html'],
    ['an HTML name resolving to a chart spec', 'site/chart.html', 'vega-lite'],
  ])('renders %s as a chart, never in the script frame', async (_case, path, viewer) => {
    files[path] = '{"mark":"bar","data":{"values":[]}}';
    viewers[path] = viewer;
    const { container } = render(renderPanel(path));

    expect(await screen.findByTestId('vega-chart')).toHaveTextContent('"mark":"bar"');
    expect(container.querySelector('iframe')).toBeNull();
  });

  it.each([
    ['page', 'site/index.html', '<h1>Hello</h1>'],
    ['chart', 'charts/c.vl.json', '{"mark":"bar"}'],
  ])('marks the source of a %s for quoting, not its preview', async (_kind, path, content) => {
    files[path] = content;
    const { container } = render(renderPanel(path));
    await waitFor(() => expect(container.querySelector('iframe, [data-testid="vega-chart"]')).not.toBeNull());
    expect(container.querySelector('[data-quote-source]')).toBeNull();

    await userEvent.click(screen.getByRole('button', { name: 'Source' }));
    expect(container.querySelector('[data-quote-source]')).toHaveAttribute('data-quote-source', path);
  });

  it('shows the source with the reason when a page has too many references to preview', async () => {
    files['site/big.html'] = `<style>${'.x{background:url(a.png)}'.repeat(MAX_REFERENCES + 1)}</style><p>end</p>`;
    assets['site/a.png'] = { mime: 'image/png', base64: 'QUJD' };
    render(renderPanel('site/big.html'));

    expect(await screen.findByText(/too many to preview\. Its source is shown instead\./, {}, { timeout: 5000 }))
      .toBeInTheDocument();
    expect(screen.queryByTitle('site/big.html preview')).not.toBeInTheDocument();
    expect(screen.getByText(/too long to highlight/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Open with the system app' })).toBeInTheDocument();
  });

  it('shows the source with the reason when a page has too many elements to preview', async () => {
    files['site/dense.html'] = `<h1>Dense</h1><!--${'<a'.repeat(MAX_ELEMENTS)}-->`;
    render(renderPanel('site/dense.html'));

    expect(await screen.findByText(/elements, too many to preview\. Its source is shown instead\./))
      .toBeInTheDocument();
    expect(screen.queryByTitle('site/dense.html preview')).not.toBeInTheDocument();
    expect(screen.getByText(/too long to highlight/)).toBeInTheDocument();
  });

  it('shows the source with the reason, reading no files, when a page uses declarative shadow DOM', async () => {
    files['site/shadow.html'] = '<img src="a.png" alt=""><div><template shadowrootmode="open">'
      + '<video preload="none" controls><source src="clip.webm"><source src="https://cdn.example/movie"></video>'
      + '</template></div>';
    assets['site/a.png'] = { mime: 'image/png', base64: 'QUJD' };
    assets['site/clip.webm'] = { mime: 'video/webm', base64: 'V0VCTQ==' };
    const { container } = render(renderPanel('site/shadow.html'));

    const notice = await screen.findByText(/declarative shadow DOM .*Its source is shown instead\./);
    expect(container.querySelector('iframe')).toBeNull();
    // The source can be quoted, the notice above it cannot.
    expect(container.querySelector('code')!.closest('[data-quote-source]')).toHaveAttribute(
      'data-quote-source',
      'site/shadow.html'
    );
    expect(notice.closest('[data-quote-source]')).toBeNull();
    expect(screen.getByRole('button', { name: 'Open with the system app' })).toBeInTheDocument();
    expect(mockInvoke.mock.calls.filter(([command]) => command === 'workspace_read_file_base64')).toEqual([]);
  });

  it('keeps an HTML name that resolves to another file in the HTML views', async () => {
    const user = userEvent.setup();
    files['site/page.html'] = 'Plain notes <b>bold</b>';
    viewers['site/page.html'] = 'text';
    render(renderPanel('site/page.html'));

    const doc = await frameDoc('site/page.html');
    expect(doc.querySelector('b')?.textContent).toBe('bold');
    expect(readRequests()).toEqual([{ workspaceId: 'ws-1', path: 'site/page.html', completeHtml: true }]);

    await user.click(screen.getByRole('button', { name: 'Source' }));
    expect(await screen.findByText(/Plain notes/)).toBeInTheDocument();
  });

  it('embeds on-demand media only after Load media, keeping the poster meanwhile', async () => {
    const user = userEvent.setup();
    files['site/index.html'] = '<video preload="none" poster="p.png"><source src="v.mp4" type="video/mp4"></video>';
    assets['site/p.png'] = { mime: 'image/png', base64: 'UE5H' };
    assets['site/v.mp4'] = { mime: 'video/mp4', base64: 'VklE' };
    render(renderPanel('site/index.html'));

    let doc = await frameDoc('site/index.html');
    expect(doc.querySelector('video')?.getAttribute('poster')).toBe('data:image/png;base64,UE5H');
    // The deferred <source> is gone, so the frame has no sourceless element to error on.
    expect(doc.querySelector('source')).toBeNull();
    expect(screen.getByText(/Loading media reloads the page/)).toBeInTheDocument();
    expect(mockInvoke.mock.calls.some(([, args]) => (args as ReadRequest).request?.path === 'site/v.mp4')).toBe(false);

    await user.click(screen.getByRole('button', { name: 'Load media' }));

    await waitFor(async () => {
      doc = await frameDoc('site/index.html');
      expect(doc.querySelector('source')?.getAttribute('src')).toBe('data:video/mp4;base64,VklE');
    });
    expect(screen.queryByRole('button', { name: 'Load media' })).not.toBeInTheDocument();
  });

  it('keeps a remote fallback out of the frame until Load media, then puts it after the local source', async () => {
    const user = userEvent.setup();
    const fallback = 'http://127.0.0.1:8800/fallback.mp4';
    files['site/index.html'] = `<video preload="none"><source src="v.webm"><source src="${fallback}"></video>`;
    assets['site/v.webm'] = { mime: 'video/webm', base64: 'V0VCTQ==' };
    render(renderPanel('site/index.html'));

    const frame = await screen.findByTitle('site/index.html preview');
    // Nothing in the frame can be played or preloaded from the network.
    expect(frame.getAttribute('srcdoc')).not.toContain(fallback);

    await user.click(screen.getByRole('button', { name: 'Load media' }));

    await waitFor(async () => {
      const doc = await frameDoc('site/index.html');
      expect([...doc.querySelectorAll('source')].map((source) => source.getAttribute('src')))
        .toEqual(['data:video/webm;base64,V0VCTQ==', fallback]);
    });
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

  it('shows why the system app was refused', async () => {
    const user = userEvent.setup();
    const refusal = 'CLAI does not open programs, scripts, installers or shortcuts: site/index.html';
    files['site/index.html'] = '<img src="missing.png"><p>Body</p>';
    render(renderPanel('site/index.html'));
    await frameDoc('site/index.html');
    mockInvoke.mockImplementation(async () => { throw refusal; });

    await user.click(screen.getByRole('button', { name: 'Open with the system app' }));

    expect(await screen.findByText(refusal)).toBeInTheDocument();
  });

  it.each(['Open with the system app', 'Open in editor'])(
    'keeps a late failure of "%s" off the file opened next',
    async (button) => {
      const user = userEvent.setup();
      files['site/index.html'] = '<img src="missing.png"><p>Body</p>';
      files['notes/a.txt'] = 'plain-marker';
      const { rerender } = render(renderPanel('site/index.html'));
      await frameDoc('site/index.html');
      let refuse: (reason: string) => void = () => {};
      const read = mockInvoke.getMockImplementation()!;
      mockInvoke.mockImplementation((command: string, args: unknown) =>
        command === 'open_workspace_path'
          ? new Promise((_resolve, reject) => { refuse = reject; })
          : read(command, args));

      await user.click(screen.getByRole('button', { name: button }));
      rerender(renderPanel('notes/a.txt'));
      expect(await screen.findByText('plain-marker')).toBeInTheDocument();
      await act(async () => { refuse('CLAI does not open programs: site/index.html'); });

      expect(screen.getByText('plain-marker')).toBeInTheDocument();
      expect(screen.queryByText(/does not open programs/)).not.toBeInTheDocument();
    },
  );

  it('never shows a slower bundle for a file the user already left', async () => {
    let releaseSlow: (value: { mime: string; base64: string }) => void = () => {};
    files['a/slow.html'] = '<h1>Slow</h1><img src="big.png">';
    files['b/fast.html'] = '<h1>Fast</h1>';
    assets['a/big.png'] = new Promise((resolve) => { releaseSlow = resolve; });
    const { rerender } = render(renderPanel('a/slow.html'));
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith(
      'workspace_read_file_base64', { request: { workspaceId: 'ws-1', path: 'a/big.png' } },
    ));

    rerender(renderPanel('b/fast.html'));
    const doc = await frameDoc('b/fast.html');
    await act(async () => {
      releaseSlow({ mime: 'image/png', base64: 'QklH' });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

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
  const rows = Math.ceil(MAX_HIGHLIGHT_CHARS / 11);
  const content = `${'<p>row</p>\n'.repeat(rows)}<p>last-marker</p>`;

  it('shows text past the highlighting limit as plain text', () => {
    expect(content.length).toBeGreaterThan(MAX_HIGHLIGHT_CHARS);

    const { container } = render(<CodeView content={content} language="markup" />);

    expect(screen.getByText(/too long to highlight/)).toBeInTheDocument();
    expect(container.querySelector('code')?.textContent).toBe(content);
    expect(container.querySelector('[data-preview-line]')).toBeNull();
  });

  it.each([
    ['an inner line', 3, '<p>row</p>'],
    ['the last line', rows + 1, '<p>last-marker</p>'],
  ])('marks and scrolls to %s of plain text', (_case, line, text) => {
    const scrollIntoView = vi.spyOn(Element.prototype, 'scrollIntoView').mockImplementation(() => {});
    try {
      const { container } = render(<CodeView content={content} language="markup" line={line} />);

      const target = container.querySelector('[data-preview-line]');
      expect(target).toHaveAttribute('data-preview-line', String(line));
      expect(target).toHaveTextContent(text, { normalizeWhitespace: false });
      expect(target).toHaveClass(styles.targetLine!);
      expect(container.querySelector('code')?.textContent).toBe(content);
      expect(scrollIntoView.mock.contexts).toEqual([target]);
    } finally {
      scrollIntoView.mockRestore();
    }
  });

  it('highlights pretty JSON that grows past the limit from a file within it', async () => {
    // Deep nesting: a small file whose indentation grows quadratically.
    const depth = 400;
    files['data/deep.json'] = `${'['.repeat(depth)}${']'.repeat(depth)}`;
    const pretty = JSON.stringify(JSON.parse(files['data/deep.json']), null, 2);
    expect(pretty.length).toBeGreaterThan(MAX_HIGHLIGHT_CHARS);

    const { container } = render(renderPanel('data/deep.json'));

    await waitFor(() => expect(container.querySelector('code')?.textContent).toContain(' '.repeat(2 * (depth - 1))));
    expect(screen.queryByText(/too long to highlight/)).not.toBeInTheDocument();
  }, 30_000);

  it('marks no line past the end of plain text', () => {
    const { container } = render(<CodeView content={content} language="markup" line={rows + 2} />);

    expect(container.querySelector('[data-preview-line]')).toBeNull();
    expect(container.querySelector('code')?.textContent).toBe(content);
  });
});
