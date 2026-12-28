import { useMemo, useState } from 'react';
import type { WorkspaceDetails, WorkspaceTaskResponse } from '../generated/bindings';
import { getWorkspaceTasksBefore } from '../workspace/client';
import { mergeTasks, useWorkspaceTasks } from '../workspace/taskStore';

/** The server's order: most recently touched first. */
const newestFirst = (a: WorkspaceTaskResponse, b: WorkspaceTaskResponse): number =>
  Number(b.updatedAt - a.updatedAt || b.createdAt - a.createdAt);

const startVisit = (workspaceId: string) => ({
  workspaceId,
  loaded: [] as readonly WorkspaceTaskResponse[],
  ended: false,
  loading: false,
});

/**
 * The Tasks drawer's list: the newest page the details poll carries, and the
 * older pages the reader asked for.
 *
 * The list is every known task at or above a floor. The floor is the oldest
 * task of the latest poll until a page is loaded, then the oldest task of the
 * last page, so a task pushed out of the newest page by newer ones stays
 * listed. The pages stay here, not in the task store, because the Fleet page
 * works through every task in the store. Leaving the workspace forgets them.
 */
export const useTaskList = (
  workspaceId: string,
  details: Pick<WorkspaceDetails, 'tasks' | 'taskTotal'> | null
) => {
  const stored = useWorkspaceTasks(workspaceId);
  const [older, setOlder] = useState(() => startVisit(workspaceId));
  if (older.workspaceId !== workspaceId) setOlder(startVisit(workspaceId));

  const { loaded } = older;
  const floor = loaded.at(-1) ?? details?.tasks.at(-1);
  const tasks = useMemo(
    () =>
      floor
        ? Object.values(mergeTasks(stored, loaded))
            .filter((task) => newestFirst(task, floor) <= 0)
            .sort(newestFirst)
        : [],
    [stored, loaded, floor]
  );

  const loadOlder = async () => {
    if (!floor || older.loading) return;
    const asked = { ...older, loading: true };
    setOlder(asked);
    let next = older;
    try {
      const page = await getWorkspaceTasksBefore(workspaceId, floor.updatedAt, floor.createdAt);
      const last = page.at(-1);
      next = {
        ...older,
        // The floor itself, so that an empty page still fixes where the list ends.
        loaded: [...loaded, floor, ...page],
        // A page that does not move the floor has nothing older to offer.
        ended: !last || newestFirst(last, floor) === 0,
      };
    } catch (err) {
      console.error('[Workspace] Failed to load older tasks:', err);
    }
    // Leaving the workspace replaces `asked`, so a reply from an earlier visit is dropped.
    setOlder((current) => (current === asked ? next : current));
  };

  return {
    tasks,
    hasOlder: !older.ended && tasks.length < Number(details?.taskTotal ?? 0),
    loadingOlder: older.loading,
    loadOlder,
  };
};
