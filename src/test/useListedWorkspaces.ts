import { useCallback, useEffect, useState } from 'react';
import type { WorkspaceListEntry } from '../generated/bindings';
import type { WorkspaceList } from '../layouts/FleetLayout';

/** The list FleetLayout shares, read through `read` on mount and on every load. */
export const useListedWorkspaces = (read: () => Promise<WorkspaceListEntry[]>): WorkspaceList => {
  const [list, setList] = useState({ workspaces: [] as WorkspaceListEntry[], workspacesError: '' });
  const loadWorkspaces = useCallback(async () => {
    try {
      const workspaces = await read();
      setList({ workspaces, workspacesError: '' });
    } catch (err) {
      setList((last) => ({ ...last, workspacesError: String(err) }));
    }
  }, [read]);
  useEffect(() => { void loadWorkspaces(); }, [loadWorkspaces]);
  return { ...list, loadWorkspaces };
};
