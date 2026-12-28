import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, renderHook, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import * as workspaceClient from '../workspace/client';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';
import { useDefaultAppOpens } from '../hooks/useDefaultAppOpens';
import type { WorkspaceFileEntry } from '../generated/bindings';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
  readWorkspaceFileBase64: vi.fn(async () => { throw new Error('unreadable'); }),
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

// The panel as the workspace page renders it. The page owns the requests,
// so they outlive the panel (`shown={false}` closes it), and passes a new
// workspace to the same panel instance on a switch.
const Page = ({ workspaceId = 'ws-1', kind = 'artifact', path = 'notes/raw data.txt', shown = true }: {
  workspaceId?: string;
  kind?: 'artifact' | 'memory';
  path?: string;
  shown?: boolean;
}) => {
  const opens = useDefaultAppOpens();
  if (!shown) return null;
  return (
    <WorkspaceFilePreviewPanel
      workspaceId={workspaceId}
      kind={kind}
      entry={entryFor(path)}
      onClose={() => {}}
      defaultAppOpen={opens.statusOf(workspaceId, path)}
      onOpenInDefaultApp={() => void opens.open(workspaceId, path)}
    />
  );
};

const panelIn = (workspaceId: string) => <Page workspaceId={workspaceId} />;

const renderPanel = (kind: 'artifact' | 'memory' = 'artifact', path = 'notes/raw data.txt') =>
  render(<Page kind={kind} path={path} />);

// The header button, and the one a PDF preview shows, here with its error.
const openButtons = [
  { name: 'Open in default app', path: 'notes/raw data.txt', shown: 'marker-text' },
  { name: 'Open with the system app', path: 'out/report.pdf', shown: 'This PDF can’t be shown here.' },
];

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

  it('is not offered for a memory PDF, in the header or in its preview', async () => {
    renderPanel('memory', '.clai/memory/scan.pdf');
    await screen.findByText('This PDF can’t be shown here.', { exact: false });

    expect(screen.queryByRole('button', { name: /default app|system app/ })).not.toBeInTheDocument();
  });

  it.each([
    ['artifact', 'out/chart.png'],
    ['memory', '.clai/memory/chart.PNG'],
  ] as const)('does not offer "Open in editor" for an image (%s)', async (kind, path) => {
    renderPanel(kind, path);
    await screen.findByText('Image failed to load');

    expect(screen.queryByRole('button', { name: 'Open in editor' })).not.toBeInTheDocument();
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
      rerender(<Page path="other.txt" />);
    });

    expect(readWorkspaceFile).toHaveBeenLastCalledWith('ws-1', 'other.txt', { completeHtml: true });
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
    rerender(<Page />);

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

  it.each(openButtons)('opens once for the second click of a double click that lands after the first open settled: $name', async ({ name, path, shown }) => {
    const user = userEvent.setup();
    openWorkspaceArtifact.mockResolvedValue('opened');
    renderPanel('artifact', path);
    await screen.findByText(shown, { exact: false });
    const button = screen.getByRole('button', { name });

    await user.click(button);
    await act(async () => {});
    expect(button).toBeEnabled();
    fireEvent.click(button, { detail: 2 });
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);

    // A later, separate click is a new request.
    await user.click(button);
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
  });

  // A keydown as the browser sends it: when nothing prevents its default,
  // Enter clicks the focused button with a detail of 0. A held key repeats
  // the keydown with `repeat` set.
  const pressKey = (target: HTMLElement, key: 'Enter' | ' ', repeat: boolean) => {
    const keydown = new KeyboardEvent('keydown', { key, code: key === 'Enter' ? 'Enter' : 'Space', repeat, bubbles: true, cancelable: true });
    fireEvent(target, keydown);
    if (key === 'Enter' && !keydown.defaultPrevented) fireEvent.click(target, { detail: 0 });
    return keydown;
  };

  it.each(openButtons)('opens once while Enter is held, even after the first open settled: $name', async ({ name, path, shown }) => {
    openWorkspaceArtifact.mockResolvedValue('opened');
    renderPanel('artifact', path);
    await screen.findByText(shown, { exact: false });
    const button = screen.getByRole('button', { name });
    button.focus();

    expect(pressKey(button, 'Enter', false).defaultPrevented).toBe(false);
    await act(async () => {});
    expect(button).toBeEnabled();
    expect(pressKey(button, 'Enter', true).defaultPrevented).toBe(true);
    expect(pressKey(button, 'Enter', true).defaultPrevented).toBe(true);
    await act(async () => {});
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);

    // A separate press, and a click from assistive technology, still open.
    fireEvent.keyUp(button, { key: 'Enter', code: 'Enter' });
    expect(pressKey(button, 'Enter', false).defaultPrevented).toBe(false);
    await act(async () => {});
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
    fireEvent.click(button, { detail: 0 });
    await act(async () => {});
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(3);
  });

  it('leaves a held Space to the browser', async () => {
    renderPanel();
    await screen.findByText('marker-text', { exact: false });
    const button = screen.getByRole('button', { name: 'Open in default app' });
    button.focus();

    expect(pressKey(button, ' ', false).defaultPrevented).toBe(false);
    expect(pressKey(button, ' ', true).defaultPrevented).toBe(false);
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });

  it('is not offered without a handler from the page', async () => {
    render(<WorkspaceFilePreviewPanel workspaceId="ws-1" kind="artifact" entry={entryFor('notes/raw data.txt')} onClose={() => {}} />);
    await screen.findByText('marker-text', { exact: false });

    expect(screen.queryByRole('button', { name: 'Open in default app' })).not.toBeInTheDocument();
  });

  describe('when the preview closes', () => {
    it('keeps a pending open, and launches nothing more when reopened', async () => {
      const user = userEvent.setup();
      let settle: (value: 'opened') => void = () => {};
      openWorkspaceArtifact.mockImplementation(() => new Promise((resolve) => { settle = resolve; }));
      const { rerender } = render(<Page />);
      await screen.findByText('marker-text', { exact: false });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));

      rerender(<Page shown={false} />);
      expect(screen.queryByRole('region')).not.toBeInTheDocument();
      rerender(<Page />);
      const button = screen.getByRole('button', { name: 'Open in default app' });
      expect(button).toBeDisabled();
      expect(button).toHaveAttribute('title', 'Opening…');

      await act(async () => settle('opened'));
      expect(button).toBeEnabled();
      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    });

    it('shows a failure that arrived while closed when that file is shown again, and retries', async () => {
      const user = userEvent.setup();
      let fail: (reason: string) => void = () => {};
      openWorkspaceArtifact.mockImplementationOnce(() => new Promise((_resolve, reject) => { fail = reject; }));
      const { rerender } = render(<Page />);
      await screen.findByText('marker-text', { exact: false });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));

      // Closed, then another workspace shown without a preview.
      rerender(<Page shown={false} />);
      rerender(<Page workspaceId="ws-2" shown={false} />);
      await act(async () => fail('No application is associated with this file'));

      // Not in another workspace's preview of the same path.
      await act(async () => {
        rerender(<Page workspaceId="ws-2" />);
      });
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();
      expect(screen.getByRole('button', { name: 'Open in default app' })).toBeEnabled();

      await act(async () => {
        rerender(<Page />);
      });
      expect(screen.getByRole('alert')).toHaveTextContent('No application is associated with this file');
      expect(screen.getByText('marker-text', { exact: false })).toBeInTheDocument();

      openWorkspaceArtifact.mockResolvedValueOnce('opened');
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));
      expect(openWorkspaceArtifact.mock.calls).toEqual([
        ['ws-1', 'notes/raw data.txt', 'manual'],
        ['ws-1', 'notes/raw data.txt', 'manual'],
      ]);
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    });
  });

  it('launches once when the page asks twice before re-rendering', async () => {
    let settleLast: (value: 'opened') => void = () => {};
    openWorkspaceArtifact.mockImplementation(() => new Promise((resolve) => { settleLast = resolve; }));
    const { result } = renderHook(() => useDefaultAppOpens());

    act(() => {
      void result.current.open('ws-1', 'a.txt');
      void result.current.open('ws-1', 'a.txt');
      void result.current.open('ws-2', 'a.txt');
    });
    expect(openWorkspaceArtifact.mock.calls).toEqual([
      ['ws-1', 'a.txt', 'manual'],
      ['ws-2', 'a.txt', 'manual'],
    ]);
    expect(result.current.statusOf('ws-1', 'a.txt')).toEqual({ status: 'opening' });

    await act(async () => settleLast('opened'));
    expect(result.current.statusOf('ws-2', 'a.txt')).toBeUndefined();
    expect(result.current.statusOf('ws-1', 'a.txt')).toEqual({ status: 'opening' });
  });

  describe('the same path in another workspace', () => {
    const path = 'notes/raw data.txt';

    it('is not held up by an open pending in the first workspace, nor released by its answer', async () => {
      const user = userEvent.setup();
      const answers: Array<(value: 'opened') => void> = [];
      openWorkspaceArtifact.mockImplementation(() => new Promise((resolve) => { answers.push(resolve); }));
      const { rerender } = render(panelIn('ws-1'));
      await screen.findByText('marker-text', { exact: false });
      const button = screen.getByRole('button', { name: 'Open in default app' });
      await user.click(button);
      expect(button).toBeDisabled();

      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      expect(button).toBeEnabled();
      expect(button).toHaveAttribute('title', 'Open in default app');
      await user.click(button);
      expect(openWorkspaceArtifact.mock.calls).toEqual([
        ['ws-1', path, 'manual'],
        ['ws-2', path, 'manual'],
      ]);

      await act(async () => answers[0]?.('opened'));
      expect(button).toBeDisabled();
      await act(async () => answers[1]?.('opened'));
      expect(button).toBeEnabled();
    });

    it('does not show a failure that arrives after the switch', async () => {
      const user = userEvent.setup();
      let fail: (reason: string) => void = () => {};
      openWorkspaceArtifact.mockImplementationOnce(() => new Promise((_resolve, reject) => { fail = reject; }));
      const { rerender } = render(panelIn('ws-1'));
      await screen.findByText('marker-text', { exact: false });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));

      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      await act(async () => fail('No application is associated with this file'));
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();

      await act(async () => {
        rerender(panelIn('ws-1'));
      });
      expect(screen.getByRole('alert')).toHaveTextContent('No application is associated with this file');
    });

    it('keeps the failure of each workspace to itself', async () => {
      const user = userEvent.setup();
      let failFirst: (reason: string) => void = () => {};
      openWorkspaceArtifact.mockImplementationOnce(() => new Promise((_resolve, reject) => { failFirst = reject; }));
      openWorkspaceArtifact.mockRejectedValueOnce('Refusing to open launchable file in ws-2');
      const { rerender } = render(panelIn('ws-1'));
      await screen.findByText('marker-text', { exact: false });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));

      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      await user.click(screen.getByRole('button', { name: 'Open in default app' }));
      expect(await screen.findByRole('alert')).toHaveTextContent('Refusing to open launchable file in ws-2');

      // The first workspace's late failure leaves this one's in place.
      await act(async () => failFirst('Failed in ws-1'));
      expect(screen.getByRole('alert')).toHaveTextContent('Refusing to open launchable file in ws-2');

      await act(async () => {
        rerender(panelIn('ws-1'));
      });
      expect(screen.getByRole('alert')).toHaveTextContent('Failed in ws-1');
      await act(async () => {
        rerender(panelIn('ws-2'));
      });
      expect(screen.getByRole('alert')).toHaveTextContent('Refusing to open launchable file in ws-2');
    });
  });
});
