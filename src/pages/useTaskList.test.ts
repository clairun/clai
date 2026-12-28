import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, renderHook, waitFor } from '@testing-library/react';

const api = vi.hoisted(() => ({ getWorkspaceTasksBefore: vi.fn() }));
vi.mock('../workspace/client', () => api);

import { useTaskList } from './useTaskList';
import { useTaskStore } from '../workspace/taskStore';
import type { WorkspaceTaskResponse } from '../generated/bindings';

/** Task `n` was last touched at time `n`, unless `updatedAt` says otherwise. */
const task = (n: number, updatedAt = n, workspaceId = 'ws-1') =>
  ({
    id: `t${n}`,
    workspaceId,
    createdAt: BigInt(n),
    updatedAt: BigInt(updatedAt),
  }) as WorkspaceTaskResponse;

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

  it('keeps every loaded page when a later poll pushes its tasks out of the newest page', async () => {
    // An earlier visit left t2 in the store; it is older than the list goes.
    useTaskStore.getState().upsertTask(task(2));
    const { result, rerender } = mount(poll([task(7), task(6), task(5)], 7));
    expect(listed(result.current.tasks)).toEqual(['t7', 't6', 't5']);

    api.getWorkspaceTasksBefore.mockResolvedValueOnce([task(4), task(3)]);
    await act(() => result.current.loadOlder());
    // Once: the mount asked for nothing.
    expect(api.getWorkspaceTasksBefore).toHaveBeenCalledExactlyOnceWith(task(5));
    // The Fleet page reads the whole store, so the page stays out of it.
    expect(Object.keys(useTaskStore.getState().tasks['ws-1'] ?? {})).not.toContain('t4');

    api.getWorkspaceTasksBefore.mockResolvedValueOnce([task(2)]);
    await act(() => result.current.loadOlder());
    expect(api.getWorkspaceTasksBefore).toHaveBeenLastCalledWith(task(3));
    expect(listed(result.current.tasks)).toEqual(['t7', 't6', 't5', 't4', 't3', 't2']);
    expect(result.current.hasOlder).toBe(true);

    // The one unloaded task is touched: the poll's page is now t1, t7, t6.
    rerender(poll([task(1, 8), task(7), task(6)], 7));

    expect(listed(result.current.tasks)).toEqual(['t1', 't7', 't6', 't5', 't4', 't3', 't2']);
    expect(result.current.hasOlder).toBe(false);
  });

  it('lists the newest copy of a task, whether the page or the store has it', async () => {
    const first = poll([task(6), task(5)], 6);
    // Left in the store by an earlier visit; t3 has been touched since.
    useTaskStore.getState().upsertTask(task(3, 2));
    const { result } = mount(first);
    api.getWorkspaceTasksBefore.mockResolvedValueOnce([task(4), task(3)]);
    await act(() => result.current.loadOlder());
    expect(listed(result.current.tasks)).toEqual(['t6', 't5', 't4', 't3']);

    act(() => useTaskStore.getState().upsertTask(task(4, 7)));
    expect(listed(result.current.tasks)).toEqual(['t4', 't6', 't5', 't3']);
  });

  it('ends at an empty page, and hides nothing after it', async () => {
    // The total counts a task that neither a poll nor an event brought.
    const { result, rerender } = mount(poll([task(3), task(2)], 3));
    expect(result.current.hasOlder).toBe(true);
    api.getWorkspaceTasksBefore.mockResolvedValueOnce([]);
    await act(() => result.current.loadOlder());
    expect(result.current.hasOlder).toBe(false);

    rerender(poll([task(4), task(3)], 4));
    expect(listed(result.current.tasks)).toEqual(['t4', 't3', 't2']);
  });

  it('keeps the list and allows a retry when a page fails', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    const { result } = mount(poll([task(3), task(2)], 3));
    api.getWorkspaceTasksBefore.mockRejectedValueOnce(new Error('offline'));
    act(() => void result.current.loadOlder());
    expect(result.current.loadingOlder).toBe(true);

    await waitFor(() => expect(result.current.loadingOlder).toBe(false));
    expect(listed(result.current.tasks)).toEqual(['t3', 't2']);
    expect(result.current.hasOlder).toBe(true);
  });

  it('forgets the older pages on leaving the workspace', async () => {
    const first = poll([task(4), task(3)], 4);
    const { result, rerender } = mount(first);
    api.getWorkspaceTasksBefore.mockResolvedValueOnce([task(2), task(1)]);
    await act(() => result.current.loadOlder());
    expect(result.current.tasks).toHaveLength(4);

    rerender(poll([task(9, 9, 'ws-2')], 1, 'ws-2'));
    expect(listed(result.current.tasks)).toEqual(['t9']);
    rerender(first);

    expect(listed(result.current.tasks)).toEqual(['t4', 't3']);
  });

  it('drops a page asked for on an earlier visit', async () => {
    const first = poll([task(4), task(3)], 4);
    const { result, rerender } = mount(first);
    const replies: ((page: WorkspaceTaskResponse[]) => void)[] = [];
    api.getWorkspaceTasksBefore.mockImplementation(
      () => new Promise((resolve) => replies.push(resolve))
    );
    act(() => void result.current.loadOlder());
    rerender(poll([task(9, 9, 'ws-2')], 1, 'ws-2'));
    rerender(first);
    expect(result.current.loadingOlder).toBe(false);
    act(() => void result.current.loadOlder());

    await act(async () => replies[0]?.([task(2)]));
    expect(listed(result.current.tasks)).toEqual(['t4', 't3']);
    // The new visit's own request is still out.
    expect(result.current.loadingOlder).toBe(true);

    await act(async () => replies[1]?.([task(2), task(1)]));
    expect(result.current.tasks).toHaveLength(4);
    expect(result.current.loadingOlder).toBe(false);
  });
});
