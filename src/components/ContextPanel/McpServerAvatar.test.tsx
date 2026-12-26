import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({ getMcpServerIcon: vi.fn() }));
vi.mock('../../api/client', () => api);

import McpServerAvatar from './McpServerAvatar';
import type { McpServerResponse } from '../../generated/bindings';

const ICON = 'data:image/png;base64,iVBORw0KGgo=';

// Answers are remembered per server and URL for the app run, so each test uses its own id.
const server = (id: string, url = 'https://mcp.example.com/mcp') =>
  ({ id, name: 'Alpha Beta', transport: { type: 'http', url, headers: [] } }) as unknown as McpServerResponse;

const images = () => [...document.querySelectorAll('img')].map((img) => img.getAttribute('src'));

describe('McpServerAvatar', () => {
  beforeEach(() => {
    api.getMcpServerIcon.mockReset();
  });

  it('asks once for two avatars of one server and shows its icon in both', async () => {
    api.getMcpServerIcon.mockResolvedValue(ICON);
    render(<><McpServerAvatar server={server('icon')} /><McpServerAvatar server={server('icon')} /></>);
    await waitFor(() => expect(images()).toEqual([ICON, ICON]));
    expect(api.getMcpServerIcon.mock.calls).toEqual([['icon']]);
  });

  it('shows letters and does not ask again when there is no icon', async () => {
    api.getMcpServerIcon.mockResolvedValue(null);
    const first = render(<McpServerAvatar server={server('none')} />);
    await act(async () => {});
    first.unmount();
    render(<McpServerAvatar server={server('none')} />);
    await act(async () => {});
    expect(screen.getByText('AB')).toBeInTheDocument();
    expect(images()).toEqual([]);
    expect(api.getMcpServerIcon).toHaveBeenCalledTimes(1);
  });

  it('shows letters after a failed request and asks again on the next mount', async () => {
    api.getMcpServerIcon.mockRejectedValueOnce(new Error('no answer')).mockResolvedValueOnce(ICON);
    const first = render(<McpServerAvatar server={server('late')} />);
    await act(async () => {});
    expect(screen.getByText('AB')).toBeInTheDocument();
    first.unmount();
    render(<McpServerAvatar server={server('late')} />);
    await waitFor(() => expect(images()).toEqual([ICON]));
  });

  it('shows letters, not the old icon, until the icon for a new URL arrives', async () => {
    const newIcon = 'data:image/png;base64,bmV3';
    let answer: (icon: string) => void = () => {};
    api.getMcpServerIcon
      .mockResolvedValueOnce(ICON)
      .mockReturnValueOnce(new Promise<string>((resolve) => { answer = resolve; }));
    const { rerender } = render(<McpServerAvatar server={server('moved')} />);
    await waitFor(() => expect(images()).toEqual([ICON]));

    rerender(<McpServerAvatar server={server('moved', 'https://other.example.com/mcp')} />);
    expect(images()).toEqual([]);
    expect(screen.getByText('AB')).toBeInTheDocument();
    await act(async () => answer(newIcon));
    expect(images()).toEqual([newIcon]);
  });

  it('shows letters when the image cannot be drawn', async () => {
    api.getMcpServerIcon.mockResolvedValue(ICON);
    render(<McpServerAvatar server={server('broken')} />);
    await waitFor(() => expect(images()).toEqual([ICON]));
    fireEvent.error(document.querySelector('img')!);
    expect(screen.getByText('AB')).toBeInTheDocument();
  });

  it('asks nothing for a server started by a command', () => {
    const stdio = { ...server('stdio'), transport: { type: 'stdio', command: 'uvx', args: [], env: [] } };
    render(<McpServerAvatar server={stdio as McpServerResponse} />);
    expect(screen.getByText('AB')).toBeInTheDocument();
    expect(api.getMcpServerIcon).not.toHaveBeenCalled();
  });
});
