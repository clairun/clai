import { useMemo, useState } from 'react';
import type { WorkspaceDetails, WorkspaceTaskResponse } from '../generated/bindings';
import { getWorkspaceTasksBefore } from '../workspace/client';
import { useTaskStore, useWorkspaceTasks } from '../workspace/taskStore';

type Floor = Pick<WorkspaceTaskResponse, 'updatedAt' | 'createdAt'>;

/** The server's order: most recently touched first. */
const newestFirst = (a: Floor, b: Floor): number =>
  Number(b.updatedAt - a.updatedAt || b.createdAt - a.createdAt);

/**
 * The Tasks drawer's list: the newest page the details poll carries, and the
 * older pages the reader asked for.
 *
 * The list is every stored task at or above a floor. The floor is the oldest
 * task of the latest poll until a page is loaded, then the oldest task of the
 * last page. Polls still feed the store but no longer decide where the list
 * ends, so a task pushed out of the newest page by newer ones stays listed.
 * Leaving the workspace forgets the pages.
 */
export const useTaskList = (
  workspaceId: string,
  details: Pick<WorkspaceDetails, 'tasks' | 'taskTotal'> | null
) => {
  const stored = useWorkspaceTasks(workspaceId);
  const [older, setOlder] = useState({ workspaceId, floor: null as Floor | null, loading: false });
  if (older.workspaceId !== workspaceId) setOlder({ workspaceId, floor: null, loading: false });

  const floor = older.floor ?? details?.tasks.at(-1);
  const tasks = useMemo(
    () =>
      floor
        ? Object.values(stored ?? {})
            .filter((task) => newestFirst(task, floor) <= 0)
            .sort(newestFirst)
        : [],
    [stored, floor]
  );

  const loadOlder = async () => {
    if (!floor) return;
    setOlder((current) => ({ ...current, loading: true }));
    let next: Floor | undefined;
    try {
      const page = await getWorkspaceTasksBefore(workspaceId, floor.updatedAt, floor.createdAt);
      useTaskStore.getState().seedTasks(workspaceId, page);
      next = page.at(-1);
    } catch (err) {
      console.error('[Workspace] Failed to load older tasks:', err);
    }
    setOlder((current) =>
      current.workspaceId === workspaceId
        ? { workspaceId, floor: next ?? current.floor, loading: false }
        : current
    );
  };

  return {
    tasks,
    hasOlder: tasks.length < Number(details?.taskTotal ?? 0),
    loadingOlder: older.loading,
    loadOlder,
  };
};
