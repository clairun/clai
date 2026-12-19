import { describe, expect, it, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import * as workspaceClient from '../../workspace/client';

vi.mock('../../workspace/client', () => ({
  readWorkspaceFileBase64: vi.fn(async () => ({ path: 'plot.png', mime: 'image/png', base64: 'QUJD' })),
}));

import MarkdownMessage from './MarkdownMessage';
import {
  WorkspaceFileContext,
  useDocumentLocation,
  useWorkspaceFileLocation,
  type ActivateFile,
  type FileActivation,
  type WorkspaceFileLocation,
} from './WorkspaceFileContext';

const readWorkspaceFileBase64 = vi.mocked(workspaceClient.readWorkspaceFileBase64);

const renderIn = (content: string, location: Partial<WorkspaceFileLocation> = {}) => {
  const openFile = vi.fn();
  const activateFile = vi.fn();
  render(
    <WorkspaceFileContext.Provider value={{ workspaceId: 'ws-1', basePath: '', openFile, activateFile, ...location }}>
      <MarkdownMessage content={content} />
    </WorkspaceFileContext.Provider>,
  );
  return { openFile, activateFile };
};

describe('MarkdownMessage — chat file activation', () => {
  it('sends a clicked file link through the activation route once', async () => {
    const user = userEvent.setup();
    const { openFile, activateFile } = renderIn('See [the plot](plots/q3.png).');

    await user.click(screen.getByRole('link', { name: 'the plot' }));

    expect(activateFile).toHaveBeenCalledTimes(1);
    expect(activateFile).toHaveBeenCalledWith({ path: 'plots/q3.png', href: 'plots/q3.png' });
    expect(openFile).not.toHaveBeenCalled();
  });

  it('activates a link from the keyboard', async () => {
    const user = userEvent.setup();
    const { activateFile } = renderIn('[report](docs/report.pdf)');

    await user.tab();
    expect(screen.getByRole('link', { name: 'report' })).toHaveFocus();
    await user.keyboard('{Enter}');

    expect(activateFile).toHaveBeenCalledTimes(1);
    expect(activateFile).toHaveBeenCalledWith({ path: 'docs/report.pdf', href: 'docs/report.pdf' });
  });

  it('passes the line of a line reference', async () => {
    const user = userEvent.setup();
    const { activateFile } = renderIn('[main](src/main.rs:42)');

    await user.click(screen.getByRole('link', { name: 'main' }));

    expect(activateFile).toHaveBeenCalledWith({ path: 'src/main.rs', line: 42, href: 'src/main.rs:42' });
  });

  it.each([
    ['percent-encoded spaces', '[plot](plots/Q3%20Revenue.PNG)'],
    ['an angle-bracket target', '[plot](<plots/Q3 Revenue.PNG>)'],
  ])('decodes a PNG path with %s', async (_label, content) => {
    const user = userEvent.setup();
    const { activateFile } = renderIn(content);

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(activateFile).toHaveBeenCalledWith(expect.objectContaining({ path: 'plots/Q3 Revenue.PNG' }));
  });

  it('sends a file of unknown type unchanged', async () => {
    const user = userEvent.setup();
    const { activateFile } = renderIn('[weights](exports/model.weights)');

    await user.click(screen.getByRole('link', { name: 'weights' }));

    expect(activateFile).toHaveBeenCalledWith({ path: 'exports/model.weights', href: 'exports/model.weights' });
  });

  it('ignores a middle click', () => {
    const { openFile, activateFile } = renderIn('[plot](plot.png)');

    fireEvent(screen.getByRole('link', { name: 'plot' }), new MouseEvent('auxclick', { bubbles: true, button: 1 }));

    expect(activateFile).not.toHaveBeenCalled();
    expect(openFile).not.toHaveBeenCalled();
  });

  it('never activates an inline image, on load or on click', async () => {
    const user = userEvent.setup();
    const { openFile, activateFile } = renderIn('![plot](plot.png)');

    await user.click(await screen.findByRole('button', { name: 'plot' }));

    expect(activateFile).not.toHaveBeenCalled();
    expect(openFile).not.toHaveBeenCalled();
  });

  it('keeps the preview route for a click on an image inside a link', async () => {
    const user = userEvent.setup();
    const { openFile, activateFile } = renderIn('[![plot](plot.png)](plot.png)');

    await user.click(await screen.findByRole('button', { name: 'plot' }));

    expect(activateFile).not.toHaveBeenCalled();
    expect(openFile).toHaveBeenCalledWith('plot.png');
  });

  it('hands the activation route a parent reference as written, for it to refuse', async () => {
    const user = userEvent.setup();
    const { openFile, activateFile } = renderIn('[plot](../plot.png) and [encoded](%2E%2E/plot.png)');

    await user.click(screen.getByRole('link', { name: 'plot' }));
    await user.click(screen.getByRole('link', { name: 'encoded' }));

    expect(activateFile.mock.calls).toEqual([
      [{ path: 'plot.png', href: '../plot.png' }],
      [{ path: 'plot.png', href: '%2E%2E/plot.png' }],
    ]);
    expect(openFile).not.toHaveBeenCalled();
  });

  describe('a link around an image', () => {
    const content = '[![plot](plot.png)](plot.png)';

    it('previews from the keyboard and never activates', async () => {
      const user = userEvent.setup();
      const { openFile, activateFile } = renderIn(content);
      await screen.findByRole('button', { name: 'plot' });

      screen.getByRole('link').focus();
      await user.keyboard('{Enter}');

      expect(openFile).toHaveBeenCalledWith('plot.png');
      expect(activateFile).not.toHaveBeenCalled();
    });

    it('previews a click on the loading placeholder and never activates', async () => {
      const user = userEvent.setup();
      readWorkspaceFileBase64.mockImplementationOnce(() => new Promise(() => {}));
      const { openFile, activateFile } = renderIn(content);

      await user.click(screen.getByText('Loading image…'));

      expect(openFile).toHaveBeenCalledWith('plot.png');
      expect(activateFile).not.toHaveBeenCalled();
    });

    it('previews a click on the load error and never activates', async () => {
      const user = userEvent.setup();
      readWorkspaceFileBase64.mockRejectedValueOnce(new Error('File not found: plot.png'));
      const { openFile, activateFile } = renderIn(content);

      await user.click(await screen.findByText('Image failed to load'));

      expect(openFile).toHaveBeenCalledWith('plot.png');
      expect(activateFile).not.toHaveBeenCalled();
    });

    it('opens nothing when the zoomed image is dismissed', async () => {
      const user = userEvent.setup();
      const { openFile, activateFile } = renderIn(content);
      await user.click(await screen.findByRole('button', { name: 'plot' }));
      openFile.mockClear();

      await user.click(screen.getByRole('button', { name: 'Close' }));
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
      await user.click(screen.getByRole('button', { name: 'plot' }));
      openFile.mockClear();
      await user.click(screen.getByRole('dialog'));

      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
      expect(openFile).not.toHaveBeenCalled();
      expect(activateFile).not.toHaveBeenCalled();
    });
  });

  it('dispatches nothing when a message renders again', () => {
    const openFile = vi.fn();
    const activateFile = vi.fn();
    const value = { workspaceId: 'ws-1', basePath: '', openFile, activateFile };
    const { rerender } = render(
      <WorkspaceFileContext.Provider value={value}><MarkdownMessage content="[plot](plot.png)" /></WorkspaceFileContext.Provider>,
    );
    rerender(
      <WorkspaceFileContext.Provider value={value}><MarkdownMessage content="[plot](plot.png) again" /></WorkspaceFileContext.Provider>,
    );

    expect(activateFile).not.toHaveBeenCalled();
    expect(openFile).not.toHaveBeenCalled();
  });

  it('keeps the preview route where no activation route is provided', async () => {
    const user = userEvent.setup();
    const { openFile } = renderIn('[plot](charts/plot.png:3)', { activateFile: undefined });

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(openFile).toHaveBeenCalledWith('charts/plot.png', 3);
  });

  it.each<[string, string, string | undefined, { path: string; absolute?: string }]>([
    ['inside the workspace folder', '/home/user/ws/plots/q3.png', '/home/user/ws', { path: 'plots/q3.png' }],
    ['outside the workspace folder', '/tmp/out.png', '/home/user/ws', { path: 'tmp/out.png', absolute: 'outside' }],
    ['before the workspace folder is known', '/home/user/ws/plots/q3.png', undefined, { path: 'home/user/ws/plots/q3.png', absolute: 'unresolved' }],
  ])('tells the activation route how a leading / resolved %s', async (_label, href, rootPath, expected) => {
    const user = userEvent.setup();
    const { activateFile } = renderIn(`[plot](${href})`, { rootPath });

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(activateFile).toHaveBeenCalledTimes(1);
    expect(activateFile).toHaveBeenCalledWith({ ...expected, href });
    // Equality skips undefined fields; pin that an inside target carries none.
    const activation = activateFile.mock.calls[0]?.[0] as FileActivation | undefined;
    expect(activation?.absolute).toBe(expected.absolute);
  });

  it('activates once for a double click and again for a later click', async () => {
    const user = userEvent.setup();
    const { openFile, activateFile } = renderIn('[plot](plot.png)');
    const plot = screen.getByRole('link', { name: 'plot' });

    await user.dblClick(plot);
    expect(activateFile).toHaveBeenCalledTimes(1);
    await user.click(plot);
    expect(activateFile).toHaveBeenCalledTimes(2);
    expect(openFile).not.toHaveBeenCalled();
  });

  it('keeps every click of a double click on the preview route', async () => {
    const user = userEvent.setup();
    const { openFile } = renderIn('[plot](plot.png)', { activateFile: undefined });

    await user.dblClick(screen.getByRole('link', { name: 'plot' }));

    expect(openFile.mock.calls).toEqual([['plot.png'], ['plot.png']]);
  });

  it.each([
    ['leading encoded whitespace', '%20plot.png', ' plot.png'],
    ['trailing encoded whitespace', 'plot.png%20', 'plot.png '],
    ['an encoded #', 'a%23b.png', 'a#b.png'],
    ['an encoded %', 'a%2523b.png', 'a%23b.png'],
    ['an absolute target after leading encoded whitespace', '%20/home/user/ws/plot.png', ' /home/user/ws/plot.png'],
  ])('reads an image named with %s exactly', async (_label, src, path) => {
    readWorkspaceFileBase64.mockClear();
    renderIn(`![plot](${src})`, { rootPath: '/home/user/ws' });

    await screen.findByRole('button', { name: 'plot' });

    expect(readWorkspaceFileBase64).toHaveBeenCalledWith('ws-1', path);
  });

  it('activates exactly the file each of two similar names means, at its line', async () => {
    const user = userEvent.setup();
    const { activateFile } = renderIn(
      [
        '[spaced](%20plot.png:2)',
        '[plain](plot.png:2)',
        '[trailing](plot.png%20:3)',
        '[hash](a%23b.png:4)',
        '[percent](a%2523b.png:4)',
      ].join(' '),
    );

    for (const name of ['spaced', 'plain', 'trailing', 'hash', 'percent']) {
      await user.click(screen.getByRole('link', { name }));
    }

    expect(activateFile.mock.calls).toEqual([
      [{ path: ' plot.png', line: 2, href: '%20plot.png:2' }],
      [{ path: 'plot.png', line: 2, href: 'plot.png:2' }],
      [{ path: 'plot.png ', line: 3, href: 'plot.png%20:3' }],
      [{ path: 'a#b.png', line: 4, href: 'a%23b.png:4' }],
      [{ path: 'a%23b.png', line: 4, href: 'a%2523b.png:4' }],
    ]);
  });

  it('keeps resolving parent references on the preview route', async () => {
    const user = userEvent.setup();
    const { openFile } = renderIn('[plot](../plot.png)', { activateFile: undefined, basePath: 'docs/readme.md' });

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(openFile).toHaveBeenCalledWith('plot.png');
  });
});

describe('useDocumentLocation', () => {
  const Probe = ({ activateFile }: { activateFile?: ActivateFile }) => {
    const location = useDocumentLocation('ws-1', 'docs/readme.md', undefined, activateFile);
    return (
      <WorkspaceFileContext.Provider value={location}>
        <Reader />
      </WorkspaceFileContext.Provider>
    );
  };
  const Reader = () => {
    const location = useWorkspaceFileLocation();
    return <span data-testid="reader" data-open={String(!!location?.openFile)} data-activate={String(!!location?.activateFile)} />;
  };

  it('inherits the opener but never the activation route', () => {
    render(
      <WorkspaceFileContext.Provider value={{ workspaceId: 'ws-1', basePath: '', openFile: vi.fn(), activateFile: vi.fn() }}>
        <Probe />
      </WorkspaceFileContext.Provider>,
    );

    const reader = screen.getByTestId('reader');
    expect(reader).toHaveAttribute('data-open', 'true');
    expect(reader).toHaveAttribute('data-activate', 'false');
  });

  it('carries the activation route its caller passes', () => {
    render(<Probe activateFile={vi.fn()} />);

    expect(screen.getByTestId('reader')).toHaveAttribute('data-activate', 'true');
  });
});
