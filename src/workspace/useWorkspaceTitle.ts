import { useOutletContext } from 'react-router';
import type { FleetOutletContext } from '../layouts/FleetLayout';

/**
 * Finds a workspace's current title by id, in the list the rail keeps fresh.
 * Undefined for a workspace that no longer exists.
 */
export const useWorkspaceTitle = (): ((id: string | undefined) => string | undefined) => {
  const { workspaces } = useOutletContext<FleetOutletContext | undefined>() ?? {};
  return (id) => workspaces?.find((workspace) => workspace.id === id)?.title;
};
