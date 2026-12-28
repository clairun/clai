import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, renderHook, waitFor } from '@testing-library/react';

const api = vi.hoisted(() => ({ getWorkspaceTasksBefore: vi.fn() }));
vi.mock('../workspace/client', () => api);

import { useTaskList } from './useTaskList';
import { useTaskStore } from '../workspace/taskStore';
import type { WorkspaceTaskResponse } from '../generated/bindings';

/** Task `n` was last touched at time `n`, unless `updatedAt` says otherwise. */
const task = (n: number, updatedAt = n, workspaceId = 'ws-1'): WorkspaceTaskResponse => ({
  id: `t${n}`,
  workspaceId,
  createdByWorkspaceAgentId: null,
  createdByDisplayName: null,
  assignedToWorkspaceAgentId: 'wa-1',
  assignedAgentDefinitionId: 'def-1',
  assignedAgentDisplayName: 'Rust',
  title: `Task ${n}`,
  instructions: 'do it',
  status: 'completed',
  resultSummary: null,
  error: null,
  sessionId: null,
  runId: null,
  createdAt: BigInt(n),
  updatedAt: BigInt(updatedAt),
  completedAt: null,
  failureReason: null,
  parentSessionId: null,
  parentRunId: null,
  parentTaskId: null,
  depth: 0n,
  cycleNo: 0n,
  stopRequestedAt: null,
});

/** What a details poll does: seed the store, then hand the hook the page. */
const poll = (tasks: WorkspaceTaskResponse[], taskTotal: number, workspaceId = 'ws-1') => {
  useTaskStore.getState().seedTasks(workspaceId, tasks);
  return { workspaceId, details: { tasks, taskTotal: BigInt(taskTotal) } };
};

const listed = (tasks: readonly WorkspaceTaskResponse[]) => tasks.map((entry) => entry.id);

describe('useTaskList', () => {
  beforeEach(() => {
    api.getWorkspaceTasksBefore.mockReset();
    useTaskStore.setState({ tasks: {}, seeded: {} });
  });

  const mount = (initial: ReturnType<typeof poll>) =>
    renderHook(({ workspaceId, details }) => useTaskList(workspaceId, details), {
      initialProps: initial,
    });

  it('lists the poll newest first and loads nothing by itself', () => {
    const { result } = mount(poll([task(6), task(5), task(4)], 6));

    expect(listed(result.current.tasks)).toEqual(['t6', 't5', 't4']);
    expect(result.current.hasOlder).toBe(true);
    expect(api.getWorkspaceTasksBefore).not.toHaveBeenCalled();
  });

  it('has nothing older when the poll carries every task', () => {
    const { result } = mount(poll([task(2), task(1)], 2));

    expect(result.current.hasOlder).toBe(false);
  });

  it('keeps loaded tasks when a later poll pushes them out of the newest page', async () => {
    const { result, rerender } = mount(poll([task(6), task(5), task(4)], 6));
    // The page starts at the floor task, which comes back with it.
    api.getWorkspaceTasksBefore.mockResolvedValueOnce([task(4), task(3), task(2)]);
    act(() => result.current.loadOlder());
    await waitFor(() => expect(result.current.tasks).toHaveLength(5));
    expect(api.getWorkspaceTasksBefore).toHaveBeenCalledWith('ws-1', 4n, 4n);
    expect(result.current.hasOlder).toBe(true);

    // The one unloaded task is touched: the poll's page is now t1, t6, t5.
    rerender(poll([task(1, 7), task(6), task(5)], 6));

    expect(listed(result.current.tasks)).toEqual(['t1', 't6', 't5', 't4', 't3', 't2']);
    expect(result.current.hasOlder).toBe(false);
  });

  it('keeps the list and allows a retry when a page fails', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    const { result } = mount(poll([task(3), task(2)], 3));
    api.getWorkspaceTasksBefore.mockRejectedValueOnce(new Error('offline'));
    act(() => result.current.loadOlder());
    expect(result.current.loadingOlder).toBe(true);

    await waitFor(() => expect(result.current.loadingOlder).toBe(false));
    expect(listed(result.current.tasks)).toEqual(['t3', 't2']);
    expect(result.current.hasOlder).toBe(true);
  });

  it('forgets the older pages on leaving the workspace', async () => {
    const first = poll([task(4), task(3)], 4);
    const { result, rerender } = mount(first);
    api.getWorkspaceTasksBefore.mockResolvedValueOnce([task(3), task(2), task(1)]);
    act(() => result.current.loadOlder());
    await waitFor(() => expect(result.current.tasks).toHaveLength(4));

    rerender(poll([task(9, 9, 'ws-2')], 1, 'ws-2'));
    expect(listed(result.current.tasks)).toEqual(['t9']);
    rerender(first);

    expect(listed(result.current.tasks)).toEqual(['t4', 't3']);
  });
});
