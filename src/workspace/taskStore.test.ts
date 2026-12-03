import { beforeEach, describe, expect, it } from 'vitest';
import { useTaskStore } from './taskStore';
import type { WorkspaceTaskResponse } from '../generated/bindings';

const task = (over: Partial<WorkspaceTaskResponse> = {}): WorkspaceTaskResponse => ({
  id: 'task-1',
  workspaceId: 'ws-1',
  createdByWorkspaceAgentId: null,
  createdByDisplayName: null,
  assignedToWorkspaceAgentId: 'wa-1',
  assignedAgentDefinitionId: 'def-1',
  assignedAgentDisplayName: 'Coder',
  title: 'Fix it',
  instructions: 'fix',
  status: 'running',
  failureReason: null,
  resultSummary: null,
  error: null,
  sessionId: null,
  runId: null,
  parentSessionId: null,
  parentRunId: null,
  parentTaskId: null,
  depth: 0n,
  cycleNo: 1n,
  stopRequestedAt: null,
  createdAt: 1n,
  updatedAt: 1n,
  completedAt: null,
  ...over,
});

const stored = () => useTaskStore.getState().tasks['ws-1']?.['task-1'];

describe('taskStore', () => {
  beforeEach(() => useTaskStore.setState({ tasks: {}, seeded: {} }));

  it('upsert ignores older updatedAt', () => {
    const { upsertTask } = useTaskStore.getState();
    upsertTask(task({ status: 'completed', updatedAt: 5n }));
    upsertTask(task({ status: 'running', updatedAt: 4n }));
    expect(stored()?.status).toBe('completed');
    upsertTask(task({ status: 'failed', updatedAt: 6n }));
    expect(stored()?.status).toBe('failed');
  });

  it('upsert with the same updatedAt takes the later copy', () => {
    const { upsertTask } = useTaskStore.getState();
    upsertTask(task({ status: 'running', updatedAt: 5n }));
    upsertTask(task({ status: 'failed', updatedAt: 5n }));
    expect(stored()?.status).toBe('failed');
  });

  it.each(['completed', 'failed', 'stopped'] as const)('accepts a same-ms polled %s and rejects delayed active rows', (status) => {
    const { upsertTask, seedTasks } = useTaskStore.getState();
    const active = task();
    const terminal = task({ status });
    upsertTask(active);
    seedTasks('ws-1', [terminal]);
    expect(stored()).toBe(terminal);
    upsertTask(active);
    seedTasks('ws-1', [active]);
    expect(stored()).toBe(terminal);
  });

  it.each(['poll', 'event'])('reopens on a higher cycle at the same time via %s', (source) => {
    const { upsertTask, seedTasks } = useTaskStore.getState();
    const completed = task({ status: 'completed' });
    const reopened = task({ status: 'queued', cycleNo: 2n });
    upsertTask(completed);
    if (source === 'poll') seedTasks('ws-1', [reopened]);
    else upsertTask(reopened);
    expect(stored()).toBe(reopened);
    upsertTask(completed);
    seedTasks('ws-1', [completed]);
    expect(stored()).toBe(reopened);
  });

  it('keeps an equal-time running-to-queued event through a delayed running poll', () => {
    const { upsertTask, seedTasks } = useTaskStore.getState();
    const running = task();
    const queued = task({ status: 'queued' });
    upsertTask(running);
    upsertTask(queued);
    seedTasks('ws-1', [running]);
    expect(stored()).toBe(queued);
  });

  it('preserves task and map identities for identical poll and event copies', () => {
    const { upsertTask, seedTasks } = useTaskStore.getState();
    const current = task();
    seedTasks('ws-1', [current]);
    const state = useTaskStore.getState();
    upsertTask({ ...current });
    seedTasks('ws-1', [{ ...current }]);
    expect(useTaskStore.getState()).toBe(state);
    expect(stored()).toBe(current);
  });

  it('seed does not overwrite newer event copy', () => {
    const { upsertTask, seedTasks } = useTaskStore.getState();
    upsertTask(task({ status: 'completed', updatedAt: 5n }));
    seedTasks('ws-1', [task({ status: 'running', updatedAt: 3n })]);
    expect(stored()?.status).toBe('completed');
    expect(useTaskStore.getState().seeded['ws-1']).toBeTypeOf('number');
    seedTasks('ws-1', [task({ status: 'failed', updatedAt: 7n })]);
    expect(stored()?.status).toBe('failed');
  });
});
