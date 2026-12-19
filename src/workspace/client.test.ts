import { beforeEach, describe, expect, it, vi } from 'vitest';

const mockInvoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: mockInvoke }));

import { deleteWorkspacePath } from './client';

// What the backend deserializes: the request as it crosses the IPC boundary.
const sentRequest = () => JSON.parse(JSON.stringify(mockInvoke.mock.lastCall)) as [string, { request: object }];

describe('deleteWorkspacePath', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValue(undefined);
  });

  it('asks for a file-only delete with the exact path when told to', async () => {
    await deleteWorkspacePath('ws', ' notes.md ', { fileOnly: true });

    expect(sentRequest()).toEqual([
      'workspace_delete_path',
      { request: { workspaceId: 'ws', path: ' notes.md ', fileOnly: true } },
    ]);
  });

  it('sends the tree request unchanged, without the field', async () => {
    await deleteWorkspacePath('ws', 'data');
    await deleteWorkspacePath('ws', 'data', { fileOnly: false });

    for (const [, payload] of mockInvoke.mock.calls as [string, { request: object }][]) {
      expect(payload.request).toStrictEqual({ workspaceId: 'ws', path: 'data' });
      expect(Object.keys(payload.request)).not.toContain('fileOnly');
    }
    expect(sentRequest()).toEqual(['workspace_delete_path', { request: { workspaceId: 'ws', path: 'data' } }]);
  });
});
