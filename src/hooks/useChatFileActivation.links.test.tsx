import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import * as workspaceClient from '../workspace/client';
import MarkdownMessage from '../components/Chat/MarkdownMessage';
import { WorkspaceFileContext } from '../components/Chat/WorkspaceFileContext';
import { useChatFileActivation } from './useChatFileActivation';

vi.mock('../workspace/client', () => ({
  openWorkspaceArtifact: vi.fn(),
  readWorkspaceFileBase64: vi.fn(),
}));

const openWorkspaceArtifact = vi.mocked(workspaceClient.openWorkspaceArtifact);

// A chat message wired as the workspace page wires it: markdown links resolve
// against the workspace and activate through the real hook. The workspace
// folder is known unless the caller passes `rootPath: undefined`.
const renderChat = (content: string, options: { rootPath?: string } = {}) => {
  const rootPath = 'rootPath' in options ? options.rootPath : '/home/user/ws';
  const openPreview = vi.fn();
  const onError = vi.fn();
  const view = {};
  const Chat = () => {
    const activateFile = useChatFileActivation({
      workspaceId: 'ws-1',
      openPreview,
      onError,
      currentView: () => view,
    });
    return (
      <WorkspaceFileContext.Provider
        value={{ workspaceId: 'ws-1', basePath: '', rootPath, openFile: openPreview, activateFile }}
      >
        <MarkdownMessage content={content} />
      </WorkspaceFileContext.Provider>
    );
  };
  render(<Chat />);
  return { openPreview, onError, view };
};

// A keydown as the browser sends it: when nothing prevents its default, Enter
// clicks the focused link with a detail of 0. A held key repeats the keydown
// with `repeat` set. Returns the keydown.
const pressKey = (target: HTMLElement, key: 'Enter' | ' ', repeat: boolean) => {
  const keydown = new KeyboardEvent('keydown', { key, code: key === 'Enter' ? 'Enter' : 'Space', repeat, bubbles: true, cancelable: true });
  fireEvent(target, keydown);
  if (key === 'Enter' && !keydown.defaultPrevented) fireEvent.click(target, { detail: 0 });
  return keydown;
};

describe('chat file links through the activation route', () => {
  beforeEach(() => {
    openWorkspaceArtifact.mockReset();
  });

  // Resolution trims each decoded target and collapses its `..`, so every one
  // of these would open the workspace's own plot.png.
  it.each([
    ['leading encoded whitespace', '%20../plot.png'],
    ['leading encoded whitespace and a line', '%20../plot.png:3'],
    ['a leading encoded tab', '%09../plot.png'],
    ['trailing encoded whitespace', 'plot.png/old/..%20'],
    ['trailing encoded whitespace and a line', 'plot.png/old/..%20:3'],
  ])('refuses a link with %s and opens nothing', async (_label, href) => {
    const user = userEvent.setup();
    const { openPreview, onError } = renderChat(`[plot](${href})`);

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(onError).toHaveBeenCalledTimes(1);
    expect(onError).toHaveBeenCalledWith(`Not opening ${href}: links from chat cannot use "..".`);
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
    expect(openPreview).not.toHaveBeenCalled();
  });

  it.each([
    ['a trailing separator and a line', 'plot.png/:3'],
    ['a trailing . component', 'plot.png/.'],
    ['an encoded trailing separator', 'plot.png%2F'],
    ['an encoded . and a line', 'plot.png/%2E:3'],
    ['a leading / outside the folder', '/reports/plot.png/'],
  ])('refuses a link ending as a folder, %s, while the plain name still opens', async (_label, href) => {
    openWorkspaceArtifact.mockResolvedValue('opened');
    const user = userEvent.setup();
    const { openPreview, onError } = renderChat(`[folder](${href}) and [file](plot.png)`);

    await user.click(screen.getByRole('link', { name: 'folder' }));
    await act(async () => {});

    expect(onError).toHaveBeenCalledWith(`Not opening ${href}: links from chat must name a file, not a folder.`);
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
    expect(openPreview).not.toHaveBeenCalled();

    await user.click(screen.getByRole('link', { name: 'file' }));
    await act(async () => {});

    expect(openWorkspaceArtifact.mock.calls).toEqual([['ws-1', 'plot.png', 'chat']]);
    expect(onError).toHaveBeenCalledTimes(1);
  });

  it('still opens a link with encoded whitespace and no parent reference, at its line', async () => {
    openWorkspaceArtifact.mockResolvedValue('preview');
    const user = userEvent.setup();
    const { openPreview, onError, view } = renderChat('[plot](%20plots/q3.png:3)');

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', ' plots/q3.png', 'chat');
    await waitFor(() => expect(openPreview).toHaveBeenCalledWith(' plots/q3.png', 3, { view }));
    expect(onError).not.toHaveBeenCalled();
  });

  // Each pair names two different files; neither may open the other. Both
  // sit at the workspace root, so `name.ext:line` must survive sanitizing.
  describe.each([
    ['leading encoded whitespace', '%20plot.png', ' plot.png', 'plot.png', 'plot.png', 3, 4],
    ['trailing encoded whitespace', 'plot.png%20', 'plot.png ', 'plot.png', 'plot.png', 3, 4],
    ['an encoded #', 'a%23b.png', 'a#b.png', 'a%2523b.png', 'a%23b.png', 3, 4],
    ['an encoded %', 'a%20b.ts', 'a b.ts', 'a%2520b.ts', 'a%20b.ts', 11, 13],
  ])('a name with %s', (_label, firstHref, firstPath, secondHref, secondPath, firstLine, secondLine) => {
    it('opens exactly the file each link names', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      const { openPreview, onError } = renderChat(`[first](${firstHref}) and [second](${secondHref})`);

      await user.click(screen.getByRole('link', { name: 'first' }));
      await user.click(screen.getByRole('link', { name: 'second' }));
      await act(async () => {});

      expect(openWorkspaceArtifact.mock.calls).toEqual([
        ['ws-1', firstPath, 'chat'],
        ['ws-1', secondPath, 'chat'],
      ]);
      expect(openPreview).not.toHaveBeenCalled();
      expect(onError).not.toHaveBeenCalled();
    });

    it('previews exactly the file each link names, at its line', async () => {
      openWorkspaceArtifact.mockResolvedValue('preview');
      const user = userEvent.setup();
      const { openPreview, onError, view } = renderChat(
        `[first](${firstHref}:${firstLine}) and [second](${secondHref}:${secondLine})`,
      );

      await user.click(screen.getByRole('link', { name: 'first' }));
      await waitFor(() => expect(openPreview).toHaveBeenCalledTimes(1));
      await user.click(screen.getByRole('link', { name: 'second' }));
      await waitFor(() => expect(openPreview).toHaveBeenCalledTimes(2));

      expect(openWorkspaceArtifact.mock.calls).toEqual([
        ['ws-1', firstPath, 'chat'],
        ['ws-1', secondPath, 'chat'],
      ]);
      expect(openPreview.mock.calls).toEqual([
        [firstPath, firstLine, { view }],
        [secondPath, secondLine, { view }],
      ]);
      expect(onError).not.toHaveBeenCalled();
    });
  });

  describe('an absolute target', () => {
    it('inside the workspace folder opens that file', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      const { openPreview, onError } = renderChat('[report](/home/user/ws/reports/q3.pdf)');

      await user.click(screen.getByRole('link', { name: 'report' }));
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
      expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', 'reports/q3.pdf', 'chat');
      expect(openPreview).not.toHaveBeenCalled();
      expect(onError).not.toHaveBeenCalled();
    });

    it.each([
      ['a host path', '/tmp/out.png', 'tmp/out.png'],
      ['a workspace-root path', '/reports/q3.pdf', 'reports/q3.pdf'],
      ['a sibling of the workspace folder', '/home/user/ws2/q3.pdf', 'home/user/ws2/q3.pdf'],
    ])('outside the workspace folder, %s, previews its namesake and never asks for the OS', async (_label, href, path) => {
      const user = userEvent.setup();
      const { openPreview, onError } = renderChat(`[file](${href})`);

      await user.click(screen.getByRole('link', { name: 'file' }));
      await act(async () => {});

      expect(openPreview).toHaveBeenCalledTimes(1);
      expect(openPreview).toHaveBeenCalledWith(path, undefined);
      expect(openWorkspaceArtifact).not.toHaveBeenCalled();
      expect(onError).not.toHaveBeenCalled();
    });

    it('is not one after leading encoded whitespace, which is part of the name', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      const { openPreview, onError } = renderChat('[report](%20/home/user/ws/reports/q3.pdf)');

      await user.click(screen.getByRole('link', { name: 'report' }));
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
      expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', ' /home/user/ws/reports/q3.pdf', 'chat');
      expect(openPreview).not.toHaveBeenCalled();
      expect(onError).not.toHaveBeenCalled();
    });

    it('is refused until the workspace folder is known', async () => {
      const user = userEvent.setup();
      const href = '/home/user/.clai/workspaces/ws-1/reports/q3.pdf';
      const { openPreview, onError } = renderChat(`[report](${href})`, { rootPath: undefined });

      await user.click(screen.getByRole('link', { name: 'report' }));
      await act(async () => {});

      expect(onError).toHaveBeenCalledWith(
        `Not opening ${href} yet: the workspace folder is still loading. Try again in a moment.`,
      );
      expect(openWorkspaceArtifact).not.toHaveBeenCalled();
      expect(openPreview).not.toHaveBeenCalled();
    });

    it('does not hold up a relative link while the folder is unknown', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      const { onError } = renderChat('[report](reports/q3.pdf)', { rootPath: undefined });

      await user.click(screen.getByRole('link', { name: 'report' }));
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', 'reports/q3.pdf', 'chat');
      expect(onError).not.toHaveBeenCalled();
    });
  });

  describe('repeated activation', () => {
    it('opens once for a double click, even after the first open settled', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      renderChat('[report](reports/q3.pdf)');

      await user.dblClick(screen.getByRole('link', { name: 'report' }));
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
    });

    it('opens again for a later, separate click', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      renderChat('[report](reports/q3.pdf)');
      const report = screen.getByRole('link', { name: 'report' });

      await user.click(report);
      await act(async () => {});
      await user.click(report);
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
    });

    it('opens again for each Enter once the previous open settled', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      renderChat('[report](reports/q3.pdf)');

      screen.getByRole('link', { name: 'report' }).focus();
      await user.keyboard('{Enter}');
      await act(async () => {});
      await user.keyboard('{Enter}');
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
    });

    it('opens once while Enter is held, even after the first open settled', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      renderChat('[report](reports/q3.pdf)');
      const report = screen.getByRole('link', { name: 'report' });
      report.focus();

      expect(pressKey(report, 'Enter', false).defaultPrevented).toBe(false);
      await act(async () => {});
      expect(pressKey(report, 'Enter', true).defaultPrevented).toBe(true);
      expect(pressKey(report, 'Enter', true).defaultPrevented).toBe(true);
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
    });

    it('opens again for a separate Enter press after a held one', async () => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      renderChat('[report](reports/q3.pdf)');
      const report = screen.getByRole('link', { name: 'report' });
      report.focus();

      pressKey(report, 'Enter', false);
      await act(async () => {});
      pressKey(report, 'Enter', true);
      fireEvent.keyUp(report, { key: 'Enter', code: 'Enter' });
      expect(pressKey(report, 'Enter', false).defaultPrevented).toBe(false);
      await act(async () => {});

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
    });

    it('leaves a held Space to the browser', () => {
      renderChat('[report](reports/q3.pdf)');
      const report = screen.getByRole('link', { name: 'report' });
      report.focus();

      expect(pressKey(report, ' ', false).defaultPrevented).toBe(false);
      expect(pressKey(report, ' ', true).defaultPrevented).toBe(false);
      expect(openWorkspaceArtifact).not.toHaveBeenCalled();
    });
  });
});
