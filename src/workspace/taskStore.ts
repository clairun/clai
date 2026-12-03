/**
 * Workspace tasks as last seen, from three sources: each workspace-details
 * poll, `task_updated` events, and single-task fetches. A copy never
 * replaces a newer one, so a slow poll cannot roll back an event.
 */
import { create } from 'zustand';
import { shallow } from 'zustand/shallow';
import { isTaskTerminal } from '../utils/taskDisplay';
import type { WorkspaceTaskResponse } from '../generated/bindings';

type TaskMap = Record<string, WorkspaceTaskResponse>;

interface TaskStoreState {
  tasks: Record<string, TaskMap>;
  /** When (ms) the workspace's first details load came in. Restarts emit no events, so it is the baseline. */
  seeded: Record<string, number>;
  seedTasks: (workspaceId: string, tasks: readonly WorkspaceTaskResponse[]) => void;
  upsertTask: (task: WorkspaceTaskResponse) => void;
}

function shouldReplace(
  task: WorkspaceTaskResponse,
  current: WorkspaceTaskResponse | undefined,
  source: 'poll' | 'event',
) {
  if (!current) return true;
  if (task.updatedAt !== current.updatedAt) return task.updatedAt > current.updatedAt;
  if (task.cycleNo !== current.cycleNo) return task.cycleNo > current.cycleNo;
  const terminal = isTaskTerminal(task);
  if (terminal !== isTaskTerminal(current)) return terminal;
  // Without a tie-breaker, a poll may be stale. Accept distinct events in arrival order.
  return source === 'event' && !shallow(task, current);
}

/** `current` itself when nothing in `tasks` differs, so an idle poll re-renders nothing. */
const merge = (current: TaskMap | undefined, tasks: readonly WorkspaceTaskResponse[]): TaskMap => {
  let next: TaskMap | null = null;
  for (const task of tasks) {
    const existing = (next ?? current)?.[task.id];
    if (!shouldReplace(task, existing, 'poll')) continue;
    next ??= { ...current };
    next[task.id] = task;
  }
  return next ?? current ?? {};
};

export const useTaskStore = create<TaskStoreState>()((set) => ({
  tasks: {},
  seeded: {},
  seedTasks: (workspaceId, tasks) =>
    set((state) => {
      const merged = merge(state.tasks[workspaceId], tasks);
      const seeded = state.seeded[workspaceId] !== undefined;
      if (seeded && merged === state.tasks[workspaceId]) return state;
      return {
        tasks:
          merged === state.tasks[workspaceId]
            ? state.tasks
            : { ...state.tasks, [workspaceId]: merged },
        seeded: seeded
          ? state.seeded
          : { ...state.seeded, [workspaceId]: Date.now() },
      };
    }),
  upsertTask: (task) =>
    set((state) => {
      const current = state.tasks[task.workspaceId];
      if (!shouldReplace(task, current?.[task.id], 'event')) return state;
      return { tasks: { ...state.tasks, [task.workspaceId]: { ...current, [task.id]: task } } };
    }),
}));

export const useTask = (
  workspaceId: string,
  taskId: string | null | undefined
): WorkspaceTaskResponse | null =>
  useTaskStore((state) => (taskId ? state.tasks[workspaceId]?.[taskId] : undefined) ?? null);

export const useWorkspaceTasks = (workspaceId: string): TaskMap | undefined =>
  useTaskStore((state) => state.tasks[workspaceId]);
