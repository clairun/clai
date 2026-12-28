import { useCallback, useMemo, useState } from 'react';
import type { WorkspaceDetails, WorkspaceTaskResponse } from '../generated/bindings';
import { getWorkspaceTasksBefore } from '../workspace/client';
import { useTaskStore, useWorkspaceTasks } from '../workspace/taskStore';

type Floor = Pick<WorkspaceTaskResponse, 'updatedAt' | 'createdAt'>;

/** The server's order: most recently touched first. */
const newestFirst = (a: Floor, b: Floor): number =>
  a.updatedAt !== b.updatedAt
    ? a.updatedAt < b.updatedAt ? 1 : -1
    : a.createdAt < b.createdAt ? 1 : a.createdAt > b.createdAt ? -1 : 0;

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

  const floor = (older.workspaceId === workspaceId ? older.floor : null) ?? details?.tasks.at(-1);
  const updatedAt = floor?.updatedAt;
  const createdAt = floor?.createdAt;
  const tasks = useMemo(() => {
    if (updatedAt === undefined || createdAt === undefined) return [];
    const end = { updatedAt, createdAt };
    return Object.values(stored ?? {})
      .filter((task) => newestFirst(task, end) <= 0)
      .sort(newestFirst);
  }, [stored, updatedAt, createdAt]);

  const loadOlder = useCallback(() => {
    if (updatedAt === undefined || createdAt === undefined) return;
    const settle = (next: Floor | undefined) =>
      setOlder((current) =>
        current.workspaceId === workspaceId
          ? { workspaceId, floor: next ?? current.floor, loading: false }
          : current
      );
    setOlder((current) => ({ ...current, loading: true }));
    getWorkspaceTasksBefore(workspaceId, updatedAt, createdAt)
      .then((page) => {
        useTaskStore.getState().seedTasks(workspaceId, page);
        settle(page.at(-1));
      })
      .catch((err) => {
        console.error('[Workspace] Failed to load older tasks:', err);
        settle(undefined);
      });
  }, [workspaceId, updatedAt, createdAt]);

  return {
    tasks,
    hasOlder: tasks.length < Number(details?.taskTotal ?? 0),
    loadingOlder: older.loading,
    loadOlder,
  };
};
