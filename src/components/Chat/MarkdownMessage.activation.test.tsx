import { describe, expect, it, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

vi.mock('../../workspace/client', () => ({
  readWorkspaceFileBase64: vi.fn(async () => ({ path: 'plot.png', mime: 'image/png', base64: 'QUJD' })),
}));

import MarkdownMessage from './MarkdownMessage';
import {
  WorkspaceFileContext,
  useDocumentLocation,
  useWorkspaceFileLocation,
  type WorkspaceFileLocation,
} from './WorkspaceFileContext';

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
    expect(activateFile).toHaveBeenCalledWith('plots/q3.png');
    expect(openFile).not.toHaveBeenCalled();
  });

  it('activates a link from the keyboard', async () => {
    const user = userEvent.setup();
    const { activateFile } = renderIn('[report](docs/report.pdf)');

    await user.tab();
    expect(screen.getByRole('link', { name: 'report' })).toHaveFocus();
    await user.keyboard('{Enter}');

    expect(activateFile).toHaveBeenCalledTimes(1);
    expect(activateFile).toHaveBeenCalledWith('docs/report.pdf');
  });

  it('passes the line of a line reference', async () => {
    const user = userEvent.setup();
    const { activateFile } = renderIn('[main](src/main.rs:42)');

    await user.click(screen.getByRole('link', { name: 'main' }));

    expect(activateFile).toHaveBeenCalledWith('src/main.rs', 42);
  });

  it.each([
    ['percent-encoded spaces', '[plot](plots/Q3%20Revenue.PNG)'],
    ['an angle-bracket target', '[plot](<plots/Q3 Revenue.PNG>)'],
  ])('decodes a PNG path with %s', async (_label, content) => {
    const user = userEvent.setup();
    const { activateFile } = renderIn(content);

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(activateFile).toHaveBeenCalledWith('plots/Q3 Revenue.PNG');
  });

  it('sends a file of unknown type unchanged', async () => {
    const user = userEvent.setup();
    const { activateFile } = renderIn('[weights](exports/model.weights)');

    await user.click(screen.getByRole('link', { name: 'weights' }));

    expect(activateFile).toHaveBeenCalledWith('exports/model.weights');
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
});

describe('useDocumentLocation', () => {
  const Probe = ({ activateFile }: { activateFile?: (path: string) => void }) => {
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
