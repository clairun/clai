import type { McpServerResponse } from '../generated/bindings';

export function mcpConnectionIssue(server: McpServerResponse) {
  if (!server.enabled) return null;
  if (server.auth?.type === 'oauth' && server.auth.needs_login) {
    return 'Sign in required';
  }
  if (server.discoveryStatus === 'needs_login') return 'Authorization failed at last check';
  return server.discoveryStatus === 'disconnected' ? 'Disconnected at last check' : null;
}
