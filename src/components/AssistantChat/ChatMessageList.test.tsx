import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, fireEvent, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Outlet, Route, Routes } from 'react-router';

// VirtualizedList windows its children by scroll geometry, which jsdom
// doesn't have (zero heights). Replace it with a plain list that renders
// every item, so we exercise ChatMessageList's grouping/segmenting logic
// rather than the virtualizer.
vi.mock('../common/VirtualizedList', () => ({
  default: <T,>({
    items,
    renderItem,
    itemKey,
    footer,
    forceScrollToBottomKey,
  }: {
    items: T[];
    renderItem: (item: T, index: number) => React.ReactNode;
    itemKey: (item: T) => string;
    footer?: React.ReactNode;
    forceScrollToBottomKey?: string | null;
  }) => (
    <div data-testid="virtual-list" data-force-scroll-key={forceScrollToBottomKey ?? undefined}>
      {items.map((item, index) => (
        <div key={itemKey(item)}>{renderItem(item, index)}</div>
      ))}
      {footer}
    </div>
  ),
}));

// MarkdownMessage / StreamingMarkdown render markdown via heavy deps
// (react-markdown, prism). For these tests we only care that the text
// reaches the DOM, so render it plainly.
vi.mock('../Chat/MarkdownMessage', async () => {
  const { useWorkspaceFileLocation } = await import('../Chat/WorkspaceFileContext');
  const MarkdownMock = ({ content }: { content: string }) => {
    // Expose the workspace location markdown would resolve relative links
    // (`.vl.json` charts, `data.url`) against.
    const location = useWorkspaceFileLocation();
    return (
      <div data-testid="markdown" data-workspace={location?.workspaceId ?? ''} data-base={location?.basePath ?? ''}>
        {content}
      </div>
    );
  };
  return { default: MarkdownMock };
});
vi.mock('../Chat/StreamingMarkdown', async () => {
  const { useWorkspaceFileLocation } = await import('../Chat/WorkspaceFileContext');
  const StreamingMock = ({ content }: { content: string }) => {
    const location = useWorkspaceFileLocation();
    return (
      <div
        data-testid="streaming"
        data-workspace={location?.workspaceId ?? ''}
        data-opens={String(!!location?.openFile)}
        data-activates={String(!!location?.activateFile)}
      >
        {content}
      </div>
    );
  };
  return { default: StreamingMock };
});
// VegaChart pulls in vega-embed; stubbed so a stray chart card is detectable.
vi.mock('../Chat/VegaChart', () => ({
  default: ({ specPath }: { specPath?: string }) => (
    <div data-testid="vega-chart" data-spec-path={specPath ?? ''} />
  ),
}));

// ImageAttachment loads bytes from the workspace image store; stub the fetch
// so the transcript renders a data-URL thumbnail without a real backend.
vi.mock('../../workspace/client', () => ({
  readWorkspaceFileBase64: vi.fn(async () => ({
    path: '.clai/images/abc.png',
    mime: 'image/png',
    base64: 'QUJD',
  })),
}));

// Rows get only a compact view of each call; the full result is fetched on
// expand. Tests seed it per call id.
const fullResults = vi.hoisted(() => new Map<string, unknown>());
const getToolCallResult = vi.hoisted(() =>
  vi.fn(async (_workspaceId: string, _sessionId: string, toolCallId: string): Promise<unknown> =>
    fullResults.get(toolCallId) ?? null
  )
);
const fullInputs = vi.hoisted(() => new Map<string, unknown>());
const getToolCallInput = vi.hoisted(() =>
  vi.fn(async (_workspaceId: string, _sessionId: string, toolCallId: string): Promise<unknown> =>
    fullInputs.get(toolCallId) ?? null
  )
);
vi.mock('../../assistant/client', () => ({ getToolCallResult, getToolCallInput }));

import ChatMessageList from './ChatMessageList';
import { clearToolCallResultCache } from '../../assistant/toolCallResult';
import type { RunRetry } from '../../assistant/sessionStore';
import { mainIdentity } from '../Agents/agentIdentity';
import { useTaskStore } from '../../workspace/taskStore';
import { WorkspaceFileContext } from '../Chat/WorkspaceFileContext';
import type {
  AgentRefSnapshot,
  AssistantMessage,
  ToolInvocation,
  WorkspaceAgentResponse,
  WorkspaceTaskResponse,
} from '../../generated/bindings';

// Whose face the in-flight footer wears. A module constant, the way call
// sites are required to pass it (the footer memoizes on the reference).
const RUNNING_IDENTITY = mainIdentity();

const msg = (
  over: Partial<AssistantMessage> & Pick<AssistantMessage, 'id' | 'role' | 'content'>
): AssistantMessage => ({
  sessionId: 'sess-1',
  createdAt: 0n,
  orderKey: 0n,
  providerMetadata: null,
  origin: { kind: 'user' },
  ...over,
});

const liveTask = (over: Partial<WorkspaceTaskResponse> = {}): WorkspaceTaskResponse => ({
  id: 'task-1',
  workspaceId: 'ws-1',
  createdByWorkspaceAgentId: 'wa-main',
  createdByDisplayName: 'Manager',
  assignedToWorkspaceAgentId: 'wa-rev',
  assignedAgentDefinitionId: 'def-rev',
  assignedAgentDisplayName: 'Reviewer',
  title: 'Review PR #231',
  instructions: 'review',
  status: 'running',
  resultSummary: null,
  error: null,
  sessionId: 'sess-rev',
  runId: 'run-1',
  createdAt: 0n,
  updatedAt: 1n,
  completedAt: null,
  failureReason: null,
  parentSessionId: null,
  parentRunId: null,
  parentTaskId: null,
  depth: 0n,
  cycleNo: 1n,
  stopRequestedAt: null,
  ...over,
});

describe('ChatMessageList', () => {
  beforeEach(() => {
    clearToolCallResultCache();
    fullResults.clear();
    getToolCallResult.mockClear();
    fullInputs.clear();
    getToolCallInput.mockClear();
  });

  it('renders a user message and an assistant text reply', () => {
    const messages: AssistantMessage[] = [
      msg({ id: 'm1', role: 'user', content: [{ type: 'text', text: 'hello there' }] }),
      msg({ id: 'm2', role: 'assistant', content: [{ type: 'text', text: 'general kenobi' }] }),
    ];
    render(<ChatMessageList workspaceId="ws-1" messages={messages} />);
    expect(screen.getByText('hello there')).toBeInTheDocument();
    expect(screen.getByText('general kenobi')).toBeInTheDocument();
    expect(screen.getByText('You')).toBeInTheDocument();
    expect(screen.getByText('Clai')).toBeInTheDocument();
  });

  it('offers the previous and next typed message only in the workspace conversation, once one is loaded', () => {
    const typed = msg({ id: 'm1', role: 'user', content: [{ type: 'text', text: 'typed' }] });
    const agent = { workspaceAgentId: 'wa-1', agentDefinitionId: 'def-1', displayName: 'Reviewer', isDefault: false, avatar: null };
    const fromAgent = msg({ ...typed, id: 'm2', origin: { kind: 'agent', agent } });
    const jumps = () => screen.queryAllByRole('button', { name: /^My / })
      .map((button) => [button.getAttribute('aria-label'), button.title]);

    const { rerender } = render(
      <ChatMessageList workspaceId="ws-1" messages={[fromAgent]} isWorkspaceConversation />
    );
    expect(jumps()).toEqual([]);
    rerender(<ChatMessageList workspaceId="ws-1" messages={[fromAgent, typed]} isWorkspaceConversation />);
    expect(jumps()).toEqual([
      ['My previous message', 'My previous message'],
      ['My next message', 'My next message'],
    ]);
    rerender(<ChatMessageList workspaceId="ws-1" messages={[fromAgent, typed]} />);
    expect(jumps()).toEqual([]);
  });

  it('names the user turn for screen readers only, and widens it while a queued message is edited', () => {
    render(
      <ChatMessageList
        workspaceId="ws-1"
        messages={[msg({ id: 'u1', role: 'user', content: [{ type: 'text', text: 'ship it' }] })]}
        queuedMessageIds={['u1']}
        onEditQueuedMessage={vi.fn()}
      />
    );
    expect(screen.getByText('You')).toHaveClass('sr-only');
    const bubble = screen.getByText('ship it').closest('[class*="userMessage_"]') as HTMLElement;
    expect(bubble.className).not.toMatch(/userMessageEditing_/);
    fireEvent.click(screen.getByRole('button', { name: 'Edit queued message' }));
    expect(screen.getByRole('textbox').closest('[class*="userMessage_"]')?.className).toMatch(/userMessageEditing_/);
  });

  it('renders a single tool call with its (cleaned) name and result', () => {
    const messages: AssistantMessage[] = [
      msg({
        id: 'm1',
        role: 'assistant',
        content: [
          {
            type: 'tool_use',
            tool_call_id: 'tc-1',
            tool_name: 'mcp.abc123.get_metric_data',
            arguments: {},
          },
        ],
      }),
    ];
    const toolCalls: ToolInvocation[] = [
      {
        id: 'tc-1',
        runId: 'r-1',
        sessionId: 'sess-1',
        toolName: 'mcp.abc123.get_metric_data',
        params: {},
        status: 'completed',
        result: 'done',
        hasFullResult: true,
        hasFullInput: false,
        error: null,
        startedAt: 0n,
        completedAt: 1n,
      },
    ];
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    // cleanToolName strips the mcp.<id>. prefix.
    expect(screen.getByText('get_metric_data')).toBeInTheDocument();
  });

  const chartCall = (over: Partial<ToolInvocation>): [AssistantMessage[], ToolInvocation[]] => [
    [
      msg({
        id: 'm1',
        role: 'assistant',
        content: [
          { type: 'tool_use', tool_call_id: 'tc-1', tool_name: 'create_vega_chart', arguments: {} },
        ],
      }),
    ],
    [
      {
        id: 'tc-1',
        runId: 'r-1',
        sessionId: 'sess-1',
        toolName: 'create_vega_chart',
        params: { title: 'Q3 Revenue', spec: {} },
        status: 'completed',
        result: { ok: true, path: 'charts/q3-revenue.vl.json', display: true }, // legacy `display` is ignored
        hasFullResult: true,
        hasFullInput: false,
        error: null,
        startedAt: 0n,
        completedAt: 1n,
        ...over,
      },
    ],
  ];

  it('shows a saved chart call as a plain expandable row, with no open action', () => {
    const [messages, toolCalls] = chartCall({});
    render(
      <ChatMessageList
        messages={messages}
        toolCalls={toolCalls}
        workspaceId="ws-1"
      />
    );
    const row = screen.getByRole('button', { name: /Q3 Revenue/ });
    expect(row).toHaveAttribute('aria-expanded', 'false');
    expect(screen.getByText('Chart')).toBeInTheDocument();
    expect(screen.queryByText(/Open chart/)).toBeNull();
    expect(screen.queryByRole('button', { name: /^Open/ })).toBeNull();
    expect(screen.queryByTestId('vega-chart')).toBeNull();

    fireEvent.click(row);
    expect(row).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByText('Output')).toBeInTheDocument();
  });

  it('shows a running chart call as a plain tool row', () => {
    const [messages, toolCalls] = chartCall({
      status: 'running',
      result: null,
      hasFullResult: false,
      completedAt: null,
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    expect(screen.getByRole('button', { name: /Q3 Revenue/ })).toHaveAttribute('aria-expanded', 'false');
    expect(screen.getByText('running…')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Open chart/ })).toBeNull();
    expect(screen.queryByText(/Open chart/)).toBeNull();
  });

  it('keeps a failed chart call expandable, so its error stays reachable', () => {
    const [messages, toolCalls] = chartCall({
      status: 'failed',
      result: null,
      hasFullResult: false,
      error: 'The spec is not a valid Vega-Lite chart',
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    const row = screen.getByRole('button', { name: /Q3 Revenue/ });
    expect(row).toHaveAttribute('aria-expanded', 'false');
    expect(screen.queryByText(/Open chart/)).toBeNull();
    fireEvent.click(row);
    expect(row).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByText('Output')).toBeInTheDocument();
    expect(screen.getByText(/The spec is not a valid Vega-Lite chart/)).toBeInTheDocument();
  });

  it("hands a reply's .vl.json embed to markdown with the workspace to resolve it against", () => {
    const [toolMessages, toolCalls] = chartCall({});
    const reply = msg({
      id: 'm2',
      role: 'assistant',
      content: [{ type: 'text', text: '![Q3 Revenue](/charts/q3-revenue.vl.json)' }],
    });
    render(
      <ChatMessageList
        messages={[...toolMessages, reply]}
        toolCalls={toolCalls}
        workspaceId="ws-1"
      />
    );
    const markdown = screen.getByText('![Q3 Revenue](/charts/q3-revenue.vl.json)');
    expect(markdown).toHaveAttribute('data-workspace', 'ws-1');
  });

  it('gives message links the activation route only when one is passed', () => {
    // Assistant text renders through StreamingMarkdown.
    const messages = [msg({ id: 'm2', role: 'assistant', content: [{ type: 'text', text: '[plot](plot.png)' }] })];
    const page = (onActivateFile?: () => void) => (
      <WorkspaceFileContext.Provider value={{ workspaceId: 'ws-1', basePath: '', openFile: vi.fn() }}>
        <ChatMessageList workspaceId="ws-1" messages={messages} onActivateFile={onActivateFile} />
      </WorkspaceFileContext.Provider>
    );
    const { rerender } = render(page(vi.fn()));
    const text = () => screen.getByText('[plot](plot.png)');
    expect(text()).toHaveAttribute('data-testid', 'streaming');
    expect(text()).toHaveAttribute('data-activates', 'true');
    expect(text()).toHaveAttribute('data-opens', 'true');

    // A task log passes none and keeps the page's preview opener.
    rerender(page());
    expect(text()).toHaveAttribute('data-activates', 'false');
    expect(text()).toHaveAttribute('data-opens', 'true');
  });

  const taskPayload = (over: Record<string, unknown> = {}) => ({
    ok: true,
    task: {
      id: 'task-9',
      workspaceId: 'ws-1',
      assignedToWorkspaceAgentId: 'wa-review',
      assignedAgentDefinitionId: 'def-review',
      title: 'Round 3 review',
      instructions: 'Review the branch end to end.',
      status: 'queued',
      resultSummary: null,
      error: null,
      ...over,
    },
  });

  const taskCalls = (
    calls: Array<{ tool: string; result: ToolInvocation['result'] }>
  ): { messages: AssistantMessage[]; toolCalls: ToolInvocation[] } => ({
    messages: [
      msg({
        id: 'm1',
        role: 'assistant',
        content: calls.map((call, i) => ({
          type: 'tool_use' as const,
          tool_call_id: `tk-${i}`,
          tool_name: call.tool,
          arguments: {},
        })),
      }),
    ],
    toolCalls: calls.map((call, i) => ({
      id: `tk-${i}`,
      runId: 'r-1',
      sessionId: 'sess-1',
      toolName: call.tool,
      params: {},
      status: 'completed',
      result: call.result,
      hasFullResult: true,
      hasFullInput: false,
      error: null,
      startedAt: 0n,
      completedAt: 1n,
    })),
  });

  it('draws a delegated task as a card, and opens it on click', async () => {
    const onOpenTask = vi.fn();
    const { messages, toolCalls } = taskCalls([
      { tool: 'workspace_assignTask', result: taskPayload() },
    ]);
    render(
      <ChatMessageList workspaceId="ws-1"
        messages={messages}
        toolCalls={toolCalls}
        taskRoster={[]}
        onOpenTask={onOpenTask}
      />
    );
    expect(screen.getByText('Round 3 review')).toBeInTheDocument();
    expect(screen.getByText('Delegated to')).toBeInTheDocument();
    // The card replaces the row: no raw tool name is shown.
    expect(screen.queryByText('workspace_assignTask')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: /Round 3 review/ }));
    expect(onOpenTask).toHaveBeenCalledWith('task-9');
  });

  it('keeps a failed assignment as a plain row, where its error is', () => {
    const { messages, toolCalls } = taskCalls([
      { tool: 'workspace_assignTask', result: null },
    ]);
    toolCalls[0]!.status = 'failed';
    toolCalls[0]!.error = 'workspaceAgentId must be one of the workspace agent ids';
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    expect(screen.getByText('workspace_assignTask')).toBeInTheDocument();
    expect(screen.queryByText('Round 3 review')).toBeNull();
  });

  it('collapses the polls of a wait but never the answer', () => {
    const { messages, toolCalls } = taskCalls([
      { tool: 'workspace_assignTask', result: taskPayload() },
      ...Array.from({ length: 6 }, () => ({
        tool: 'workspace_getTaskResult',
        result: taskPayload({ status: 'running' }),
      })),
      {
        tool: 'workspace_getTaskResult',
        result: taskPayload({ status: 'completed', resultSummary: 'Found 3 issues.' }),
      },
    ]);
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} taskRoster={[]} />);

    // Six identical "still running" lines collapse down to the last two.
    expect(screen.getByText('Show 4 earlier calls')).toBeInTheDocument();
    expect(screen.getAllByText('Running')).toHaveLength(2);
    // The hand-off and the answer are cards of their own, outside the run.
    expect(screen.getByText('Delegated to')).toBeInTheDocument();
    expect(screen.getByText('Completed')).toBeInTheDocument();
    // The summary is written for the agent; the card leaves it to the task log.
    expect(screen.queryByText('Found 3 issues.')).toBeNull();
  });

  it('keeps every card in the order its call was made', () => {
    // A card leaves the run it was found in; it must re-enter the transcript
    // where it happened. An answer printed above the polls it followed would
    // read as if the task finished before it was waited on.
    const { messages, toolCalls } = taskCalls([
      { tool: 'workspace_assignTask', result: taskPayload() },
      { tool: 'workspace_getTaskResult', result: taskPayload({ status: 'running' }) },
      {
        tool: 'workspace_getTaskResult',
        result: taskPayload({ status: 'completed', resultSummary: 'Found 3 issues.' }),
      },
      { tool: 'workspace_assignTask', result: taskPayload({ id: 'task-10', title: 'Round 4 review' }) },
    ]);
    const { container } = render(
      <ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} taskRoster={[]} />
    );
    const text = container.textContent ?? '';
    const at = (needle: string) => {
      const index = text.indexOf(needle);
      expect(index, `${needle} is missing`).toBeGreaterThan(-1);
      return index;
    };
    // hand-off → the slim poll in its run → the answer → the next hand-off.
    expect(at('Round 3 review')).toBeLessThan(at('Running'));
    expect(at('Running')).toBeLessThan(at('Completed'));
    expect(at('Completed')).toBeLessThan(at('Round 4 review'));
  });

  describe('task actions', () => {
    beforeEach(() => {
      useTaskStore.setState({ tasks: {}, seeded: {} });
    });

    const crewMember = (id: string, displayName: string): WorkspaceAgentResponse => ({
      id,
      workspaceId: 'ws-1',
      agentDefinitionId: `def-${id}`,
      displayName,
      enabled: true,
      isDefault: id === 'wa-main',
      agentName: null,
      agentDescription: null,
      providerConnectionIds: [],
      skillIds: [],
      selectedMcpServerIds: [],
      execution: {},
      avatar: null,
      createdAt: 1n,
      updatedAt: 1n,
    });
    const crew = [crewMember('wa-main', 'Manager'), crewMember('wa-review', 'Frontend Architect')];
    const sender: AgentRefSnapshot = {
      workspaceAgentId: 'wa-main',
      agentDefinitionId: 'def-wa-main',
      displayName: 'Manager',
      isDefault: true,
    };

    const actionCalls = (tool: string, result: ToolInvocation['result'], message?: string) => {
      const calls = taskCalls([{ tool, result }]);
      // What the chat receives: the compact params of a send keep only its message.
      calls.toolCalls[0]!.params = message === undefined ? { taskId: 'task-9' } : { message };
      calls.toolCalls[0]!.hasFullInput = true;
      return calls;
    };

    const renderActions = (calls: ReturnType<typeof actionCalls>, onOpenTask?: (id: string) => void) =>
      render(
        <ChatMessageList workspaceId="ws-1"
          messages={calls.messages}
          toolCalls={calls.toolCalls}
          taskRoster={crew}
          owner={sender}
          onOpenTask={onOpenTask}
        />
      );

    /** The communication card: the element that holds the sender → recipient line. */
    const actionCard = () => screen.getByText('→').closest<HTMLElement>('button, div')!;

    /** Sender, then the arrow, then recipient — the Main signs as "Main". */
    const expectRoute = (card: HTMLElement) => {
      const text = card.textContent ?? '';
      const at = ['Main', '→', 'Frontend Architect'].map((needle) => text.indexOf(needle));
      expect(at.every((index) => index > -1), text).toBe(true);
      expect(at).toEqual([...at].sort((a, b) => a - b));
    };

    const expectNoStatus = (card: HTMLElement) => {
      for (const label of ['Queued', 'Running', 'Stopping', 'Stopped', 'Completed']) {
        expect(within(card).queryByText(label)).toBeNull();
      }
    };

    it('draws a stop as a request from the turn\'s agent to the assignee, without a status', () => {
      // Even a live status that moved on must not reappear as a pill.
      useTaskStore.getState().upsertTask(liveTask({ id: 'task-9', status: 'stopped' }));
      const onOpenTask = vi.fn();
      renderActions(
        actionCalls(
          'mcp__clai__workspace_stopTask',
          taskPayload({ status: 'stopping', error: 'Earlier cycle failed.' })
        ),
        onOpenTask
      );
      const card = actionCard();
      expectRoute(card);
      expect(within(card).getByText('Requested to stop')).toBeInTheDocument();
      expectNoStatus(card);
      expect(screen.queryByText('Earlier cycle failed.')).toBeNull();
      expect(screen.queryByText('Review the branch end to end.')).toBeNull();
      expect(screen.queryByText(/workspace_stopTask/)).toBeNull();

      // The whole card is the button; nothing inside it is a second one.
      expect(card.tagName).toBe('BUTTON');
      expect(within(card).queryByRole('button')).toBeNull();
      fireEvent.click(card);
      expect(onOpenTask).toHaveBeenCalledWith('task-9');
    });

    it('shows a message\'s text inside the card, sender → recipient, without a status', () => {
      const onOpenTask = vi.fn();
      renderActions(
        actionCalls(
          'workspace_sendTaskMessage',
          taskPayload({ status: 'completed', resultSummary: 'Previous cycle summary.' }),
          'Also check the migration.'
        ),
        onOpenTask
      );
      const card = actionCard();
      expectRoute(card);
      expect(within(card).getByText('Also check the migration.')).toBeInTheDocument();
      // The text can hold links, so the card is no button; its title opens the task.
      expect(card.tagName).toBe('DIV');
      fireEvent.click(within(card).getByRole('button', { name: 'Round 3 review' }));
      expect(onOpenTask).toHaveBeenCalledWith('task-9');
      expect(within(card).queryByText('Requested to stop')).toBeNull();
      expectNoStatus(card);
      expect(screen.queryByText('Previous cycle summary.')).toBeNull();
      expect(screen.queryByText('workspace_sendTaskMessage')).toBeNull();
      // Not clipped: the preview is the whole message, nothing to fetch.
      expect(screen.queryByRole('button', { name: /full message/ })).toBeNull();
      expect(getToolCallInput).not.toHaveBeenCalled();
    });

    it('fetches the rest of a clipped message only on demand', async () => {
      fullInputs.set('tk-0', { taskId: 'task-9', message: 'Also check the migration, then the seeds.' });
      renderActions(
        actionCalls('workspace_sendTaskMessage', taskPayload({ status: 'running' }), 'Also check the…')
      );
      expect(screen.getByText('Also check the…')).toBeInTheDocument();
      expect(getToolCallInput).not.toHaveBeenCalled();

      fireEvent.click(screen.getByRole('button', { name: 'Show full message' }));
      expect(await screen.findByText('Also check the migration, then the seeds.')).toBeInTheDocument();
      expect(getToolCallInput).toHaveBeenCalledWith('ws-1', 'sess-1', 'tk-0');
    });

    it('signs a stop in a text-and-tool turn with the owner, or Clai without one', () => {
      const calls = actionCalls('workspace_stopTask', taskPayload({ status: 'stopping' }));
      // A turn with prose renders through the message block, not the merged tool group.
      calls.messages[0]!.content.unshift({ type: 'text', text: 'Stopping the review.' });
      const props = { workspaceId: 'ws-1', messages: calls.messages, toolCalls: calls.toolCalls, taskRoster: crew };
      const { rerender } = render(<ChatMessageList {...props} owner={sender} />);
      expect(screen.getByText('Stopping the review.')).toBeInTheDocument();
      expectRoute(actionCard());

      rerender(<ChatMessageList {...props} />);
      const text = actionCard().textContent ?? '';
      expect(text.indexOf('Clai')).toBeGreaterThan(-1);
      expect(text.indexOf('Clai')).toBeLessThan(text.indexOf('Frontend Architect'));
      expect(text).not.toContain('Main');
    });

    it('keeps a failed stop as a plain row that shows its error', () => {
      const { messages, toolCalls } = actionCalls('workspace_stopTask', null);
      toolCalls[0]!.status = 'failed';
      toolCalls[0]!.error = 'already_terminal: task task-9 already ended as completed; nothing to stop.';
      toolCalls[0]!.hasFullResult = false;
      render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} taskRoster={[]} />);
      expect(screen.queryByText('Requested to stop')).toBeNull();
      const row = screen.getByRole('button', { name: /Stop task/ });
      expect(within(row).getByText('error')).toBeInTheDocument();
      fireEvent.click(row);
      expect(screen.getByText(/already_terminal: task task-9 already ended/)).toBeInTheDocument();
    });

    it('keeps a message to the workspace as a plain row', () => {
      const { messages, toolCalls } = actionCalls('workspace_sendTaskMessage', {
        ok: true,
        task: null,
        queued: false,
        run: null,
      }, 'Heads up: main is frozen.');
      render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} taskRoster={[]} />);
      expect(screen.queryByText('→')).toBeNull();
      const row = screen.getByRole('button', { name: /Message/ });
      expect(within(row).getByText('Heads up: main is frozen.')).toBeInTheDocument();
    });
  });

  describe('requests to other workspaces', () => {
    // A completed request as the chat receives it: only the message of its
    // params, and of its result only the ids.
    const request = (message: string, over: Partial<ToolInvocation> = {}) => {
      const calls = taskCalls([
        { tool: 'mcp__clai__workspace_sendRequest', result: { ok: true, workspaceId: 'ws-2', task: { id: 'task-9' } } },
      ]);
      Object.assign(calls.toolCalls[0]!, { params: { message }, hasFullInput: true, ...over });
      return calls;
    };

    // Workspace names come from the list the layout shares with its pages.
    const renderRequest = (calls: ReturnType<typeof request>, workspaces = [{ id: 'ws-2', title: 'CLAI Reviews' }]) =>
      render(
        <MemoryRouter>
          <Routes>
            <Route element={<Outlet context={{ workspaces }} />}>
              <Route path="/" element={<ChatMessageList workspaceId="ws-1" messages={calls.messages} toolCalls={calls.toolCalls} />} />
            </Route>
          </Routes>
        </MemoryRouter>
      );

    it('draws a sent request as a card that names the workspace and opens nothing', () => {
      renderRequest(request('Review PR #231.'));
      expect(screen.getByText('Message to')).toBeInTheDocument();
      expect(screen.getByText('CLAI Reviews')).toBeInTheDocument();
      expect(screen.getByText('Review PR #231.')).toBeInTheDocument();
      expect(screen.queryByRole('button')).toBeNull();
    });

    it('fetches the rest of a clipped request on demand', async () => {
      fullInputs.set('tk-0', { workspaceId: 'ws-2', message: 'Review PR #231 and its tests.' });
      renderRequest(request('Review PR…'));
      fireEvent.click(screen.getByRole('button', { name: 'Show full message' }));
      expect(await screen.findByText('Review PR #231 and its tests.')).toBeInTheDocument();
    });

    it.each([
      ['refused', { status: 'failed' as const, result: null, error: 'CLAI Reviews is not accepting work.' }],
      ['running', { status: 'running' as const, result: null }],
    ])('keeps a %s request as a plain row', (_, over) => {
      renderRequest(request('Review PR #231.', over));
      expect(screen.queryByText('Message to')).toBeNull();
      expect(screen.getByRole('button', { name: /Message/ })).toHaveTextContent('Review PR #231.');
    });

    it('keeps a request to a deleted workspace as a plain row', () => {
      renderRequest(request('Review PR #231.'), []);
      expect(screen.queryByText('Message to')).toBeNull();
      expect(screen.getByRole('button', { name: /Message/ })).toHaveTextContent('Review PR #231.');
    });
  });

  it('renders a collapsed thinking block', () => {
    const messages: AssistantMessage[] = [
      msg({
        id: 'm1',
        role: 'assistant',
        content: [
          { type: 'thinking', text: 'let me reason about this' },
          { type: 'text', text: 'the answer is 42' },
        ],
      }),
    ];
    render(<ChatMessageList workspaceId="ws-1" messages={messages} />);
    expect(screen.getByText('Thinking')).toBeInTheDocument();
    expect(screen.getByText('the answer is 42')).toBeInTheDocument();
  });

  // One agent step as persisted: an assistant message (optional prose parts,
  // then a tool_use) followed by the tool message carrying its result.
  const toolStep = (n: number, ...prose: AssistantMessage['content']): AssistantMessage[] => [
    msg({
      id: `a${n}`,
      role: 'assistant',
      content: [
        ...prose,
        { type: 'tool_use', tool_call_id: `c${n}`, tool_name: 'bash_exec', arguments: { command: 'ls' } },
      ],
    }),
    msg({ id: `t${n}`, role: 'tool', content: [{ type: 'tool_result', tool_call_id: `c${n}`, payload: 'ok' }] }),
  ];
  const listSlots = () => Array.from(screen.getByTestId('virtual-list').children);

  it('shows the thinking of consecutive thinking+tool_use turns', () => {
    const messages = [1, 2, 3].flatMap((n) => toolStep(n, { type: 'thinking', text: `reasoning ${n}` }));
    render(<ChatMessageList workspaceId="ws-1" messages={messages} />);
    expect(screen.getAllByText('Thinking')).toHaveLength(3);
  });

  it.each([
    ['signature-only thinking', { type: 'thinking', text: '', signature: 'sig' }],
    ['whitespace-only text', { type: 'text', text: ' \n' }],
  ] as const)('merges tool turns whose only prose is %s into one group', (_, prose) => {
    const messages = [1, 2, 3].flatMap((n) => toolStep(n, prose));
    render(<ChatMessageList workspaceId="ws-1" messages={messages} />);
    expect(listSlots()).toHaveLength(1);
  });

  it('merges tool-only turns across a compaction summary (role system)', () => {
    const summary = msg({
      id: 'sys',
      role: 'system',
      content: [{ type: 'text', text: 'Conversation summary generated by CLAI compaction.' }],
      providerMetadata: { source: 'clai-compaction' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={[...toolStep(1), summary, ...toolStep(2)]} />);
    expect(listSlots()).toHaveLength(1);
  });

  it('hides scheduled-run boundary marker messages', () => {
    const messages: AssistantMessage[] = [
      msg({
        id: 'm1',
        role: 'user',
        content: [{ type: 'text', text: '--- New scheduled run at 12:00' }],
      }),
      msg({ id: 'm2', role: 'assistant', content: [{ type: 'text', text: 'visible reply' }] }),
    ];
    render(<ChatMessageList workspaceId="ws-1" messages={messages} />);
    expect(screen.queryByText(/New scheduled run/)).toBeNull();
    expect(screen.getByText('visible reply')).toBeInTheDocument();
  });

  const toolGroup = (
    count: number
  ): { messages: AssistantMessage[]; toolCalls: ToolInvocation[] } => {
    const content: AssistantMessage['content'] = Array.from({ length: count }, (_, i) => ({
      type: 'tool_use' as const,
      tool_call_id: `tc-${i}`,
      tool_name: `tool_${i}`,
      arguments: {},
    }));
    const messages: AssistantMessage[] = [msg({ id: 'm1', role: 'assistant', content })];
    const toolCalls: ToolInvocation[] = content.map((part) => ({
      id: (part as { tool_call_id: string }).tool_call_id,
      runId: 'r-1',
      sessionId: 'sess-1',
      toolName: 'x',
      params: {},
      status: 'completed',
      result: 'ok',
      hasFullResult: true,
      hasFullInput: false,
      error: null,
      startedAt: 0n,
      completedAt: 1n,
    }));
    return { messages, toolCalls };
  };

  it('renders each tool as its own one-line row when under the cap', () => {
    const { messages, toolCalls } = toolGroup(2);
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    expect(screen.getByText('tool_0')).toBeInTheDocument();
    expect(screen.getByText('tool_1')).toBeInTheDocument();
    expect(screen.queryByText(/earlier/)).toBeNull();
  });

  it('caps a large tool group at 2 rows behind a "show earlier" toggle', () => {
    const { messages, toolCalls } = toolGroup(6);
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    // 6 - 2 = 4 hidden behind the toggle; only the last 2 render.
    expect(screen.getByText('Show 4 earlier calls')).toBeInTheDocument();
    expect(screen.queryByText('tool_3')).toBeNull();
    expect(screen.getByText('tool_4')).toBeInTheDocument();
    expect(screen.getByText('tool_5')).toBeInTheDocument();
  });

  it('collapses a 3-call run to its last 2, keeping the running call and the toggle state', () => {
    const { messages, toolCalls } = toolGroup(3);
    toolCalls[2] = { ...toolCalls[2]!, status: 'running', result: null, completedAt: null };
    const { rerender } = render(
      <ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />
    );
    expect(screen.getByText('Show 1 earlier call')).toBeInTheDocument();
    expect(screen.queryByText('tool_0')).toBeNull();
    expect(screen.getByText('tool_1')).toBeInTheDocument();
    expect(screen.getByText('running…')).toBeInTheDocument();

    fireEvent.click(screen.getByText('Show 1 earlier call'));
    expect(screen.getByText('tool_0')).toBeInTheDocument();

    // A new call arriving keeps the run expanded.
    const more = toolGroup(4);
    rerender(<ChatMessageList workspaceId="ws-1" messages={more.messages} toolCalls={more.toolCalls} />);
    expect(screen.getByText('Hide earlier calls')).toBeInTheDocument();
    expect(screen.getByText('tool_0')).toBeInTheDocument();
    expect(screen.getByText('tool_3')).toBeInTheDocument();
  });

  it('collapses a chart row with the plain rows around it', () => {
    const { messages, toolCalls } = toolGroup(6);
    (messages[0]?.content[0] as { tool_name: string }).tool_name = 'create_vega_chart';
    const first = toolCalls[0];
    if (!first) throw new Error('expected a tool call');
    toolCalls[0] = {
      ...first,
      toolName: 'create_vega_chart',
      params: { title: 'Q3 Revenue', spec: {} },
      result: { ok: true, path: 'charts/q3-revenue.vl.json' },
    };
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    expect(screen.getByText('Show 4 earlier calls')).toBeInTheDocument();
    expect(screen.queryByText('Q3 Revenue')).toBeNull();
    fireEvent.click(screen.getByText('Show 4 earlier calls'));
    expect(screen.getByRole('button', { name: /Q3 Revenue/ })).toHaveAttribute('aria-expanded', 'false');
  });

  const singleCall = (
    over: Partial<ToolInvocation> & Pick<ToolInvocation, 'toolName' | 'params'>
  ): { messages: AssistantMessage[]; toolCalls: ToolInvocation[] } => ({
    messages: [
      msg({
        id: 'm1',
        role: 'assistant',
        content: [
          { type: 'tool_use', tool_call_id: 'tc-1', tool_name: over.toolName, arguments: {} },
        ],
      }),
    ],
    toolCalls: [
      {
        id: 'tc-1',
        runId: 'r-1',
        sessionId: 'sess-1',
        status: 'completed',
        result: null,
        hasFullResult: true,
        hasFullInput: false,
        error: null,
        startedAt: 0n,
        completedAt: 1n,
        ...over,
      },
    ],
  });

  it('shows a bash row summary (verb, command, exit code) without fetching the output', () => {
    const { messages, toolCalls } = singleCall({
      toolName: 'bash_exec',
      params: { command: 'npm run build' },
      resultSummary: { text: 'exit 0', tone: 'neutral' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    expect(screen.getByText('Bash')).toBeInTheDocument();
    expect(screen.getByText('npm run build')).toBeInTheDocument();
    expect(screen.getByText('exit 0')).toBeInTheDocument();
    expect(getToolCallResult).not.toHaveBeenCalled();
  });

  it('fetches the full bash output on expand and reads its MCP envelope', async () => {
    // Claude Code reaches our built-ins through the local MCP server, so the
    // result is stored as the wire envelope rather than the tool's own JSON.
    fullResults.set('tc-1', [
      { type: 'text', text: JSON.stringify({ exitCode: 0, stdout: 'Build complete', stderr: '' }) },
    ]);
    const { messages, toolCalls } = singleCall({
      toolName: 'bash_exec',
      params: { command: 'ls' },
      resultSummary: { text: 'exit 0', tone: 'neutral' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);

    fireEvent.click(screen.getByText('Bash'));
    expect(screen.getByRole('status')).toHaveTextContent('Loading output…');
    // The terminal block shows the command's output, not the raw envelope.
    expect(await screen.findByText('Build complete')).toBeInTheDocument();
    expect(getToolCallResult).toHaveBeenCalledWith('ws-1', 'sess-1', 'tc-1');
  });

  it('shows file content from an MCP-enveloped fs_read result', async () => {
    fullResults.set('tc-1', [
      { type: 'text', text: JSON.stringify({ path: '/main.rs', content: 'fn main() {}' }) },
    ]);
    const { messages, toolCalls } = singleCall({
      toolName: 'fs_read',
      params: { path: '/main.rs' },
      resultSummary: { text: '1 line', tone: 'neutral' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    expect(screen.getByText('1 line')).toBeInTheDocument();

    fireEvent.click(screen.getByText('Read'));
    // Fenced with the language guessed from the path, not dumped as JSON.
    await waitFor(() =>
      expect(screen.getAllByTestId('markdown').map((el) => el.textContent ?? '')).toContain(
        '```rust\nfn main() {}\n```'
      )
    );
  });

  it('pretty-prints an MCP-enveloped JSON result instead of one escaped line', async () => {
    fullResults.set('tc-1', [{ type: 'text', text: '{"matches":[{"path":"/a.rs"}]}' }]);
    const { messages, toolCalls } = singleCall({
      toolName: 'fs_glob',
      params: { pattern: '**/*.rs' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    fireEvent.click(screen.getByText('Glob'));
    await waitFor(() =>
      expect(
        screen
          .getAllByTestId('markdown')
          .some((el) => (el.textContent ?? '').includes('```json\n{\n  "matches"'))
      ).toBe(true)
    );
  });

  it("fetches the call's result using the call's own sessionId", async () => {
    fullResults.set('tc-1', { exitCode: 0, stdout: 'from the other session', stderr: '' });
    const { messages, toolCalls } = singleCall({
      toolName: 'bash_exec',
      params: { command: 'ls' },
      sessionId: 'sess-other',
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    fireEvent.click(screen.getByText('Bash'));
    expect(await screen.findByText('from the other session')).toBeInTheDocument();
    expect(getToolCallResult).toHaveBeenCalledWith('ws-1', 'sess-other', 'tc-1');
  });

  it('offers Retry when the output fails to load, and recovers', async () => {
    getToolCallResult.mockRejectedValueOnce(new Error('database is locked'));
    fullResults.set('tc-1', { exitCode: 0, stdout: 'second try', stderr: '' });
    const { messages, toolCalls } = singleCall({
      toolName: 'bash_exec',
      params: { command: 'ls' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    fireEvent.click(screen.getByText('Bash'));
    expect(await screen.findByRole('alert')).toHaveTextContent("Couldn't load output");

    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(await screen.findByText('second try')).toBeInTheDocument();
    expect(getToolCallResult).toHaveBeenCalledTimes(2);
  });

  it('says the output is gone, without Retry, when the call no longer exists', async () => {
    getToolCallResult.mockRejectedValueOnce('Tool call not found in session: tc-1');
    const { messages, toolCalls } = singleCall({
      toolName: 'bash_exec',
      params: { command: 'ls' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    fireEvent.click(screen.getByText('Bash'));
    expect(await screen.findByRole('alert')).toHaveTextContent('Output no longer available');
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
  });

  it('fetches once the running call it is expanded on completes', async () => {
    fullResults.set('tc-1', { exitCode: 0, stdout: 'finished', stderr: '' });
    const running = singleCall({
      toolName: 'bash_exec',
      params: { command: 'make' },
      status: 'running',
      hasFullResult: false,
      completedAt: null,
    });
    const { rerender } = render(
      <ChatMessageList workspaceId="ws-1" messages={running.messages} toolCalls={running.toolCalls} />
    );
    fireEvent.click(screen.getByText('Bash'));
    expect(screen.getByText('Executing…')).toBeInTheDocument();
    expect(getToolCallResult).not.toHaveBeenCalled();

    const done = singleCall({
      toolName: 'bash_exec',
      params: { command: 'make' },
      resultSummary: { text: 'exit 0', tone: 'neutral' },
    });
    rerender(<ChatMessageList workspaceId="ws-1" messages={running.messages} toolCalls={done.toolCalls} />);
    expect(await screen.findByText('finished')).toBeInTheDocument();
    expect(getToolCallResult).toHaveBeenCalledTimes(1);
  });

  it('reuses a fetched result when the row is expanded again', async () => {
    fullResults.set('tc-1', { exitCode: 0, stdout: 'cached', stderr: '' });
    const { messages, toolCalls } = singleCall({
      toolName: 'bash_exec',
      params: { command: 'ls' },
    });
    render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
    fireEvent.click(screen.getByText('Bash'));
    expect(await screen.findByText('cached')).toBeInTheDocument();
    fireEvent.click(screen.getByText('Bash'));
    fireEvent.click(screen.getByText('Bash'));
    expect(screen.getByText('cached')).toBeInTheDocument();
    expect(getToolCallResult).toHaveBeenCalledTimes(1);
  });

  describe('projected input', () => {
    const LARGE = 'large payload line\n'.repeat(2_000);
    const writeCall = (over: Partial<ToolInvocation> = {}) =>
      singleCall({
        toolName: 'fs_write',
        params: { path: 'report.md' },
        hasFullInput: true,
        hasFullResult: true,
        resultSummary: { text: 'written', tone: 'neutral' },
        ...over,
      });
    const markdownText = () => screen.queryAllByTestId('markdown').map((el) => el.textContent ?? '');

    it('keeps a large input out of the page until the Input tab asks for it', async () => {
      fullInputs.set('tc-1', { path: 'report.md', content: LARGE });
      fullResults.set('tc-1', { path: 'report.md', bytesWritten: LARGE.length });
      const { messages, toolCalls } = writeCall();
      render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);

      expect(screen.getByText('report.md')).toBeInTheDocument();
      expect(document.body.textContent).not.toContain('large payload line');
      expect(getToolCallInput).not.toHaveBeenCalled();

      fireEvent.click(screen.getByText('Write'));
      fireEvent.click(screen.getByRole('button', { name: 'Input' }));
      expect(screen.getByRole('status')).toHaveTextContent('Loading input…');
      await waitFor(() =>
        expect(markdownText().some((text) => text.includes('"content": "large payload line'))).toBe(
          true
        )
      );
      expect(getToolCallInput).toHaveBeenCalledTimes(1);
      expect(getToolCallInput).toHaveBeenCalledWith('ws-1', 'sess-1', 'tc-1');
    });

    it('draws the written content in the Output tab from the full input', async () => {
      fullInputs.set('tc-1', { path: 'main.rs', content: 'fn main() {}' });
      fullResults.set('tc-1', { path: 'main.rs', bytesWritten: 12 });
      const { messages, toolCalls } = writeCall({ params: { path: 'main.rs' } });
      render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
      fireEvent.click(screen.getByText('Write'));
      await waitFor(() => expect(markdownText()).toContain('```rust\nfn main() {}\n```'));

      // The Input tab reuses the input the Output tab already fetched.
      fireEvent.click(screen.getByRole('button', { name: 'Input' }));
      expect(markdownText().some((text) => text.includes('"content": "fn main() {}"'))).toBe(true);
      expect(getToolCallInput).toHaveBeenCalledTimes(1);
    });

    it('shows a complete input as sent, without fetching', () => {
      const { messages, toolCalls } = singleCall({
        toolName: 'fs_glob',
        params: { pattern: '**/*.rs' },
        hasFullInput: false,
      });
      render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
      fireEvent.click(screen.getByText('Glob'));
      fireEvent.click(screen.getByRole('button', { name: 'Input' }));
      expect(markdownText()).toContain('```json\n{\n  "pattern": "**/*.rs"\n}\n```');
      expect(getToolCallInput).not.toHaveBeenCalled();
    });

    it('offers an Input tab even when the projection kept no field', async () => {
      fullInputs.set('tc-1', { items: [1, 2, 3] });
      const { messages, toolCalls } = singleCall({
        toolName: 'custom_tool',
        params: {},
        hasFullInput: true,
      });
      render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
      fireEvent.click(screen.getByText('custom_tool'));
      fireEvent.click(screen.getByRole('button', { name: 'Input' }));
      await waitFor(() =>
        expect(markdownText().some((text) => text.includes('"items": ['))).toBe(true)
      );
    });

    it("fetches the input using the call's own sessionId and retries a failure", async () => {
      getToolCallInput.mockRejectedValueOnce(new Error('database is locked'));
      fullInputs.set('tc-1', { path: 'report.md', content: 'from the other session' });
      const { messages, toolCalls } = writeCall({ sessionId: 'sess-other' });
      render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
      fireEvent.click(screen.getByText('Write'));
      fireEvent.click(screen.getByRole('button', { name: 'Input' }));
      expect(await screen.findByRole('alert')).toHaveTextContent("Couldn't load input");

      fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
      await waitFor(() =>
        expect(markdownText().some((text) => text.includes('from the other session'))).toBe(true)
      );
      expect(getToolCallInput).toHaveBeenCalledTimes(2);
      expect(getToolCallInput).toHaveBeenLastCalledWith('ws-1', 'sess-other', 'tc-1');
    });

    it('waits for completion before fetching the input an Output view draws from', async () => {
      const command = `echo ${'x'.repeat(400)}`;
      fullInputs.set('tc-1', { command });
      fullResults.set('tc-1', { exitCode: 0, stdout: 'finished', stderr: '' });
      const projected = { command: `${command.slice(0, 300)}…` };
      const running = singleCall({
        toolName: 'bash_exec',
        params: projected,
        hasFullInput: true,
        status: 'running',
        hasFullResult: false,
        completedAt: null,
      });
      const { rerender } = render(
        <ChatMessageList workspaceId="ws-1" messages={running.messages} toolCalls={running.toolCalls} />
      );
      fireEvent.click(screen.getByText('Bash'));
      expect(screen.getByText('Executing…')).toBeInTheDocument();
      expect(getToolCallInput).not.toHaveBeenCalled();

      const done = singleCall({ toolName: 'bash_exec', params: projected, hasFullInput: true });
      rerender(<ChatMessageList workspaceId="ws-1" messages={running.messages} toolCalls={done.toolCalls} />);
      expect(await screen.findByText('finished')).toBeInTheDocument();
      expect(screen.getByText(`$ ${command}`)).toBeInTheDocument();
      expect(getToolCallInput).toHaveBeenCalledTimes(1);
      expect(getToolCallResult).toHaveBeenCalledTimes(1);
    });
  });

  it('hides the empty assistant placeholder until content or streaming text arrives', () => {
    // Each turn is seeded with an empty Text placeholder before anything
    // streams. Rendering it would create a zero-height virtual item whose
    // 0px measurement the virtualizer can't cache, leaving a phantom
    // estimate-sized gap above the running footer.
    const messages: AssistantMessage[] = [
      msg({ id: 'm1', role: 'user', content: [{ type: 'text', text: 'do the thing' }] }),
      msg({ id: 'm2', role: 'assistant', content: [{ type: 'text', text: '' }] }),
    ];
    const { rerender } = render(
      <ChatMessageList workspaceId="ws-1" messages={messages} isStreaming runningIdentity={RUNNING_IDENTITY} />
    );
    expect(screen.getByTestId('virtual-list').children).toHaveLength(2); // user item + footer
    expect(screen.queryByText('Clai')).toBeNull();

    // First streamed delta for the placeholder makes it visible.
    rerender(
      <ChatMessageList workspaceId="ws-1"
        messages={messages}
        isStreaming
        runningIdentity={RUNNING_IDENTITY}
        streamingText={{ m2: 'on it' }}
      />
    );
    expect(screen.getByText('on it')).toBeInTheDocument();
    expect(screen.getByText('Clai')).toBeInTheDocument();
  });

  it('renders an image-only user message as a thumbnail from the store', async () => {
    const messages: AssistantMessage[] = [
      msg({
        id: 'm1',
        role: 'user',
        content: [
          {
            type: 'image',
            id: 'img-1',
            path: '.clai/images/abc.png',
            media_type: 'image/png',
            filename: 'shot.png',
          },
        ],
      }),
    ];
    render(<ChatMessageList messages={messages} workspaceId="ws-1" />);
    // Image-only message is not hidden, and the thumbnail loads from the store.
    const img = await screen.findByAltText('shot.png');
    expect(img).toHaveAttribute('src', 'data:image/png;base64,QUJD');
  });

  describe('view_image', () => {
    const viewCall = (over: Partial<ToolInvocation>, picture: AssistantMessage['content']) => {
      const { messages, toolCalls } = singleCall({
        toolName: 'mcp__clai__view_image',
        params: { path: 'reports/shot.png' },
        ...over,
      });
      const result = { type: 'tool_result' as const, tool_call_id: 'tc-1', payload: null };
      const answer = msg({ id: 't1', role: 'tool', content: [result, ...picture] });
      return { messages: [...messages, answer], toolCalls };
    };
    const picture: AssistantMessage['content'] = [
      {
        type: 'image',
        id: 'img-1',
        path: '.clai/images/abc.png',
        media_type: 'image/png',
        filename: 'reports/shot.png',
      },
    ];

    it('shows the picture under its own tool line, and enlarges it on click', async () => {
      const { messages, toolCalls } = viewCall({}, picture);
      const [call] = messages;
      const other = { type: 'tool_use' as const, tool_call_id: 'tc-2', tool_name: 'bash_exec', arguments: {} };
      const withOther = [{ ...call!, content: [...call!.content, other] }, ...messages.slice(1)];
      const calls = [...toolCalls, { ...toolCalls[0]!, id: 'tc-2', toolName: 'bash_exec', params: { command: 'ls' } }];
      render(<ChatMessageList workspaceId="ws-1" messages={withOther} toolCalls={calls} />);

      const thumbnail = await screen.findByRole('img', { name: 'reports/shot.png' });
      const line = screen.getByRole('button', { name: /View image\s*reports\/shot\.png/ });
      expect(line.parentElement).toContainElement(thumbnail);
      expect(line).toHaveAttribute('aria-expanded', 'false');

      fireEvent.click(thumbnail);
      expect(await screen.findByRole('dialog')).toBeInTheDocument();
    });

    it('shows only the tool line, with its error, for a refused call', () => {
      const { messages, toolCalls } = viewCall(
        { status: 'failed', error: 'outside your grants', hasFullResult: false },
        []
      );
      const { container } = render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
      expect(container.querySelector('[class*="imageAttachment"]')).toBeNull();

      fireEvent.click(screen.getByRole('button', { name: /View image.*error/ }));
      expect(screen.getByText('outside your grants')).toBeInTheDocument();
    });

    it('shows only the tool line when the result has no picture', () => {
      const { messages, toolCalls } = viewCall({}, []);
      const { container } = render(<ChatMessageList workspaceId="ws-1" messages={messages} toolCalls={toolCalls} />);
      expect(screen.getByText('View image')).toBeInTheDocument();
      expect(container.querySelector('[class*="imageAttachment"]')).toBeNull();
    });
  });

  it('provides the workspace (root-relative) to markdown so chart links resolve', () => {
    const messages: AssistantMessage[] = [
      msg({ id: 'u1', role: 'user', content: [{ type: 'text', text: 'See ![Q3](charts/q3.vl.json)' }] }),
    ];
    render(<ChatMessageList messages={messages} workspaceId="ws-1" />);
    const markdown = screen.getByTestId('markdown');
    expect(markdown.dataset.workspace).toBe('ws-1');
    expect(markdown.dataset.base).toBe('');
  });

  it('opens a zoom lightbox when a transcript image is clicked, and closes on Escape', async () => {
    const messages: AssistantMessage[] = [
      msg({
        id: 'm1',
        role: 'user',
        content: [
          {
            type: 'image',
            id: 'img-1',
            path: '.clai/images/abc.png',
            media_type: 'image/png',
            filename: 'shot.png',
          },
        ],
      }),
    ];
    render(<ChatMessageList messages={messages} workspaceId="ws-1" />);
    const thumb = await screen.findByAltText('shot.png');
    expect(screen.queryByRole('dialog')).toBeNull();

    fireEvent.click(thumb);
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toBeInTheDocument();

    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it("shows the running agent's face and an elapsed timer in the running footer", () => {
    const messages: AssistantMessage[] = [
      msg({ id: 'm1', role: 'assistant', content: [{ type: 'text', text: 'working…' }] }),
    ];
    render(
      <ChatMessageList workspaceId="ws-1"
        messages={messages}
        isStreaming
        runStartedAt={Date.now() - 8000}
        runningIdentity={RUNNING_IDENTITY}
      />
    );
    // The face of whoever is running, wearing its running expression…
    const face = screen.getByRole('img', { name: 'Working' });
    expect(face.dataset.activity).toBe('running');
    // …but without the status ring, because that ring spins and this footer
    // is on screen for the whole of every run (see AssistantChat.module.css).
    expect(face.className).not.toMatch(/ring/);
    expect(face.querySelector('svg')).not.toBeNull();
    // An m:ss timer (~0:08), and no token count.
    expect(screen.getByText(/^0:0\d$/)).toBeInTheDocument();
    expect(screen.queryByText(/tokens/)).toBeNull();
  });

  it('hangs a passed status beside the running timer, only while the run streams', () => {
    const messages: AssistantMessage[] = [msg({ id: 'm1', role: 'user', content: [{ type: 'text', text: 'hi' }] })];
    const status = <span data-testid="compaction" />;
    const list = (isStreaming: boolean) => (
      <ChatMessageList workspaceId="ws-1"
        messages={messages}
        isStreaming={isStreaming}
        runStartedAt={Date.now() - 8000}
        runningIdentity={RUNNING_IDENTITY}
        runningStatus={status}
      />
    );
    const { rerender } = render(list(true));
    // Same container as the timer: the status positions its bar against it.
    expect(screen.getByTestId('compaction').parentElement).toBe(screen.getByText(/^0:0\d$/).parentElement);

    rerender(list(false));
    expect(screen.queryByTestId('compaction')).toBeNull();
  });

  it('names a pending provider retry in the running footer, then the attempt once the wait is over', () => {
    vi.useFakeTimers({ now: 1_000_000 });
    try {
      const messages: AssistantMessage[] = [msg({ id: 'm1', role: 'user', content: [{ type: 'text', text: 'hi' }] })];
      const list = (runRetry: RunRetry | null) => (
        <ChatMessageList workspaceId="ws-1"
          messages={messages}
          isStreaming
          runningIdentity={RUNNING_IDENTITY}
          runRetry={runRetry}
        />
      );
      const { rerender } = render(list(null));
      // The live region is there, empty, before the retry, so its text is announced.
      const status = screen.getByRole('status');
      expect(status).toHaveTextContent(/^$/);

      rerender(list({ runId: 'run-1', attempt: 2, maxAttempts: 3, delayMs: 8000, retryAt: 1_008_000 }));
      expect(screen.getByRole('status')).toBe(status);
      expect(status).toHaveTextContent('Provider temporarily unavailable — retrying in 8 s (attempt 2 of 3)');

      act(() => vi.advanceTimersByTime(7000));
      expect(status).toHaveTextContent('retrying in 8 s');
      act(() => vi.advanceTimersByTime(1000));
      expect(status).toHaveTextContent(/^Retrying \(attempt 2 of 3\)…$/);
    } finally {
      vi.useRealTimers();
    }
  });

  it('renders no running footer while streaming when no identity is given', () => {
    // How task transcripts render: the card and the panel header already say
    // who is running, so the log carries no third marker. The store also only
    // knows `isStreaming` for runs it saw start live, so a footer here was
    // present or absent depending on when the panel was opened.
    const messages: AssistantMessage[] = [
      msg({ id: 'm1', role: 'assistant', content: [{ type: 'text', text: 'working…' }] }),
    ];
    render(<ChatMessageList workspaceId="ws-1" messages={messages} isStreaming runStartedAt={Date.now() - 8000} />);
    // The transcript still renders — only the footer is gone.
    expect(screen.getByText('working…')).toBeInTheDocument();
    expect(screen.queryByRole('img', { name: 'Working' })).toBeNull();
    expect(screen.queryByText(/^0:0\d$/)).toBeNull();
    expect(screen.getByTestId('virtual-list').children).toHaveLength(1);
  });

  describe('session owner', () => {
    const roster = (over: Partial<WorkspaceAgentResponse> = {}): WorkspaceAgentResponse[] => [
      {
        id: 'wa-main',
        workspaceId: 'ws-1',
        agentDefinitionId: 'def-main',
        displayName: 'Manager',
        enabled: true,
        isDefault: true,
        agentName: null,
        agentDescription: null,
        providerConnectionIds: [],
        skillIds: [],
        selectedMcpServerIds: [],
        execution: {},
        avatar: null,
        createdAt: 1n,
        updatedAt: 1n,
        ...over,
      },
    ];
    const owner: AgentRefSnapshot = {
      workspaceAgentId: 'wa-main',
      agentDefinitionId: 'def-main',
      displayName: 'Manager',
      isDefault: true,
    };
    const reply = [
      msg({ id: 'm1', role: 'assistant', content: [{ type: 'text', text: 'on it' }] }),
    ];

    it('assistant header shows owner avatar and name instead of Clai', () => {
      const { container } = render(
        <ChatMessageList workspaceId="ws-1" messages={reply} taskRoster={roster()} owner={owner} />
      );
      expect(screen.getByText('Main')).toBeInTheDocument();
      expect(screen.queryByText('Clai')).toBeNull();
      const face = container.querySelector('[data-activity]') as HTMLElement;
      // Decorative: the name is printed right next to it.
      expect(face.getAttribute('aria-hidden')).toBe('true');
      expect(face.dataset.activity).toBe('none');
    });

    it('disabled owner renders dimmed face and suffix', () => {
      const { container } = render(
        <ChatMessageList
          workspaceId="ws-1"
          messages={reply}
          taskRoster={roster({ isDefault: false, displayName: 'Reviewer', enabled: false })}
          owner={{ ...owner, isDefault: false, displayName: 'Reviewer' }}
        />
      );
      expect(screen.getByText('Reviewer')).toBeInTheDocument();
      expect(screen.getByText('(disabled)')).toBeInTheDocument();
      const face = container.querySelector('[data-activity]') as HTMLElement;
      expect(face.dataset.activity).toBe('disabled');
    });

    it('MessageBlock split keeps queued chip edit/delete for user messages', async () => {
      const onDelete = vi.fn();
      const onEdit = vi.fn();
      render(
        <ChatMessageList
          workspaceId="ws-1"
          messages={[
            msg({ id: 'u1', role: 'user', content: [{ type: 'text', text: 'also the changelog' }] }),
            ...reply,
          ]}
          taskRoster={roster()}
          owner={owner}
          queuedMessageIds={['u1', 'm1']}
          onDeleteQueuedMessage={onDelete}
          onEditQueuedMessage={onEdit}
        />
      );
      // Only the user's message carries the chip and its controls.
      expect(screen.getAllByText('Queued')).toHaveLength(1);
      fireEvent.click(screen.getByRole('button', { name: 'Remove queued message' }));
      expect(onDelete).toHaveBeenCalledWith('u1');
      fireEvent.click(screen.getByRole('button', { name: 'Edit queued message' }));
      const editor = screen.getByRole('textbox');
      fireEvent.change(editor, { target: { value: 'and the README' } });
      fireEvent.click(within(editor.parentElement as HTMLElement).getByRole('button', { name: 'Save' }));
      await waitFor(() => expect(onEdit).toHaveBeenCalledWith('u1', 'and the README'));
    });
  });

  describe('participants', () => {
    const agentRow = (over: Partial<WorkspaceAgentResponse>): WorkspaceAgentResponse => ({
      id: 'wa-x',
      workspaceId: 'ws-1',
      agentDefinitionId: 'def-x',
      displayName: 'X',
      enabled: true,
      isDefault: false,
      agentName: null,
      agentDescription: null,
      providerConnectionIds: [],
      skillIds: [],
      selectedMcpServerIds: [],
      execution: {},
      avatar: null,
      createdAt: 1n,
      updatedAt: 1n,
      ...over,
    });
    const roster = [
      agentRow({ id: 'wa-main', displayName: 'Manager', isDefault: true }),
      agentRow({ id: 'wa-rev', agentDefinitionId: 'def-rev', displayName: 'Reviewer' }),
    ];
    const owner: AgentRefSnapshot = {
      workspaceAgentId: 'wa-main',
      displayName: 'Manager',
      isDefault: true,
    };
    const reviewer: AgentRefSnapshot = {
      workspaceAgentId: 'wa-rev',
      agentDefinitionId: 'def-rev',
      displayName: 'Reviewer',
      isDefault: false,
    };
    const fromAgent = (id: string, text: string, agent = reviewer) =>
      msg({ id, role: 'user', content: [{ type: 'text', text }], origin: { kind: 'agent', agent } });
    const fromTask = (id: string, text: string) =>
      msg({
        id,
        role: 'user',
        content: [{ type: 'text', text }],
        origin: {
          kind: 'task',
          taskId: 'task-1',
          agent: reviewer,
          title: 'Review PR #231',
          cycleNo: 1n,
          status: 'completed',
        },
      });
    const list = (messages: AssistantMessage[], extra: Record<string, unknown> = {}) =>
      render(
        <ChatMessageList
          workspaceId="ws-1"
          messages={messages}
          taskRoster={roster}
          owner={owner}
          {...extra}
        />
      );

    it('legacy message without origin renders as You', () => {
      const legacy = msg({ id: 'u1', role: 'user', content: [{ type: 'text', text: 'old' }] });
      delete (legacy as Partial<AssistantMessage>).origin;
      const { container } = list([legacy]);
      expect(screen.getByText('You')).toBeInTheDocument();
      expect(container.querySelector('[class*="userMessage"]')).not.toBeNull();
    });

    it('task origin renders result card, never user style', () => {
      const { container } = list([fromTask('t1', '**Verdict:** `production_quality`')]);
      const card = screen.getByRole('article', { name: 'Result from Reviewer: Review PR #231, Completed' });
      // The result text is written for the agent; the task's log has it.
      expect(within(card).queryByText(/Verdict/)).toBeNull();
      expect(within(card).queryByRole('button', { name: /full result/ })).toBeNull();
      expect(within(card).getByText('Completed')).toBeInTheDocument();
      expect(screen.queryByText('You')).toBeNull();
      expect(within(card).queryByRole('button')).toBeNull();
      expect(container.querySelector('[class*="userMessage"]')).toBeNull();
    });

    it('opens the task when its result card is clicked', () => {
      const onOpenTask = vi.fn();
      list([fromTask('t1', 'done')], { onOpenTask });
      expect(screen.queryByRole('article')).toBeNull();
      fireEvent.click(screen.getByRole('button', { name: 'Result from Reviewer: Review PR #231, Completed' }));
      expect(onOpenTask).toHaveBeenCalledWith('task-1');
    });

    it('agent origin renders sender avatar and name', () => {
      const { container } = list([fromAgent('a1', 'skip generated files')]);
      expect(screen.getByText('Reviewer')).toBeInTheDocument();
      expect(screen.getByText('skip generated files')).toBeInTheDocument();
      expect(container.querySelector('[data-activity]')).not.toBeNull();
      expect(container.querySelector('[class*="userMessage"]')).toBeNull();
    });

    it('unknown origin kind renders System block', () => {
      const odd = msg({
        id: 'x1',
        role: 'user',
        content: [{ type: 'text', text: 'from the future' }],
        origin: { kind: 'webhook' } as unknown as AssistantMessage['origin'],
      });
      const { container } = list([odd]);
      expect(screen.getByText('System')).toBeInTheDocument();
      expect(screen.queryByText('You')).toBeNull();
      expect(container.querySelector('[class*="userMessage"]')).toBeNull();
    });

    // The list goes to the bottom, even from far up, when this key changes to a new id.
    it.each([
      ['a message the user typed', msg({ id: 'new', role: 'user', content: [{ type: 'text', text: 'hi' }] }), 'new'],
      ['a task result', fromTask('new', 'done'), null],
      ['a message from another agent', fromAgent('new', 'fyi'), null],
    ])('%s as the last message sets the scroll-to-bottom key to its id only if the user wrote it', (_, last, key) => {
      list([msg({ id: 'm1', role: 'assistant', content: [{ type: 'text', text: 'waiting' }] }), last]);
      expect(screen.getByTestId('virtual-list').getAttribute('data-force-scroll-key')).toBe(key);
    });

    it('same sender shows avatar once', () => {
      list([fromAgent('a1', 'first'), fromAgent('a2', 'second')]);
      expect(screen.getAllByText('Reviewer')).toHaveLength(1);
      expect(screen.getByText('second')).toBeInTheDocument();
      // A screen reader still hears who sent the follow-on block.
      expect(screen.getByText('Reviewer:')).toHaveClass('sr-only');
    });

    it('task card breaks grouping', () => {
      list([
        msg({ id: 'm1', role: 'assistant', content: [{ type: 'text', text: 'waiting' }] }),
        fromTask('t1', 'done'),
        msg({ id: 'm2', role: 'assistant', content: [{ type: 'text', text: 'thanks' }] }),
      ]);
      // Both owner turns keep their own header around the card.
      expect(screen.getAllByText('Main')).toHaveLength(2);
    });

    it('removed agent uses snapshot name and face', () => {
      list([fromAgent('a1', 'bye', { ...reviewer, workspaceAgentId: 'wa-gone', displayName: 'Ghost' })]);
      expect(screen.getByText('Ghost')).toBeInTheDocument();
      expect(screen.getByText('(removed)')).toBeInTheDocument();
    });

    it('renamed agent shows current name on old message', () => {
      list([fromAgent('a1', 'old note', { ...reviewer, displayName: 'Old Name' })]);
      expect(screen.getByText('Reviewer')).toBeInTheDocument();
      expect(screen.queryByText('Old Name')).toBeNull();
    });

    it('inbox row has no edit/delete or delivery chip', () => {
      list([fromAgent('a1', 'hello'), fromTask('t1', 'done')], {
        queuedMessageIds: ['a1', 't1'],
        onDeleteQueuedMessage: vi.fn(),
        onEditQueuedMessage: vi.fn(),
      });
      expect(screen.queryByText('Queued')).toBeNull();
      expect(screen.queryByRole('button', { name: 'Remove queued message' })).toBeNull();
      expect(screen.queryByRole('button', { name: 'Edit queued message' })).toBeNull();
    });

    it('names the workspace a request came from, never "System" or the user', () => {
      const { container } = list([
        msg({
          id: 'w1',
          role: 'user',
          content: [{ type: 'text', text: 'Review PR #231.' }],
          origin: { kind: 'workspace', workspaceId: 'ws-2', title: 'CLAI' },
        }),
      ]);
      expect(screen.getByText('CLAI')).toBeInTheDocument();
      expect(screen.getByText('Review PR #231.')).toBeInTheDocument();
      expect(screen.queryByText('System')).toBeNull();
      expect(container.querySelector('[class*="userMessage"]')).toBeNull();
    });

    it("shows another workspace's result as a card with no click", () => {
      const onOpenTask = vi.fn();
      list(
        [
          msg({
            id: 'w1',
            role: 'user',
            content: [{ type: 'text', text: 'Two findings.' }],
            origin: {
              kind: 'workspace_task',
              workspaceId: 'ws-2',
              workspaceTitle: 'CLAI Reviews',
              taskId: 'task-9',
              title: 'Review PR #231',
              cycleNo: 1n,
              status: 'completed',
            },
          }),
        ],
        { onOpenTask }
      );
      const card = screen.getByRole('article', { name: 'Result from CLAI Reviews: Review PR #231, Completed' });
      expect(card).toHaveTextContent('CLAI Reviews · task result');
      expect(card).toHaveTextContent('Completed');
      fireEvent.click(card);
      expect(onOpenTask).not.toHaveBeenCalled();
      expect(within(card).queryByRole('button')).toBeNull();
    });

    describe('task result cards', () => {
      beforeEach(() => {
        useTaskStore.setState({ tasks: {}, seeded: {} });
      });

      it('result card of a blocked cycle reads Blocked', () => {
        const result = (cycleNo: bigint) =>
          msg({
            id: `r${cycleNo}`,
            role: 'user',
            content: [{ type: 'text', text: 'BLOCKED: need repo access' }],
            origin: {
              kind: 'task',
              taskId: 'task-1',
              agent: reviewer,
              title: 'Review PR #231',
              cycleNo,
              status: 'failed',
            },
          });
        useTaskStore
          .getState()
          .upsertTask(liveTask({ status: 'failed', failureReason: 'blocked', cycleNo: 2n }));
        list([result(1n), result(2n)]);
        const [older, latest] = screen.getAllByRole('article');
        // Only the live task's cycle is known to be blocked.
        expect(within(older!).getByText('Failed')).toBeInTheDocument();
        expect(within(latest!).getByText('Blocked')).toBeInTheDocument();
      });

    });
  });
});
