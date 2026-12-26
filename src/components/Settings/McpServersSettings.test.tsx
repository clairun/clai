import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({
  getMcpServers: vi.fn(),
  getMcpServerCatalog: vi.fn(),
  getMcpServerIcon: vi.fn(async (): Promise<string | null> => null),
  startMcpOAuthLogin: vi.fn(),
}));
vi.mock('../../api/client', () => api);
vi.mock('../../utils/openExternal', () => ({ openExternal: vi.fn() }));

import McpServersSettings from './McpServersSettings';

const server = (id: string, name: string) => ({
  id, name, enabled: true, transport: { type: 'stdio', command: 'echo', args: [] }, auth: { type: 'none' },
});

describe('McpServersSettings cross-window updates', () => {
  it('refreshes the already-open server list on the shared settings signal', async () => {
    api.getMcpServerCatalog.mockResolvedValue([]);
    api.getMcpServers.mockResolvedValueOnce([server('a', 'Alpha')]).mockResolvedValueOnce([server('b', 'Beta')]);
    render(<McpServersSettings />);
    expect(await screen.findByText('Alpha')).toBeInTheDocument();

    act(() => window.dispatchEvent(new CustomEvent('mcp-servers-changed')));
    expect(await screen.findByText('Beta')).toBeInTheDocument();
    expect(screen.queryByText('Alpha')).not.toBeInTheDocument();
    expect(api.getMcpServers).toHaveBeenCalledTimes(2);
  });

  it('offers OAuth reconnect in the catalog and configured list when stored credentials fail authorization', async () => {
    const url = 'https://example.com/mcp';
    api.getMcpServerCatalog.mockResolvedValue([{ id: 'alpha', displayName: 'Alpha', endpointUrl: url }]);
    api.getMcpServers.mockResolvedValue([{
      ...server('a', 'Alpha'), transport: { type: 'http', url },
      auth: { type: 'oauth', connected: true, needs_login: false }, discoveryStatus: 'needs_login',
    }]);
    render(<McpServersSettings />);
    expect(await screen.findByText('Authorization failed at last check')).toBeVisible();
    expect(screen.getByRole('button', { name: 'Reconnect' })).toBeEnabled();
    await userEvent.click(screen.getByRole('tab', { name: /Configured/ }));
    expect(screen.getByText('Authorization failed at last check')).toBeVisible();
    api.startMcpOAuthLogin.mockResolvedValue({ loginId: 'login-a', authorizationUrl: url });
    await userEvent.click(screen.getByRole('button', { name: 'Reconnect' }));
    expect(screen.getByRole('button', { name: 'Save Changes' })).toBeEnabled();
    expect(screen.getByText('Authorization failed at last check. Retry the request or reconnect with OAuth.')).toBeVisible();
    await userEvent.click(screen.getByRole('button', { name: 'Reconnect OAuth' }));
    expect(api.startMcpOAuthLogin).toHaveBeenCalledWith(expect.objectContaining({ serverId: 'a', url }));
    expect(await screen.findByRole('button', { name: 'Finish Connection' })).toBeEnabled();
  });

  it('requires sign-in when OAuth credentials are missing', async () => {
    api.getMcpServerCatalog.mockResolvedValue([]);
    api.getMcpServers.mockResolvedValue([{
      ...server('a', 'Alpha'), transport: { type: 'http', url: 'https://example.com/mcp' },
      auth: { type: 'oauth', connected: false, needs_login: true }, discoveryStatus: 'needs_login',
    }]);
    render(<McpServersSettings />);
    expect(await screen.findByText('Sign in required')).toBeVisible();
    await userEvent.click(screen.getByRole('button', { name: 'Reconnect' }));
    expect(screen.getByRole('button', { name: 'Connect with OAuth' })).toBeEnabled();
  });

  it('shows the icon of a configured server', async () => {
    const icon = 'data:image/png;base64,iVBORw0KGgo=';
    api.getMcpServerCatalog.mockResolvedValue([]);
    api.getMcpServers.mockResolvedValue([{
      ...server('with-icon', 'Alpha'), transport: { type: 'http', url: 'https://example.com/mcp' },
    }]);
    api.getMcpServerIcon.mockResolvedValueOnce(icon);
    const { container } = render(<McpServersSettings />);
    await waitFor(() => expect(container.querySelector('img')).toHaveAttribute('src', icon));
  });

  it('identifies a successful observation as the last check', async () => {
    api.getMcpServerCatalog.mockResolvedValue([]);
    api.getMcpServers.mockResolvedValue([{ ...server('a', 'Alpha'), discoveryStatus: 'connected' }]);
    render(<McpServersSettings />);
    expect(await screen.findByText('Connected at last check')).toBeVisible();
  });
});
