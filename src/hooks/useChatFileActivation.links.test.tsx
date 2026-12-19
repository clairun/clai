import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, waitFor } from '@testing-library/react';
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
// against the workspace and activate through the real hook.
const renderChat = (content: string, rootPath: string | undefined = '/home/user/ws') => {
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
  return { openPreview, onError };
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

  it('still opens a link with encoded whitespace and no parent reference, at its line', async () => {
    openWorkspaceArtifact.mockResolvedValue('preview');
    const user = userEvent.setup();
    const { openPreview, onError } = renderChat('[plot](%20plots/q3.png:3)');

    await user.click(screen.getByRole('link', { name: 'plot' }));

    expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', 'plots/q3.png', 'chat');
    await waitFor(() => expect(openPreview).toHaveBeenCalledWith('plots/q3.png', 3));
    expect(onError).not.toHaveBeenCalled();
  });

  describe('an absolute target', () => {
    it.each([
      ['as written', '/home/user/ws/reports/q3.pdf'],
      ['with leading encoded whitespace', '%20/home/user/ws/reports/q3.pdf'],
    ])('inside the workspace folder, %s, opens that file', async (_label, href) => {
      openWorkspaceArtifact.mockResolvedValue('opened');
      const user = userEvent.setup();
      const { openPreview, onError } = renderChat(`[report](${href})`);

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

    it('is refused until the workspace folder is known', async () => {
      const user = userEvent.setup();
      const href = '/home/user/.clai/workspaces/ws-1/reports/q3.pdf';
      const { openPreview, onError } = renderChat(`[report](${href})`, undefined);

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
      const { onError } = renderChat('[report](reports/q3.pdf)', undefined);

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
  });
});
