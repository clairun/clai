import { describe, expect, it, vi } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';
import * as workspaceClient from '../workspace/client';
import * as codeRenderer from './Chat/codeRenderer';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';
import type { WorkspaceFileEntry } from '../generated/bindings';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
}));

vi.mock('./Chat/codeRenderer', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./Chat/codeRenderer')>();
  return { renderCodeRows: vi.fn(actual.renderCodeRows) };
});

const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);
const renderCodeRows = vi.mocked(codeRenderer.renderCodeRows);

const FILES: Record<string, { viewer: string; content: string; shown: string }> = {
  'src/app.ts': { viewer: 'code', content: 'export const answer = 42;\n// marker-ts\n', shown: '// marker-ts' },
  'data/report.json': { viewer: 'json', content: '{"marker":"json-value"}', shown: '"json-value"' },
  'notes/raw.txt': { viewer: 'text', content: 'marker-text\nsecond line', shown: 'marker-text' },
};

const entryFor = (path: string): WorkspaceFileEntry => ({
  path,
  relativePath: path,
  name: path.slice(path.lastIndexOf('/') + 1),
  viewer: FILES[path]!.viewer,
  size: null,
  updatedAt: null,
  preview: null,
});

describe('WorkspaceFilePreviewPanel highlighting', () => {
  it.each(Object.keys(FILES))('does not re-highlight %s when the page re-renders', async (path) => {
    readWorkspaceFile.mockImplementation(async (_workspaceId, filePath) => ({
      path: filePath,
      viewer: FILES[filePath]!.viewer,
      content: FILES[filePath]!.content,
    }));
    // The workspace page re-renders the panel on every details poll with a
    // fresh entry object and fresh callbacks.
    const renderPage = () => (
      <WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor(path)} onClose={() => {}} onNavigate={() => {}} />
    );
    const { rerender } = render(renderPage());
    expect(await screen.findByText(FILES[path]!.shown, { exact: false })).toBeInTheDocument();
    const highlights = renderCodeRows.mock.calls.length;
    expect(highlights).toBeGreaterThan(0);

    rerender(renderPage());
    rerender(renderPage());

    expect(screen.getByText(FILES[path]!.shown, { exact: false })).toBeInTheDocument();
    expect(renderCodeRows).toHaveBeenCalledTimes(highlights);
    expect(readWorkspaceFile).toHaveBeenCalledTimes(1);
  });

  it('highlights again when another file opens', async () => {
    readWorkspaceFile.mockImplementation(async (_workspaceId, filePath) => ({
      path: filePath,
      viewer: FILES[filePath]!.viewer,
      content: FILES[filePath]!.content,
    }));
    const { rerender } = render(
      <WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor('src/app.ts')} onClose={() => {}} />,
    );
    await screen.findByText('// marker-ts', { exact: false });
    const highlights = renderCodeRows.mock.calls.length;

    rerender(<WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor('notes/raw.txt')} onClose={() => {}} />);

    expect(await screen.findByText('marker-text', { exact: false })).toBeInTheDocument();
    expect(renderCodeRows.mock.calls.length).toBeGreaterThan(highlights);
  });

  it('pretty-prints compact JSON, but shows it raw at a linked line', async () => {
    readWorkspaceFile.mockImplementation(async (_workspaceId, filePath) => ({
      path: filePath,
      viewer: 'json',
      content: FILES[filePath]!.content,
    }));
    // Source text without the inline line numbers; null while a read is
    // in flight and no source is shown.
    const shownSource = (container: HTMLElement) => {
      const shown = container.querySelector('pre code');
      if (!shown) return null;
      const code = shown.cloneNode(true) as HTMLElement;
      code.querySelectorAll('.linenumber').forEach((number) => number.remove());
      return code.textContent;
    };
    const { container, rerender } = render(
      <WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor('data/report.json')} onClose={() => {}} />,
    );
    await screen.findByText('"json-value"', { exact: false });
    expect(shownSource(container)).toBe('{\n  "marker": "json-value"\n}');

    rerender(
      <WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor('data/report.json')} line={1} navigationId={1} onClose={() => {}} />,
    );
    // A new activation reads the file again before showing it.
    await waitFor(() => expect(shownSource(container)).toBe('{"marker":"json-value"}'));
  });
});

describe('WorkspaceFilePreviewPanel Markdown preview', () => {
  it('draws the external images of the file', async () => {
    readWorkspaceFile.mockResolvedValue({
      path: 'notes/a.md',
      viewer: 'markdown',
      content: '![remote](https://example.com/a.png)',
    });
    const entry: WorkspaceFileEntry = {
      path: 'notes/a.md',
      relativePath: 'notes/a.md',
      name: 'a.md',
      viewer: 'markdown',
      size: null,
      updatedAt: null,
      preview: null,
    };
    render(<WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entry} onClose={() => {}} />);

    expect(await screen.findByAltText('remote')).toHaveAttribute('src', 'https://example.com/a.png');
  });
});
