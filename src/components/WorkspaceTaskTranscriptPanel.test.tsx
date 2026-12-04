import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

const mockInvoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: mockInvoke }));

// The transcript renders a real ChatMessageList; stub only its heavy leaves
// (markdown, charts) and the virtualizer, which windows by scroll geometry
// jsdom does not have. See ChatMessageList.test.tsx for the same mocks.
vi.mock('./common/VirtualizedList', () => ({
  default: <T,>({
    items,
    renderItem,
    itemKey,
    footer,
  }: {
    items: T[];
    renderItem: (item: T, index: number) => React.ReactNode;
    itemKey: (item: T) => string;
    footer?: React.ReactNode;
  }) => (
    <div data-testid="virtual-list">
      {items.map((item, index) => (
        <div key={itemKey(item)}>{renderItem(item, index)}</div>
      ))}
      {footer}
    </div>
  ),
}));
vi.mock('./Chat/MarkdownMessage', () => ({
  default: ({ content }: { content: string }) => <div data-testid="markdown">{content}</div>,
}));
vi.mock('./Chat/StreamingMarkdown', () => ({
  default: ({ content }: { content: string }) => <div data-testid="streaming">{content}</div>,
}));
vi.mock('./Chat/VegaChart', () => ({ default: () => <div data-testid="vega-chart" /> }));

import WorkspaceTaskTranscriptPanel from './WorkspaceTaskTranscriptPanel';
import { useAssistantStore } from '../assistant';
import { CHAT_REFRESH_INTERVAL_MS } from '../assistant/sessionChat';
import { useTask, useTaskStore } from '../workspace/taskStore';
import type {
  AssistantMessage,
  AssistantMessagePage,
  WorkspaceTaskResponse,
  WorkspaceTaskSendResponse,
} from '../generated/bindings';

const SESSION_ID = 'sess-task-1';

const task = (over: Partial<WorkspaceTaskResponse> = {}): WorkspaceTaskResponse => ({
  id: 'task-1',
  workspaceId: 'ws-1',
  createdByWorkspaceAgentId: 'agent-main',
  createdByDisplayName: 'Main',
  assignedToWorkspaceAgentId: 'agent-2',
  assignedAgentDefinitionId: 'def-2',
  assignedAgentDisplayName: 'Rust Architect',
  title: 'Port the reducer',
  instructions: 'do it',
  status: 'running',
  resultSummary: null,
  error: null,
  sessionId: SESSION_ID,
  runId: 'run-1',
  createdAt: 0n,
  updatedAt: 0n,
  completedAt: null,
  failureReason: null,
  parentSessionId: null,
  parentRunId: null,
  parentTaskId: null,
  depth: 0n,
  cycleNo: 0n,
  stopRequestedAt: null,
  ...over,
});

const message: AssistantMessage = {
  id: 'm1',
  sessionId: SESSION_ID,
  role: 'assistant',
  content: [{ type: 'text', text: 'porting the reducer' }],
  createdAt: 0n,
  orderKey: 0n,
  providerMetadata: null,
  origin: { kind: 'user' },
};

const session = { id: SESSION_ID, context: {}, createdAt: 0n, updatedAt: 0n };
const page = (messages: AssistantMessage[]): AssistantMessagePage => ({
  messages, toolCalls: [], hasMore: false, nextCursor: null, totalCount: messages.length,
});
const seedSession = (isStreaming: boolean) => {
  useAssistantStore.getState().loadSessionData(SESSION_ID, session, [message]);
  if (isStreaming) useAssistantStore.setState((state) => {
    state.sessions[SESSION_ID]!.isStreaming = true;
    state.sessions[SESSION_ID]!.runStartedAt = Date.now() - 8000;
  });
};

const finalMessage: AssistantMessage = {
  ...message, id: 'm2', orderKey: 1n, content: [{ type: 'text', text: 'Finished porting' }],
};
const transcriptResponse = (command: string) => {
  if (command === 'assistant_list_runs') return [];
  if (command === 'assistant_load_session_messages_page') return page([message]);
  if (command === 'assistant_get_session') return session;
  throw new Error(`Unexpected command ${command}`);
};

function LivePanel() {
  const currentTask = useTask('ws-1', 'task-1');
  return <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={currentTask} onClose={() => {}} />;
}

describe('WorkspaceTaskTranscriptPanel', () => {
  beforeEach(() => {
    mockInvoke.mockReset().mockImplementation(transcriptResponse);
    useAssistantStore.setState({
      sessions: {},
      streamingText: {},
      deliveredQueuedMessageIds: {},
    } as never);
    useTaskStore.setState({ tasks: {}, seeded: {} });
  });

  it('fetches a fresh final page when the task completes during bootstrap', async () => {
    let release!: (value: AssistantMessagePage) => void;
    const stale = new Promise<AssistantMessagePage>((resolve) => { release = resolve; });
    const read = vi.fn().mockReturnValueOnce(stale).mockResolvedValue(page([message, finalMessage]));
    mockInvoke.mockImplementation((command) => command === 'assistant_load_session_messages_page'
      ? read() : transcriptResponse(command));
    const { rerender } = render(
      <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />
    );
    await waitFor(() => expect(read).toHaveBeenCalledTimes(1));
    rerender(
      <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task({ status: 'completed' })} onClose={() => {}} />
    );
    await act(async () => { release(page([message])); });
    expect(await screen.findByText('Finished porting')).toBeInTheDocument();
    expect(read).toHaveBeenCalledTimes(2);
  });

  it('recovers a missed message on a queued task without overlapping refreshes', async () => {
    vi.useFakeTimers();
    try {
      seedSession(false);
      let persisted = [message];
      let release!: () => void;
      const slowRead = new Promise<void>((resolve) => { release = resolve; });
      const read = vi.fn(async () => {
        const snapshot = page(persisted);
        await slowRead;
        return snapshot;
      });
      mockInvoke.mockImplementation((command) => command === 'assistant_load_session_messages_page'
        ? read() : transcriptResponse(command));
      render(<WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task({ status: 'queued' })} onClose={() => {}} />);
      await act(async () => { await vi.advanceTimersByTimeAsync(2 * CHAT_REFRESH_INTERVAL_MS); });
      expect(read).toHaveBeenCalledTimes(1);
      persisted = [message, finalMessage];
      await act(async () => { release(); });
      expect(screen.queryByText('Finished porting')).toBeNull();
      await act(async () => { await vi.advanceTimersByTimeAsync(CHAT_REFRESH_INTERVAL_MS); });
      expect(screen.getByText('Finished porting')).toBeInTheDocument();
      expect(screen.getByText('Queued')).toBeInTheDocument();
      expect(read).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('recovers a final message committed after the last poll from the terminal task update alone', async () => {
    vi.useFakeTimers();
    try {
      seedSession(false);
      useTaskStore.getState().upsertTask(task());
      let persisted = [message];
      const read = vi.fn(() => page(persisted));
      mockInvoke.mockImplementation((command) => command === 'assistant_load_session_messages_page'
        ? read() : transcriptResponse(command));
      render(<LivePanel />);
      await act(async () => { await vi.advanceTimersByTimeAsync(CHAT_REFRESH_INTERVAL_MS); });
      expect(read).toHaveBeenCalledTimes(1);
      expect(screen.queryByText('Finished porting')).toBeNull();

      persisted = [message, finalMessage];
      await act(async () => {
        useTaskStore.getState().upsertTask(task({ status: 'completed', completedAt: 21n, updatedAt: 21n }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(CHAT_REFRESH_INTERVAL_MS); });
      expect(screen.getByText('Completed')).toBeInTheDocument();
      expect(screen.getByText('Finished porting')).toBeInTheDocument();
      expect(read).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('retries a failed final read after a same-ms terminal poll until a fresh page installs', async () => {
    vi.useFakeTimers();
    try {
      seedSession(false);
      const store = useTaskStore.getState();
      store.upsertTask(task());
      let release!: (value: AssistantMessagePage) => void;
      const retry = new Promise<AssistantMessagePage>((resolve) => { release = resolve; });
      const read = vi.fn().mockRejectedValueOnce(new Error('Unavailable')).mockReturnValueOnce(retry);
      mockInvoke.mockImplementation((command) => command === 'assistant_load_session_messages_page'
        ? read() : transcriptResponse(command));
      render(<LivePanel />);
      await act(async () => { store.seedTasks('ws-1', [task({ status: 'completed' })]); });
      expect(screen.getByText('Completed')).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(CHAT_REFRESH_INTERVAL_MS - 1); });
      expect(read).toHaveBeenCalledTimes(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(1 + 2 * CHAT_REFRESH_INTERVAL_MS); });
      expect(read).toHaveBeenCalledTimes(2);
      await act(async () => { release(page([message, finalMessage])); });
      expect(screen.getByText('Finished porting')).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(2 * CHAT_REFRESH_INTERVAL_MS); });
      expect(read).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(['close', 'workspace', 'task', 'session', 'cycle'])('cancels the failed read retry on %s change', async (change) => {
    vi.useFakeTimers();
    try {
      seedSession(false);
      const read = vi.fn().mockRejectedValueOnce(new Error('Unavailable')).mockResolvedValue(page([]));
      mockInvoke.mockImplementation((command, args) => {
        if (command === 'assistant_get_session') return { ...session, id: args.sessionId };
        return command === 'assistant_load_session_messages_page' ? read() : transcriptResponse(command);
      });
      const terminal = task({ status: 'stopped' });
      const panel = (workspaceId: string, value: WorkspaceTaskResponse) =>
        <WorkspaceTaskTranscriptPanel workspaceId={workspaceId} task={value} onClose={() => {}} />;
      const view = render(panel('ws-1', terminal));
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(read).toHaveBeenCalledTimes(1);
      if (change === 'close') view.unmount();
      else {
        const next = { ...terminal };
        if (change === 'task') next.id = 'task-2';
        if (change === 'session') next.sessionId = 'sess-2';
        if (change === 'cycle') next.cycleNo++;
        await act(async () => { view.rerender(panel(change === 'workspace' ? 'ws-2' : 'ws-1', next)); });
        expect(read).toHaveBeenCalledTimes(2);
      }
      await act(async () => { await vi.advanceTimersByTimeAsync(2 * CHAT_REFRESH_INTERVAL_MS); });
      expect(read).toHaveBeenCalledTimes(change === 'close' ? 1 : 2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('keeps a confirmed missing session visible until the transcript reopens', async () => {
    vi.useFakeTimers();
    try {
      const lookup = vi.fn().mockResolvedValue(null);
      mockInvoke.mockImplementation((command) => command === 'assistant_get_session'
        ? lookup() : transcriptResponse(command));
      const panel = (value: WorkspaceTaskResponse) =>
        <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={value} onClose={() => {}} />;
      const view = render(panel(task({ status: 'queued', sessionId: null })));
      await act(async () => { await vi.advanceTimersByTimeAsync(2 * CHAT_REFRESH_INTERVAL_MS); });
      expect(mockInvoke).not.toHaveBeenCalled();
      await act(async () => { view.rerender(panel(task())); });
      expect(screen.getByText('Session not found.')).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(3 * CHAT_REFRESH_INTERVAL_MS); });
      expect(lookup).toHaveBeenCalledTimes(1);
      expect(screen.getByText('Session not found.')).toBeInTheDocument();

      view.unmount();
      lookup.mockResolvedValue(session);
      await act(async () => { render(panel(task())); });
      expect(lookup).toHaveBeenCalledTimes(2);
      expect(screen.getByText('porting the reducer')).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it('retries the initial session lookup before the first active page can be polled', async () => {
    vi.useFakeTimers();
    try {
      const lookup = vi.fn().mockRejectedValueOnce(new Error('Unavailable')).mockResolvedValue(session);
      mockInvoke.mockImplementation((command) => command === 'assistant_get_session'
        ? lookup() : transcriptResponse(command));
      render(<WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(screen.getByText('Unavailable')).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(CHAT_REFRESH_INTERVAL_MS); });
      expect(screen.getByText('porting the reducer')).toBeInTheDocument();
      expect(lookup).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('reads past an outstanding poll once when a cached task stops', async () => {
    vi.useFakeTimers();
    try {
      seedSession(false);
      let release!: (value: AssistantMessagePage) => void;
      const stale = new Promise<AssistantMessagePage>((resolve) => { release = resolve; });
      const read = vi.fn().mockReturnValueOnce(stale).mockResolvedValue(page([message, finalMessage]));
      mockInvoke.mockImplementation((command) => command === 'assistant_load_session_messages_page'
        ? read() : transcriptResponse(command));
      const { rerender } = render(
        <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />
      );
      await act(async () => { await vi.advanceTimersByTimeAsync(CHAT_REFRESH_INTERVAL_MS); });
      expect(read).toHaveBeenCalledTimes(1);
      rerender(
        <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task({ status: 'stopped' })} onClose={() => {}} />
      );
      await act(async () => { release(page([message])); });
      expect(screen.getByText('Finished porting')).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(CHAT_REFRESH_INTERVAL_MS * 2); });
      expect(read).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('rereads a cached transcript reopened after completion', async () => {
    seedSession(false);
    const { unmount } = render(
      <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />
    );
    unmount();
    mockInvoke.mockImplementation((command) => command === 'assistant_load_session_messages_page'
      ? page([message, finalMessage]) : transcriptResponse(command));
    render(
      <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task({ status: 'completed' })} onClose={() => {}} />
    );
    expect(await screen.findByText('Finished porting')).toBeInTheDocument();
  });

  it('never shows a running footer in the transcript, streaming or not', () => {
    // The task card that opens this panel and the header right above already
    // say who is running. A third marker inside the log is noise — and it
    // used to appear only when the store had seen the run start live
    // (`loadSessionData` hydrates `isStreaming: false`), so a transcript
    // opened mid-run showed nothing and read as a bug.
    for (const isStreaming of [true, false]) {
      seedSession(isStreaming);
      const { unmount } = render(
        <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />
      );
      expect(screen.getByText('porting the reducer')).not.toBeNull();
      expect(screen.queryByRole('img', { name: 'Working' })).toBeNull();
      expect(screen.queryByText(/^\d+:\d\d$/)).toBeNull();
      unmount();
    }
  });

  it('puts the task state on the header face instead', async () => {
    seedSession(true);
    const { rerender } = render(
      <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />
    );
    const face = () => screen.getByRole('img', { name: 'Rust Architect' });
    expect(face().dataset.activity).toBe('running');

    await act(async () => {
      rerender(
        <WorkspaceTaskTranscriptPanel
          workspaceId="ws-1"
          task={task({ status: 'failed', completedAt: 1n })}
          onClose={() => {}}
        />
      );
    });
    expect(face().dataset.activity).toBe('none');

    await act(async () => {
      rerender(
        <WorkspaceTaskTranscriptPanel
          workspaceId="ws-1"
          task={task({ status: 'completed', completedAt: 1n })}
          onClose={() => {}}
        />
      );
    });
    expect(face().dataset.activity).toBe('none');
  });

  it('task transcript assistant header shows assignee', () => {
    seedSession(false);
    render(<WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />);
    // The assistant row is signed by the agent the task was handed to — the
    // header's name and the row's name — never "Clai". With an empty roster
    // the agent reads as removed, from the task's own copy of its name.
    expect(screen.getAllByText('Rust Architect').length).toBeGreaterThan(0);
    expect(screen.getByText('(removed)')).toBeInTheDocument();
    expect(screen.queryByText('Clai')).toBeNull();
  });

  it('task session shows message from non-manager agent', () => {
    const instruction: AssistantMessage = {
      ...message,
      id: 'm0',
      role: 'user',
      content: [{ type: 'text', text: 'Port it, please' }],
      origin: {
        kind: 'agent',
        agent: { workspaceAgentId: 'agent-3', displayName: 'Planner', isDefault: false },
      },
    };
    useAssistantStore.setState({
      sessions: {
        [SESSION_ID]: {
          messages: [instruction, message],
          latestPageOrder: message.orderKey,
          toolCalls: [],
          isStreaming: false,
          runStartedAt: null,
          pendingAskUser: null,
        },
      },
    } as never);
    render(<WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />);
    expect(screen.getByText('Planner')).toBeInTheDocument();
    expect(screen.getByText('Port it, please')).toBeInTheDocument();
    expect(screen.queryByText('Main agent')).toBeNull();
    expect(screen.queryByText('You')).toBeNull();
  });

  it('stop chip shows Stop requested, then leaves the resume hint to the composer', async () => {
    seedSession(false);
    const { rerender } = render(
      <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task()} onClose={() => {}} />
    );
    expect(screen.getByRole('button', { name: 'Stop task Port the reducer' })).toBeEnabled();
    expect(screen.queryByText(/Stop requested/)).toBeNull();

    await act(async () => {
      rerender(
        <WorkspaceTaskTranscriptPanel
          workspaceId="ws-1"
          task={task({ status: 'stopping' })}
          onClose={() => {}}
        />
      );
    });
    expect(screen.getByText('Stop requested · waiting for a safe point')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Stop task Port the reducer' })).toBeDisabled();

    await act(async () => {
      rerender(
        <WorkspaceTaskTranscriptPanel
          workspaceId="ws-1"
          task={task({ status: 'stopped' })}
          onClose={() => {}}
        />
      );
    });
    expect(screen.queryByText(/Stop requested/)).toBeNull();
    expect(screen.queryByText(/resume/)).toBeNull();
    expect(screen.getByPlaceholderText('Message Rust Architect…')).toBeEnabled();
    expect(screen.queryByRole('button', { name: 'Stop task Port the reducer' })).toBeNull();
  });

  describe('task composer', () => {
    const sent: AssistantMessage = {
      ...message,
      id: 'm-sent',
      role: 'user',
      content: [{ type: 'text', text: 'Also check the CHANGELOG' }],
    };
    const sendResponse = (
      queued: boolean,
      over: Partial<WorkspaceTaskResponse> = {}
    ): WorkspaceTaskSendResponse => ({
      task: task({ updatedAt: 5n, ...over }),
      message: sent,
      queued,
      run: null,
    });
    const composer = () => screen.getByRole('textbox', { name: /^Message Rust Architect/ });
    const renderPanel = (over: Partial<WorkspaceTaskResponse> = {}) =>
      render(
        <WorkspaceTaskTranscriptPanel workspaceId="ws-1" task={task(over)} onClose={() => {}} />
      );
    const send = async (text = 'Also check the CHANGELOG') =>
      userEvent.type(composer(), `${text}{Enter}`);

    it('composer is enabled for every task status with a session', () => {
      seedSession(false);
      const states: Partial<WorkspaceTaskResponse>[] = [
        { status: 'queued' },
        { status: 'running', runId: null },
        { status: 'stopping' },
        { status: 'stopped' },
        { status: 'completed', runId: null },
        { status: 'failed' },
      ];
      for (const state of states) {
        const { unmount } = renderPanel(state);
        expect(composer()).toHaveAttribute('placeholder', 'Message Rust Architect…');
        expect(composer()).toBeEnabled();
        unmount();
      }
    });

    it('composer is disabled without a session', () => {
      renderPanel({ status: 'queued', sessionId: null });
      expect(composer()).toBeDisabled();
    });

    it('send to running task marks queued chip', async () => {
      seedSession(true);
      mockInvoke.mockResolvedValue(sendResponse(true));
      renderPanel();
      await send();
      expect(mockInvoke).toHaveBeenCalledWith('workspace_send_task_message', {
        request: { workspaceId: 'ws-1', taskId: 'task-1', message: 'Also check the CHANGELOG' },
      });
      expect(await screen.findByText('Queued')).toBeInTheDocument();
      expect(composer()).toHaveValue('');
    });

    it('queued_messages_delivered clears task chip', async () => {
      seedSession(true);
      mockInvoke.mockResolvedValue(sendResponse(true));
      renderPanel();
      await send();
      expect(await screen.findByText('Queued')).toBeInTheDocument();
      act(() => {
        useAssistantStore.getState().markQueuedMessagesDelivered(SESSION_ID, ['m-sent']);
      });
      expect(screen.queryByText('Queued')).toBeNull();
    });

    it('unqueued send shows no chip', async () => {
      seedSession(true);
      mockInvoke.mockResolvedValue(sendResponse(false));
      renderPanel();
      await send();
      expect(await screen.findByText('Also check the CHANGELOG')).toBeInTheDocument();
      expect(screen.queryByText('Queued')).toBeNull();
    });

    it('send from a completed task starts a new cycle', async () => {
      seedSession(false);
      mockInvoke.mockImplementation((command) => command === 'workspace_send_task_message'
        ? sendResponse(false, { status: 'running', cycleNo: 1n }) : transcriptResponse(command));
      renderPanel({ status: 'completed' });
      await send();
      expect(mockInvoke).toHaveBeenCalledWith('workspace_send_task_message', {
        request: { workspaceId: 'ws-1', taskId: 'task-1', message: 'Also check the CHANGELOG' },
      });
      expect(await screen.findByText('Also check the CHANGELOG')).toBeInTheDocument();
      expect(screen.queryByText('Queued')).toBeNull();
    });

    it('send error keeps text and shows alert', async () => {
      seedSession(false);
      mockInvoke.mockRejectedValue('Message is too long');
      renderPanel({ status: 'running' });
      await send('Try again');
      expect(await screen.findByRole('alert')).toHaveTextContent('Message is too long');
      expect(composer()).toHaveValue('Try again');
    });
  });
});
