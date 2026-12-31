import React from 'react';
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter, Outlet, Route, Routes, useNavigate } from 'react-router';

import Workspace from './Workspace';
import { WindowUiProvider, useWindowUi } from '../windowUi';
import WorkspaceRail from '../components/Fleet/WorkspaceRail';
import GlobalSettingsHost from '../components/Settings/GlobalSettingsHost';
import TerminalEmulator from '../components/TerminalEmulator/TerminalEmulator';
import styles from './Workspace.module.css';
import terminalStyles from '../components/TerminalEmulator/TerminalEmulator.module.css';
import previewStyles from '../components/WorkspaceFilePreviewPanel.module.css';
import useAssistantStore from '../assistant/sessionStore';
import { useAssistantEvents } from '../assistant/useAssistantEvents';
import { useTaskStore } from '../workspace/taskStore';
import type {
  AssistantMessage,
  AssistantMessagePage,
  AssistantRun,
  AssistantSession,
  WorkspaceDetails,
  WorkspaceAgentResponse,
  WorkspaceDetailsOptions,
  WorkspaceFileEntry,
  WorkspaceListEntry,
  WorkspaceTaskResponse,
} from '../generated/bindings';

// The chat panel mounts the inline approval / path-grant cards, which
// subscribe to Tauri events on mount. Without a window bridge those
// subscriptions reject; stub the boundary so the page can render its
// conversation under jsdom.
// Handlers are kept per event name so a test can emit an `assistant://event`.
type EventHandler = (event: { payload: unknown }) => void;
const eventHandlers = vi.hoisted(() => new Map<string, Set<EventHandler>>());
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (name: string, handler: EventHandler) => {
    const handlers = eventHandlers.get(name) ?? new Set<EventHandler>();
    handlers.add(handler);
    eventHandlers.set(name, handlers);
    return () => handlers.delete(handler);
  }),
}));

vi.mock('@tauri-apps/api/window', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tauri-apps/api/window')>()),
  getCurrentWindow: () => ({
    isVisible: async () => true,
    isMinimized: async () => false,
    onResized: async () => () => {},
  }),
}));

// The composer's shell grid and context bar need a Tauri backend.
vi.mock('../components/TerminalEmulator/WorkspaceTerminal', () => ({ default: () => null }));
vi.mock('../workspace/components/WorkspaceContextBar', () => ({ default: () => null }));

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  getWorkspaceDetails: vi.fn(),
  setWorkspaceTitle: vi.fn(),
  markWorkspaceOpened: vi.fn(async () => {}),
  getOrCreateWorkspaceSession: vi.fn(),
  listWorkspaceDir: vi.fn(async () => []),
  readWorkspaceFile: vi.fn(),
  readWorkspaceFileBase64: vi.fn(),
  runWorkspaceNow: vi.fn(async () => {}),
  setWorkspaceSchedulePaused: vi.fn(async () => {}),
  importWorkspaceFiles: vi.fn(async () => []),
  getWorkspaceTask: vi.fn(async () => null),
  getWorkspaceTasksBefore: vi.fn(async () => []),
  openWorkspaceArtifact: vi.fn(),
  openWorkspacePath: vi.fn(async () => {}),
  deleteWorkspacePath: vi.fn(async () => {}),
}));

// vega-embed does real layout; a chart in the chat only needs to count renders.
const embedVega = vi.hoisted(() => vi.fn(async () => ({ finalize: () => {} })));
vi.mock('vega-embed', async (importOriginal) => ({
  ...(await importOriginal<typeof import('vega-embed')>()),
  default: embedVega,
}));

vi.mock('../api/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../api/client')>()),
  workspaceDeleteAgent: vi.fn(async () => {}),
}));

vi.mock('../assistant/client', () => ({
  getSession: vi.fn(async () => null),
  loadSessionMessagesPage: vi.fn(),
  countSessionMessages: vi.fn(async () => 0),
  listRuns: vi.fn(),
  cancelRun: vi.fn(async () => {}),
  sendMessage: vi.fn(async () => {}),
  deleteQueuedMessage: vi.fn(async () => {}),
  editQueuedMessage: vi.fn(async () => {}),
  listPendingAsks: vi.fn(async () => []),
  compactionPause: vi.fn(async () => null),
}));

const workspaceClient = await import('../workspace/client');
const getWorkspaceDetails = vi.mocked(workspaceClient.getWorkspaceDetails);
const setWorkspaceTitle = vi.mocked(workspaceClient.setWorkspaceTitle);
const getOrCreateWorkspaceSession = vi.mocked(workspaceClient.getOrCreateWorkspaceSession);
const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);
const readWorkspaceFileBase64 = vi.mocked(workspaceClient.readWorkspaceFileBase64);
const runWorkspaceNow = vi.mocked(workspaceClient.runWorkspaceNow);
const setWorkspaceSchedulePaused = vi.mocked(workspaceClient.setWorkspaceSchedulePaused);
const importWorkspaceFiles = vi.mocked(workspaceClient.importWorkspaceFiles);
const openWorkspaceArtifact = vi.mocked(workspaceClient.openWorkspaceArtifact);
const deleteWorkspacePath = vi.mocked(workspaceClient.deleteWorkspacePath);
const listWorkspaceDir = vi.mocked(workspaceClient.listWorkspaceDir);
const workspaceDeleteAgent = vi.mocked((await import('../api/client')).workspaceDeleteAgent);
// Taken through `vi.mocked` on the real module, so the fixtures below are
// checked against the command's actual return types: a page missing
// `toolCalls`/`nextCursor`/`hasMore`/`totalCount` — all four read by
// `loadDetails` — stops compiling instead of feeding `undefined` into the store.
const assistantClient = await import('../assistant/client');
const loadSessionMessagesPage = vi.mocked(assistantClient.loadSessionMessagesPage);
const countSessionMessages = vi.mocked(assistantClient.countSessionMessages);
const listRuns = vi.mocked(assistantClient.listRuns);
const cancelRun = vi.mocked(assistantClient.cancelRun);

const MEMORY: WorkspaceFileEntry = {
  path: '.clai/memory/knowledge.md',
  relativePath: '.clai/memory/knowledge.md',
  name: 'knowledge.md',
  viewer: 'markdown',
  size: 128n,
  updatedAt: 1n,
  preview: null,
};

const sessionFor = (workspaceId: string, updatedAt: bigint): AssistantSession => ({
  id: `sess-${workspaceId}`,
  context: {
    cliSessionId: null,
    cliSessionProvider: null,
    automationId: null,
  },
  createdAt: 0n,
  updatedAt,
});

const userMessage = (sessionId: string, id: string, text: string): AssistantMessage => ({
  id,
  sessionId,
  role: 'user',
  content: [{ type: 'text', text }],
  createdAt: 1n,
  orderKey: 0n,
  providerMetadata: null,
  origin: { kind: 'user' },
});

// An assistant turn whose text has not been persisted yet: the backend
// writes the row when the turn opens and flushes its content at end of run,
// so mid-stream the page carries the message with empty content and the text
// on screen comes from the delta accumulator.
const streamingAssistantMessage = (sessionId: string, id: string): AssistantMessage => ({
  id,
  sessionId,
  role: 'assistant',
  content: [],
  createdAt: 2n,
  orderKey: 0n,
  providerMetadata: null,
  origin: { kind: 'user' },
});

const runFor = (sessionId: string, status: AssistantRun['status']): AssistantRun => ({
  id: 'run-1',
  sessionId,
  status,
  trigger: 'user_message',
  connectionId: 'conn',
  protocolId: 'proto',
  modelId: 'model',
  startedAt: 1n,
  completedAt: null,
  error: null,
});

const messagePage = (messages: AssistantMessage[]): AssistantMessagePage => ({
  messages,
  toolCalls: [],
  nextCursor: null,
  hasMore: false,
  totalCount: messages.length,
});

// Stands in for `workspace_get_details`, honouring its one flag: `details_files`
// short-circuits to no memories and a zero artifact count when the caller did
// not ask for files (src-tauri/src/commands/workspace.rs, `details_files`). So a
// poll that stops asking produces an empty workspace here exactly as it does in
// the app.
const detailsFor = (
  options: WorkspaceDetailsOptions,
  overrides: Partial<WorkspaceDetails> = {}
): WorkspaceDetails => ({
  workspaceId: 'a',
  kind: 'general',
  title: 'Alpha',
  agentId: null,
  assignedAgents: [],
  tasks: [],
  taskTotal: BigInt(overrides.tasks?.length ?? 0),
  defaultWorkspaceAgentId: null,
  rootPath: '/tmp/a',
  providerConnectionIds: [],
  providerConnectionNames: [],
  selectedMcpServerIds: [],
  disabledMcpServerIds: [],
  // A workspace with a conversation is the common case, and the session is
  // what makes `loadDetails` hydrate the store at all: a `null` here skips
  // the whole session half of the loader.
  session: sessionFor('a', 10n),
  runs: [],
  memories: options.includeFiles ? [MEMORY] : [],
  artifactCount: options.includeFiles ? 7n : 0n,
  artifactCountCapped: false,
  artifactLatestModifiedAt: 0n,
  queuedMessageIds: [],
  enabled: true,
  scheduleEnabled: false,
  schedulePaused: false,
  scheduleKind: null,
  scheduleError: null,
  nextRunInSeconds: null,
  ...overrides,
});

const GoToBeta = () => {
  const navigate = useNavigate();
  return (
    <button type="button" onClick={() => navigate('/workspace/b')}>
      go to beta
    </button>
  );
};

const GoToAlpha = () => {
  const navigate = useNavigate();
  return (
    <button type="button" onClick={() => navigate('/workspace/a')}>
      go to alpha
    </button>
  );
};

// The rail's workspace list, as FleetLayout hands it to the page.
const LISTED_WORKSPACES = [
  { id: 'a', title: 'Alpha' },
  { id: 'b', title: 'Beta' },
] as WorkspaceListEntry[];

const FleetOutlet = ({ attentionCounts = { b: 1 }, withRail = false }: { attentionCounts?: Record<string, number>; withRail?: boolean }) => {
  const { railHidden, showRail } = useWindowUi();
  const [attentionRequest, setAttentionRequest] = React.useState(0);
  const showAttention = () => {
    showRail();
    setAttentionRequest((request) => request + 1);
  };
  return <>
    {withRail && !railHidden && <WorkspaceRail
      id="workspace-rail"
      onOpenFleet={() => {}}
      onOpenGlobalSettings={() => {}}
      onOpenWindow={() => {}}
      workspaces={LISTED_WORKSPACES}
      selectedId="a"
      attentionCounts={attentionCounts}
      attentionRequest={attentionRequest}
      activeRuns={{}}
      collapsed={false}
      onToggleCollapsed={() => {}}
      onSelect={() => {}}
      onCreate={() => {}}
      onRunNow={() => {}}
      onTogglePause={() => {}}
      onToggleStar={() => {}}
      onSettings={() => {}}
      onFork={() => {}}
      onDelete={() => {}}
      runNowBusyId={null}
      forkBusyId={null}
      pauseBusyId={null}
      schedulerPaused={false}
      schedulerPauseReadFailed={false}
      schedulerPauseBusy={false}
      onToggleSchedulerPaused={() => {}}
    />}
    <Outlet context={{ workspaces: LISTED_WORKSPACES, loadWorkspaces: async () => {}, attentionCounts, showAttention }} />
  </>;
};

const renderSwitchableWorkspace = () =>
  render(
    <MemoryRouter initialEntries={['/workspace/a']}>
      <GoToAlpha />
      <GoToBeta />
      <Routes>
        <Route element={<FleetOutlet />}>
          <Route path="/workspace/:workspaceId" element={<Workspace />} />
        </Route>
      </Routes>
    </MemoryRouter>
  );

// Resolves `heldId`'s details only when the returned `release` is called;
// every other workspace answers at once through `resolveOther`.
const holdDetails = (
  heldId: string,
  heldValue: WorkspaceDetails,
  resolveOther: (workspaceId: string, options: WorkspaceDetailsOptions) => WorkspaceDetails = (
    _workspaceId,
    options
  ) => detailsFor(options)
) => {
  let release: () => void = () => {};
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  getWorkspaceDetails.mockImplementation(async (workspaceId, options) => {
    if (workspaceId !== heldId) return resolveOther(workspaceId, options);
    await held;
    return heldValue;
  });
  return async () => {
    await act(async () => {
      release();
      await held;
    });
  };
};

const holdBetaDetails = (beta: WorkspaceDetails) => holdDetails('b', beta);

const FAILED_TASK: WorkspaceTaskResponse = {
  id: 'task-a',
  workspaceId: 'a',
  createdByWorkspaceAgentId: null,
  createdByDisplayName: null,
  assignedToWorkspaceAgentId: 'wa-1',
  assignedAgentDefinitionId: 'agent-1',
  assignedAgentDisplayName: 'Helper',
  title: 'Alpha task',
  instructions: 'Do the alpha thing',
  status: 'failed',
  resultSummary: null,
  error: 'Alpha broke',
  sessionId: null,
  runId: 'run-1',
  createdAt: 1n,
  updatedAt: 1n,
  completedAt: 1n,
  failureReason: null,
  parentSessionId: null,
  parentRunId: null,
  parentTaskId: null,
  depth: 0n,
  cycleNo: 0n,
  stopRequestedAt: null,
};

const renderWorkspace = (attentionCounts?: Record<string, number>, withRail = false) =>
  render(
    <WindowUiProvider><MemoryRouter initialEntries={['/workspace/a']}>
      <Routes>
        <Route element={<FleetOutlet attentionCounts={attentionCounts} withRail={withRail} />}>
          <Route path="/workspace/:workspaceId" element={<Workspace />} />
        </Route>
      </Routes>
    </MemoryRouter></WindowUiProvider>
  );

beforeEach(() => {
  // `streamingText` is reset alongside the sessions because the streaming
  // test below leaves deltas keyed by `sess-a`, and every other test here
  // hydrates that same session id — a leftover accumulator would render a
  // phantom assistant turn in an unrelated test.
  useAssistantStore.setState({ sessions: {}, activeSessionByTab: {}, messageCountRefreshBySession: {}, streamingText: {} });
  countSessionMessages.mockReset();
  countSessionMessages.mockResolvedValue(0);
  useTaskStore.setState({ tasks: {}, seeded: {} });
  getWorkspaceDetails.mockImplementation(async (_workspaceId, options) => detailsFor(options));
  setWorkspaceTitle.mockReset();
  getOrCreateWorkspaceSession.mockResolvedValue({
    session: sessionFor('a', 10n),
    providerConnectionId: 'conn-1',
  });
  loadSessionMessagesPage.mockResolvedValue(messagePage([]));
  listRuns.mockResolvedValue([]);
  vi.mocked(assistantClient.listPendingAsks).mockResolvedValue([]);
  readWorkspaceFile.mockRejectedValue(new Error('File not found'));
  // Chat file links ask the backend first; the files linked here all preview.
  openWorkspaceArtifact.mockReset();
  openWorkspaceArtifact.mockResolvedValue('preview');
});

afterEach(() => {
  vi.useRealTimers();
});

describe('Workspace window header', () => {
  it('clears a rail filter before focusing another workspace that needs attention', async () => {
    renderWorkspace(undefined, true);
    const filter = screen.getByRole('textbox', { name: 'Filter workspaces by name' });
    await userEvent.type(filter, 'Alpha');
    expect(screen.queryByText('Beta')).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: '1 other workspace needs you' }));
    await waitFor(() => expect(screen.getByText('Beta').closest('[data-workspace-id]')).toHaveFocus());
    expect(filter).toHaveValue('');
  });

  it('does not count unattributed approvals as another workspace', async () => {
    renderWorkspace({ __null: 2, b: 1 });
    expect(await screen.findByRole('button', { name: 'Hide workspaces' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '1 other workspace needs you' })).toBeInTheDocument();
  });

  it('labels its CLAI rail toggle and opens the rail from the attention chip', async () => {
    renderWorkspace(undefined, true);
    expect(await screen.findByRole('button', { name: 'Hide workspaces' })).toHaveAttribute('aria-expanded', 'true');
    await userEvent.click(screen.getByRole('button', { name: 'Hide workspaces' }));
    expect(screen.getByRole('button', { name: 'Show workspaces' })).toHaveAttribute('aria-expanded', 'false');
    await userEvent.click(screen.getByRole('button', { name: '1 other workspace needs you' }));
    expect(screen.getByRole('button', { name: 'Hide workspaces' })).toHaveAttribute('aria-expanded', 'true');
    await waitFor(() => expect(screen.getByText('Beta').closest('[data-workspace-id]')).toHaveFocus());
  });
});

describe('Workspace header message total', () => {
  it('refreshes after a missed event and ignores an older page that resolves late', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    countSessionMessages.mockResolvedValueOnce(250).mockResolvedValueOnce(251);
    loadSessionMessagesPage.mockResolvedValue(messagePage([userMessage('sess-a', 'm20', 'recent')]));
    renderWorkspace();
    await waitFor(() => expect(screen.getByText('250 msgs')).toBeInTheDocument());

    let releasePage!: (page: AssistantMessagePage) => void;
    const latePage = new Promise<AssistantMessagePage>((resolve) => { releasePage = resolve; });
    loadSessionMessagesPage.mockReturnValue(latePage);
    getWorkspaceDetails.mockImplementation(async (_id, options) =>
      detailsFor(options, { session: sessionFor('a', 20n) })
    );
    await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
    await waitFor(() => expect(screen.getByText('251 msgs')).toBeInTheDocument());

    await act(async () => {
      releasePage({ ...messagePage([userMessage('sess-a', 'm20', 'recent')]), totalCount: 999 });
      await latePage;
    });
    expect(screen.getByText('251 msgs')).toBeInTheDocument();
    expect(countSessionMessages).toHaveBeenCalledWith('a', 'sess-a');
  });
});

describe('Workspace details poll', () => {
  it('keeps a saved inline rename and launcher warning visible after polling', async () => {
    const warning = 'Workspace title was saved, but its app launcher could not be updated: permission denied';
    let savedTitle = 'Alpha';
    setWorkspaceTitle.mockImplementation(async (_id, title) => {
      savedTitle = title;
      return warning;
    });
    getWorkspaceDetails.mockImplementation(async (_id, options) => detailsFor(options, { title: savedTitle }));
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
    renderWorkspace();
    await screen.findByTitle('Click to rename');

    await user.click(screen.getByTitle('Click to rename'));
    const title = screen.getByRole('textbox', { name: 'Workspace title' });
    await user.clear(title);
    await user.type(title, 'Renamed{Enter}');

    await waitFor(() => expect(screen.getByTitle('Click to rename')).toHaveTextContent('Renamed'));
    expect(screen.getByRole('alert')).toHaveTextContent(warning);
    await act(async () => { await vi.advanceTimersByTimeAsync(5000); });

    expect(getWorkspaceDetails).toHaveBeenCalledTimes(2);
    expect(screen.getByTitle('Click to rename')).toHaveTextContent('Renamed');
    expect(screen.getByRole('alert')).toHaveTextContent(warning);
  });

  it('leaves a chat chart alone when a poll returns the same workspace', async () => {
    embedVega.mockClear();
    readWorkspaceFileBase64.mockClear();
    vi.useFakeTimers({ shouldAdvanceTime: true });
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        {
          ...streamingAssistantMessage('sess-a', 'm1'),
          content: [{ type: 'text', text: '![Signups](/charts/signups.vl.json)' }],
        },
      ])
    );
    readWorkspaceFileBase64.mockImplementation(async (_workspaceId, path) => ({
      path,
      mime: 'application/json',
      base64: btoa('{"mark":"bar"}'),
    }));
    renderWorkspace();
    await waitFor(() => expect(embedVega).toHaveBeenCalledTimes(1));

    // Each poll delivers fresh objects (here, a new memories array) with the
    // same content; re-rendering the chart for that would reset its pan & zoom.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    expect(getWorkspaceDetails).toHaveBeenCalledTimes(2);
    expect(embedVega).toHaveBeenCalledTimes(1);
    expect(readWorkspaceFileBase64).toHaveBeenCalledTimes(1);
  });

  it('surfaces the workspace files the poll asked for', async () => {
    renderWorkspace();

    // Both counters come from the file walk, which the backend performs only
    // for a caller that asked for it — they read 0 for a populated workspace
    // if the poll stops requesting files.
    const memories = await screen.findByRole('button', { name: /memories/i });
    expect(memories).toHaveTextContent('1');
    expect(screen.getByRole('button', { name: /artifacts/i })).toHaveTextContent('7');

    await userEvent.click(memories);
    expect(await screen.findByText('knowledge.md')).toBeInTheDocument();
  });

  it('skips detail polls while initial session hydration is pending', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const history = deferred<AssistantMessagePage>();
    loadSessionMessagesPage.mockReturnValueOnce(history.promise);
    renderWorkspace();
    await waitFor(() => expect(loadSessionMessagesPage).toHaveBeenCalledOnce());

    await act(async () => { await vi.advanceTimersByTimeAsync(15000); });
    expect(getWorkspaceDetails).toHaveBeenCalledTimes(1);
    expect(screen.getByText('Loading conversation…')).toBeInTheDocument();

    await act(async () => { history.resolve(messagePage([])); });
    expect(getWorkspaceDetails).toHaveBeenCalledTimes(1);
    await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
    expect(getWorkspaceDetails).toHaveBeenCalledTimes(2);
  });

  it('keeps asking for files on every poll tick', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    renderWorkspace();
    await waitFor(() => expect(getWorkspaceDetails).toHaveBeenCalled());

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    // The periodic tick is a separate call from the initial load, so it can
    // regress to `includeFiles: false` on its own — which would silently stop
    // surfacing files a running agent writes while the page stays open.
    expect(getWorkspaceDetails).toHaveBeenCalledTimes(2);
    for (const call of getWorkspaceDetails.mock.calls) {
      expect(call).toEqual(['a', { includeFiles: true }]);
    }
    // The walk's result is still rendered after the tick, not just requested.
    expect(screen.getByRole('button', { name: /artifacts/i })).toHaveTextContent('7');
    // The session is unchanged across both polls, so the page must hydrate it
    // exactly once. Re-hydrating per tick would re-read a 100-message page,
    // re-list the runs and hand the chat fresh message identities every five
    // seconds — the per-poll cost this command's options exist to avoid.
    expect(loadSessionMessagesPage).toHaveBeenCalledTimes(1);
    expect(listRuns).toHaveBeenCalledTimes(1);
  });

  it('clears a stale error banner once a poll recovers', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    getWorkspaceDetails.mockRejectedValueOnce(new Error('backend unavailable'));
    renderWorkspace();

    expect(await screen.findByText('backend unavailable')).toBeInTheDocument();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    // A transient failure's banner must not outlive the failure, or it sits
    // on the page for the rest of the session.
    await waitFor(() => expect(screen.queryByText('backend unavailable')).toBeNull());
  });
});

describe('Workspace — who asks', () => {
  const crew = (over: Partial<WorkspaceAgentResponse>) =>
    ({ workspaceId: 'a', enabled: true, isDefault: false, agentName: null, agentDescription: null, avatar: null, ...over }) as WorkspaceAgentResponse;
  const emit = (name: string, payload: unknown) =>
    act(() => eventHandlers.get(name)?.forEach((handler) => handler({ payload })));

  it("draws the chat's question as its owner's and each request as the agent that raised it", async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, {
        assignedAgents: [
          crew({ id: 'wa-main', agentDefinitionId: 'def-main', displayName: 'Manager', isDefault: true }),
          crew({ id: 'wa-rust', agentDefinitionId: 'def-rust', displayName: 'Rust Architect' }),
        ],
        // Scout left the roster with this task still running.
        tasks: [
          {
            ...FAILED_TASK,
            assignedToWorkspaceAgentId: 'wa-gone',
            assignedAgentDefinitionId: 'def-gone',
            assignedAgentDisplayName: 'Scout',
            status: 'running',
          },
        ],
      })
    );
    loadSessionMessagesPage.mockResolvedValue(messagePage([userMessage('sess-a', 'm-1', 'first question')]));
    vi.mocked(assistantClient.listPendingAsks).mockResolvedValue([
      { pendingId: 'q-1', workspaceId: 'a', sessionId: 'sess-a', question: 'Ship it?', options: null, multiSelect: false, extraContext: null, requestedAt: 1n },
    ]);

    renderWorkspace();
    expect(await screen.findByText('first question')).toBeInTheDocument();
    const question = await screen.findByRole('dialog', { name: 'Question from Main' });
    expect(within(question).getByText('Main')).toBeInTheDocument();
    expect(question.querySelector('[data-activity]')).not.toBeNull();

    // A sub-agent's task raised these: they name it, not the chat's Main.
    emit('permissions://request', {
      requestId: 'perm-1',
      workspaceId: 'a',
      agentId: 'wa-rust',
      agentName: null,
      command: 'cargo test',
      rows: [{ text: 'cargo test', rule: 'cargo test' }],
      persistsToSharedAgent: false,
      alsoAffectsWorkspaces: [],
    });
    emit('path-grants://request', {
      requestId: 'grant-1',
      workspaceId: 'a',
      agentId: 'wa-rust',
      agentName: null,
      requestedPath: '/home/u/.config/gh',
      requestedAccess: 'read_only',
      reason: 'token',
    });
    const approval = await screen.findByRole('article', { name: 'Permission requested by Rust Architect' });
    expect(approval).toHaveTextContent('Rust Architect wants to run:');
    expect(approval.querySelector('[data-activity]')).not.toBeNull();
    const grant = screen.getByRole('article', { name: 'Path grant requested by Rust Architect' });
    expect(grant).toHaveTextContent('Rust Architect wants to extend its filesystem grants:');

    // An agent removed mid-task is found on its task, as the Fleet finds it.
    emit('permissions://request', {
      requestId: 'perm-2',
      workspaceId: 'a',
      agentId: 'wa-gone',
      agentName: null,
      command: 'ls',
      rows: [{ text: 'ls', rule: 'ls' }],
      persistsToSharedAgent: false,
      alsoAffectsWorkspaces: [],
    });
    expect(await screen.findByRole('article', { name: 'Permission requested by Scout' })).toHaveTextContent(
      'Scout wants to run:'
    );
  });

  it('shows pending requests before the first message and keeps their cards when it arrives', async () => {
    onTestFinished(() => void vi.unstubAllGlobals());
    const releaseDetails = holdDetails(
      'a',
      detailsFor({ includeFiles: true }, {
        assignedAgents: [crew({ id: 'wa-rust', agentDefinitionId: 'def-rust', displayName: 'Rust Architect' })],
      })
    );
    const networkRequest = {
      requestId: 'net-1',
      workspaceId: 'a',
      agentId: 'wa-rust',
      agentName: null,
      host: 'mirror.example.org',
      port: 443,
      reason: 'fixture',
      runHosts: [],
      suggestedWildcard: null,
      persistsToSharedAgent: false,
      alsoAffectsWorkspaces: [],
    };
    vi.stubGlobal('__TAURI_INTERNALS__', {
      invoke: async (command: string) => (command === 'list_pending_network_access_requests' ? [networkRequest] : []),
    });

    renderWorkspace();
    expect(await screen.findByText('Loading conversation…')).toBeInTheDocument();
    // Without the roster a card could not name who asks, so none is drawn yet.
    emit('network-access://request', networkRequest);
    expect(screen.queryByRole('article')).toBeNull();

    await releaseDetails();
    expect(await screen.findByText('Start a conversation')).toBeInTheDocument();
    const network = await screen.findByRole('article', { name: 'Network access requested by Rust Architect' });

    emit('permissions://request', {
      requestId: 'perm-1',
      workspaceId: 'a',
      agentId: 'wa-rust',
      agentName: null,
      command: 'cargo test',
      rows: [{ text: 'cargo test', rule: 'cargo test' }],
      persistsToSharedAgent: false,
      alsoAffectsWorkspaces: [],
    });
    emit('path-grants://request', {
      requestId: 'grant-1',
      workspaceId: 'a',
      agentId: 'wa-rust',
      agentName: null,
      requestedPath: '/home/u/.config/gh',
      requestedAccess: 'read_only',
      reason: 'token',
    });
    const approval = screen.getByRole('article', { name: 'Permission requested by Rust Architect' });
    const grant = screen.getByRole('article', { name: 'Path grant requested by Rust Architect' });
    expect(screen.getByText('Start a conversation')).toBeInTheDocument();

    act(() => useAssistantStore.getState().addMessage('sess-a', userMessage('sess-a', 'm-1', 'first question')));
    expect(await screen.findByText('first question')).toBeInTheDocument();
    // The same elements, so a reason being typed into one is not lost.
    expect(screen.getByRole('article', { name: 'Network access requested by Rust Architect' })).toBe(network);
    expect(screen.getByRole('article', { name: 'Permission requested by Rust Architect' })).toBe(approval);
    expect(screen.getByRole('article', { name: 'Path grant requested by Rust Architect' })).toBe(grant);
  });
});

describe('Workspace session hydration', () => {
  it('seeds the queued chips from the details payload on first hydration', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { queuedMessageIds: ['m-2'] })
    );
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        userMessage('sess-a', 'm-1', 'first question'),
        userMessage('sess-a', 'm-2', 'queued follow-up'),
      ])
    );

    renderWorkspace();

    expect(await screen.findByText('first question')).toBeInTheDocument();
    // The queue is only re-announced by a live QueuedMessagesDelivered event,
    // so a hydration that drops it leaves a pending message indistinguishable
    // from a delivered one until the next run.
    expect(await screen.findByTitle('Waiting for the agent to pick this up')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Remove queued message' })).toBeInTheDocument();
  });

  it('shows a first-turn failure after the unanswered message is retracted', async () => {
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([userMessage('sess-a', 'm-1', 'first question')])
    );
    renderWorkspace();
    expect(await screen.findByText('first question')).toBeInTheDocument();

    act(() => {
      useAssistantStore.getState().setRunStatus('sess-a', {
        ...runFor('sess-a', 'failed'),
        error: 'provider request failed: HTTP 401 Unauthorized',
      });
      useAssistantStore.getState().removeMessage('sess-a', 'm-1');
    });

    expect(screen.queryByText('first question')).toBeNull();
    expect(screen.getByRole('alert')).toHaveTextContent('HTTP 401 Unauthorized');
    expect(screen.queryByText('Start a conversation')).toBeNull();
  });

  it('shows a persisted first-turn failure when history has no messages', async () => {
    listRuns.mockResolvedValue([
      {
        ...runFor('sess-a', 'failed'),
        error: 'provider request failed: HTTP 401 Unauthorized',
      },
    ]);
    renderWorkspace();

    expect(await screen.findByRole('alert')).toHaveTextContent('HTTP 401 Unauthorized');
    expect(screen.queryByText('Start a conversation')).toBeNull();
  });

  it('invites a workspace with no conversation to start one', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { session: null })
    );

    renderWorkspace();

    // A freshly created workspace has no session, so there is nothing to
    // hydrate and nothing to wait for — the page must settle on the invite
    // rather than the hydration placeholder it shows while history lands.
    expect(await screen.findByText('Start a conversation')).toBeInTheDocument();
    expect(screen.queryByText('Loading conversation…')).toBeNull();
    // Nothing to hydrate: the loader must skip its session half rather than
    // dereference the absent session and turn a healthy empty workspace into
    // an error banner.
    expect(loadSessionMessagesPage).not.toHaveBeenCalled();
    expect(document.querySelector(`.${styles.errorBanner}`)).toBeNull();
  });

  it('re-hydrates when a background run has advanced the session', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([userMessage('sess-a', 'm-1', 'first question')])
    );
    renderWorkspace();
    expect(await screen.findByText('first question')).toBeInTheDocument();

    // A run that finished elsewhere (schedule, task, another tab) appends
    // messages and bumps the session's updatedAt; an open page that only
    // hydrates once would show a stale conversation until re-entry.
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { session: sessionFor('a', 20n) })
    );
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        userMessage('sess-a', 'm-1', 'first question'),
        userMessage('sess-a', 'm-2', 'answer from the background run'),
      ])
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    expect(await screen.findByText('answer from the background run')).toBeInTheDocument();
  });

  it('shows the elapsed time of a run the window never saw start', async () => {
    // After a restart or reload there is no run_started event: the snapshot
    // carries the run and a delta turns the indicator on.
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        userMessage('sess-a', 'm-1', 'first question'),
        streamingAssistantMessage('sess-a', 'm-2'),
      ])
    );
    listRuns.mockResolvedValue([
      { ...runFor('sess-a', 'running'), startedAt: BigInt(Date.now() - 8000) },
    ]);
    renderWorkspace();
    expect(await screen.findByText('first question')).toBeInTheDocument();

    act(() => {
      useAssistantStore.getState().appendDelta('sess-a', 'm-2', 'half an answer so far');
    });

    expect(await screen.findByText(/^0:0[89]$/)).toBeInTheDocument();
  });

  it('leaves a streaming session alone when a poll sees it advance', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        userMessage('sess-a', 'm-1', 'first question'),
        streamingAssistantMessage('sess-a', 'm-2'),
      ])
    );
    renderWorkspace();
    expect(await screen.findByText('first question')).toBeInTheDocument();

    // The same call `useAssistantEvents` makes for an assistant delta, which
    // is what marks the session streaming in the store.
    act(() => {
      useAssistantStore.getState().appendDelta('sess-a', 'm-2', 'half an answer so far');
    });
    expect(await screen.findByText('half an answer so far')).toBeInTheDocument();

    // The run writing those deltas also bumps the session row, so a poll
    // landing mid-stream sees an advanced updatedAt every tick. Re-reading
    // the page now would swap the live conversation for the persisted one —
    // which does not yet contain the text being streamed — and hand the chat
    // fresh message identities while it renders.
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { session: sessionFor('a', 20n) })
    );
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([userMessage('sess-a', 'm-1', 'first question')])
    );
    listRuns.mockResolvedValue([runFor('sess-a', 'running')]);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    expect(loadSessionMessagesPage).toHaveBeenCalledTimes(1);
    expect(listRuns).toHaveBeenCalledTimes(2);
    expect(screen.getByText('half an answer so far')).toBeInTheDocument();
  });

  it('re-hydrates a streaming session whose run ended without a terminal event', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([userMessage('sess-a', 'm-1', 'first question')])
    );
    renderWorkspace();
    expect(await screen.findByText('first question')).toBeInTheDocument();

    act(() => {
      useAssistantStore.getState().setRunStatus('sess-a', runFor('sess-a', 'running'));
    });
    expect(useAssistantStore.getState().sessions['sess-a']!.isStreaming).toBe(true);

    // The run finished but its run_completed event never reached the page.
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { session: sessionFor('a', 20n) })
    );
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        userMessage('sess-a', 'm-1', 'first question'),
        userMessage('sess-a', 'm-2', 'the finished answer'),
      ])
    );
    listRuns.mockResolvedValue([runFor('sess-a', 'completed')]);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    expect(await screen.findByText('the finished answer')).toBeInTheDocument();
    const session = useAssistantStore.getState().sessions['sess-a']!;
    expect(session.isStreaming).toBe(false);
  });
});

describe('Workspace navigation', () => {
  it('drops the previous workspace conversation while switching workspaces', async () => {
    let releaseBeta: (details: WorkspaceDetails) => void = () => {};
    const betaDetails = new Promise<WorkspaceDetails>((resolve) => {
      releaseBeta = resolve;
    });

    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      workspaceId === 'b' ? betaDetails : detailsFor(options)
    );
    loadSessionMessagesPage.mockImplementation(async ({ sessionId }) =>
      messagePage([userMessage(sessionId, `${sessionId}-m1`, `conversation of ${sessionId}`)])
    );

    render(
      <MemoryRouter initialEntries={['/workspace/a']}>
        <GoToBeta />
        <Routes>
          <Route path="/workspace/:workspaceId" element={<Workspace />} />
        </Routes>
      </MemoryRouter>
    );

    expect(await screen.findByText('conversation of sess-a')).toBeInTheDocument();

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));

    // The page instance is reused across workspace→workspace navigation, so
    // `details` still holds workspace a until b's round trip lands. Showing
    // its conversation under b's header would be the wrong workspace's
    // history — and the input bar below it now posts to b.
    expect(await screen.findByText('Loading conversation…')).toBeInTheDocument();
    expect(screen.queryByText('conversation of sess-a')).toBeNull();

    await act(async () => {
      releaseBeta(
        detailsFor({ includeFiles: true }, { workspaceId: 'b', session: sessionFor('b', 10n) })
      );
      await betaDetails;
    });

    expect(await screen.findByText('conversation of sess-b')).toBeInTheDocument();
  });
});

describe('Workspace switch chrome', () => {
  const beta = detailsFor(
    { includeFiles: true },
    { workspaceId: 'b', title: 'Beta', memories: [], artifactCount: 0n, session: sessionFor('b', 10n) }
  );

  it("keeps the previous workspace's title and run controls out of the header", async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, {
        runs: [
          {
            id: 'run-a',
            sessionId: 'sess-a',
            status: 'running',
            trigger: 'user_message',
            connectionId: 'conn-1',
            protocolId: 'p',
            modelId: 'm',
            startedAt: 1n,
            completedAt: null,
            error: null,
          },
        ],
      })
    );
    renderSwitchableWorkspace();
    expect(await screen.findByText('Alpha', { selector: 'h1' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Stop current run' })).toBeInTheDocument();

    const releaseBeta = holdBetaDetails(beta);
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));

    expect(await screen.findByText('Loading conversation…')).toBeInTheDocument();
    expect(screen.queryByText('Alpha', { selector: 'h1' })).toBeNull();
    // The rail already knows b's title, so the header names it at once.
    expect(screen.getByText('Beta', { selector: 'h1' })).not.toHaveAttribute('title');
    // Stop (and Ctrl+C) would cancel a's run from b's page.
    expect(screen.queryByRole('button', { name: 'Stop current run' })).toBeNull();

    await releaseBeta();
    expect(await screen.findByTitle('Click to rename')).toHaveTextContent('Beta');
  });

  it('does not show zero tasks before the new workspace task count loads', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { tasks: [FAILED_TASK] })
    );
    renderSwitchableWorkspace();
    expect(await screen.findByRole('button', { name: /1 tasks/ })).toBeInTheDocument();

    const betaTasks = [
      { ...FAILED_TASK, id: 'task-b-1', workspaceId: 'b' },
      { ...FAILED_TASK, id: 'task-b-2', workspaceId: 'b' },
    ];
    const releaseBeta = holdBetaDetails({ ...beta, tasks: betaTasks, taskTotal: 2n });
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByText('Loading conversation…');

    expect(screen.getByRole('button', { name: /… tasks/ })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /0 tasks/ })).toBeNull();

    await releaseBeta();
    expect(await screen.findByRole('button', { name: /2 tasks/ })).toBeInTheDocument();
  });

  it("keeps the previous workspace's counts off the page", async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { tasks: [FAILED_TASK] })
    );
    renderSwitchableWorkspace();
    expect(await screen.findByRole('button', { name: /1 tasks/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /1 memories/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /7 artifacts/ })).toBeInTheDocument();

    const releaseBeta = holdBetaDetails(beta);
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByText('Loading conversation…');

    expect(screen.getByRole('button', { name: /… tasks/ })).toBeInTheDocument();
    expect(screen.getByText('… msgs')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /… agents/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /… memories/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /… artifacts/ })).toBeInTheDocument();

    await releaseBeta();
    expect(await screen.findByTitle('Click to rename')).toHaveTextContent('Beta');
    expect(screen.getByText('0 msgs')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /0 agents/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /0 tasks/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /0 memories/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /0 artifacts/ })).toBeInTheDocument();
  });

  it('drops a late reply for the workspace the user already left', async () => {
    const releaseAlpha = holdDetails(
      'a',
      detailsFor({ includeFiles: true }, { tasks: [FAILED_TASK] }),
      () => beta
    );
    renderSwitchableWorkspace();
    await screen.findByText('Loading conversation…');

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    expect(await screen.findByTitle('Click to rename')).toHaveTextContent('Beta');
    expect(screen.queryByText('Loading conversation…')).toBeNull();

    await releaseAlpha();

    expect(screen.getByTitle('Click to rename')).toHaveTextContent('Beta');
    expect(screen.queryByText('Loading conversation…')).toBeNull();
    expect(loadSessionMessagesPage).not.toHaveBeenCalledWith(
      expect.objectContaining({ sessionId: 'sess-a' })
    );
  });

  it("holds a remembered drawer open on loading instead of the previous workspace's list", async () => {
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      workspaceId === 'b' ? beta : detailsFor(options)
    );
    renderSwitchableWorkspace();
    await screen.findByText('Alpha', { selector: 'h1' });

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByText('Beta', { selector: 'h1' });
    await userEvent.click(screen.getByRole('button', { name: /0 memories/ }));
    await userEvent.click(screen.getByRole('button', { name: 'go to alpha' }));
    await screen.findByText('Alpha', { selector: 'h1' });

    const releaseBeta = holdBetaDetails(beta);
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));

    const drawer = await screen.findByRole('complementary', { name: 'memories drawer' });
    expect(drawer).toHaveTextContent('Loading…');
    expect(screen.queryByText(MEMORY.name)).toBeNull();

    await releaseBeta();
    expect(await screen.findByText(/hasn't stored anything in memory yet/)).toBeInTheDocument();
  });
});

// A promise the test settles by hand, for holding one call in flight.
const deferred = <T,>() => {
  let resolve: (value: T) => void = () => {};
  let reject: (reason: unknown) => void = () => {};
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

const ACTIVE_RUN = {
  id: 'run-a',
  sessionId: 'sess-a',
  status: 'running',
  trigger: 'user_message',
  connectionId: 'conn-1',
  protocolId: 'p',
  modelId: 'm',
  startedAt: 1n,
  completedAt: null,
  error: null,
} as WorkspaceDetails['runs'][number];

describe('Workspace header', () => {
  it('keeps every panel counter a named toggle whose label the compact layout can hide', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      // The tasks counter is the workspace's total, not the page the details carry.
      detailsFor(options, {
        artifactCount: 21725n,
        artifactCountCapped: true,
        tasks: [FAILED_TASK],
        taskTotal: 130n,
      })
    );
    renderWorkspace();
    const artifacts = await screen.findByRole('button', { name: /artifacts/ });
    // jsdom cannot evaluate the container query that swaps labels for icons
    // (Chromium screenshots cover that); this pins the structure it relies on.
    for (const [name, count] of [
      ['agents', '0'],
      ['tasks', '130'],
      ['memories', '1'],
      ['artifacts', `${(21725).toLocaleString()}+`],
    ] as const) {
      const button = screen.getByRole('button', { name: new RegExp(`^${count.replace('+', '\\+')} ${name}$`) });
      expect(button).toHaveAttribute('aria-pressed', 'false');
      expect(within(button).getByText(name)).toHaveClass(styles.metricLabel!);
      expect(button.querySelector(`.${styles.metricIcon} svg`)).toHaveAttribute('aria-hidden', 'true');
    }
    await userEvent.click(artifacts);
    expect(artifacts).toHaveAttribute('aria-pressed', 'true');
    // Opening another window moved to the rail's rows.
    expect(within(artifacts.closest<HTMLElement>(`.${styles.header}`)!).queryByRole('button', { name: /new window/i })).toBeNull();
  });

  it('opens Settings on the usage of this workspace, read only then, and gets focus back on close', async () => {
    const invoke = vi.fn<(command: string, args?: unknown) => Promise<unknown>>(async (command) => {
      if (command === 'assistant_usage_workspaces') return [{ id: 'a', title: 'Alpha' }, { id: 'b', title: 'Beta' }];
      throw new Error(`No backend for ${command}`);
    });
    vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
    onTestFinished(() => { vi.unstubAllGlobals(); });
    const usageReads = () =>
      invoke.mock.calls.flatMap(([command, args]) => (command === 'assistant_usage_report' ? [args] : []));
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n) })
    );
    render(
      <MemoryRouter initialEntries={['/workspace/b']}>
        <GlobalSettingsHost />
        <Routes>
          <Route element={<FleetOutlet />}>
            <Route path="/workspace/:workspaceId" element={<Workspace />} />
          </Route>
        </Routes>
      </MemoryRouter>
    );
    await screen.findByRole('button', { name: '7 artifacts' });
    const usage = screen.getByRole('button', { name: 'Usage' });
    expect(usage).not.toHaveAttribute('aria-pressed');
    // What the compact layout needs to leave the icon alone (see the counters above).
    expect(within(usage).getByText('usage')).toHaveClass(styles.metricLabel!);
    expect(usage.querySelector(`.${styles.metricIcon} svg`)).toHaveAttribute('aria-hidden', 'true');
    expect(usageReads()).toEqual([]);

    await userEvent.click(usage);
    const settings = within(screen.getByRole('dialog', { name: 'Settings' }));
    expect(settings.getByRole('button', { name: 'Usage' })).toHaveAttribute('aria-current', 'page');
    expect(await settings.findByRole('combobox', { name: 'Workspace' })).toHaveValue('b');
    await waitFor(() => expect(usageReads()).toMatchObject([{ query: { workspaceIds: ['b'] } }]));

    await userEvent.click(settings.getByRole('button', { name: 'Close settings' }));
    expect(screen.queryByRole('dialog', { name: 'Settings' })).toBeNull();
    expect(usage).toHaveFocus();
  });

  it('spells out the cadence and resumes from an icon button like Run now and Pause', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, {
        scheduleEnabled: true,
        schedulePaused: true,
        scheduleKind: { type: 'interval', intervalMinutes: 120 },
      })
    );
    const { unmount } = renderWorkspace();
    const resume = await screen.findByRole('button', { name: 'Resume schedule' });
    expect(resume).toHaveTextContent('');
    expect(resume.querySelector('svg')).not.toBeNull();
    expect(screen.getByTitle('Paused · every 2 h')).toHaveTextContent('Paused · every 2 h');
    expect(screen.getByText('Paused')).toHaveClass(styles.scheduleState!);
    unmount();

    // The runtime's own zone, so the pill omits it wherever the suite runs.
    const localZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, {
        scheduleEnabled: true,
        scheduleKind: { type: 'cron', expression: '0 18 * * *', timezone: localZone },
      })
    );
    renderWorkspace();
    const pill = await screen.findByTitle(`Periodic · daily 18:00 (cron: 0 18 * * *, ${localZone})`);
    expect(pill.textContent).toBe('Periodic · daily 18:00');
    expect(screen.getByRole('button', { name: 'Run now' })).toHaveTextContent('');
    expect(screen.getByRole('button', { name: 'Pause schedule' })).toHaveTextContent('');
  });

  it.each([false, true])('says in the header that the schedule is invalid, and why (paused: %s)', async (schedulePaused) => {
    const localZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) => {
      // As the backend sends it: no countdown key when the schedule is invalid.
      const { nextRunInSeconds: _omitted, ...details } = detailsFor(options, {
        kind: 'agent',
        runs: [{ id: 'run-1', status: 'completed', startedAt: 1n, completedAt: 2n }] as unknown as WorkspaceDetails['runs'],
        scheduleEnabled: true,
        schedulePaused,
        scheduleKind: { type: 'cron', expression: '0 9 * * * 2026', timezone: localZone },
        scheduleError: 'Invalid cron expression',
      });
      return details as WorkspaceDetails;
    });
    renderWorkspace();
    const pill = await screen.findByTitle(
      `Invalid schedule · cron: 0 9 * * * 2026, ${localZone} · Invalid cron expression`
    );
    expect(pill.textContent).toBe('Invalid schedule · cron: 0 9 * * * 2026');
    expect(pill).toHaveClass(styles.schedulePillPaused!);
    // The run summary, where the countdown would be, is on screen.
    expect(screen.getByText(/^Last:/)).toBeInTheDocument();
    expect(screen.queryByText(/Next:/)).toBeNull();
    expect(screen.queryAllByRole('button', { name: 'Run now' })).toHaveLength(schedulePaused ? 0 : 1);
    expect(screen.getByRole('button', { name: schedulePaused ? 'Resume schedule' : 'Pause schedule' })).toBeInTheDocument();
  });

  it('names a foreign cron zone in the schedule pill', async () => {
    const foreignZone = Intl.DateTimeFormat().resolvedOptions().timeZone === 'Asia/Tokyo' ? 'UTC' : 'Asia/Tokyo';
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, {
        scheduleEnabled: true,
        scheduleKind: { type: 'cron', expression: '0 18 * * *', timezone: foreignZone },
      })
    );
    renderWorkspace();
    const pill = await screen.findByTitle(`Periodic · daily 18:00 (cron: 0 18 * * *, ${foreignZone})`);
    expect(pill.textContent).toBe(`Periodic · daily 18:00 · ${foreignZone}`);
  });
});

describe('Workspace switch with a call in flight', () => {
  const scheduledDetails = (workspaceId: string, options: WorkspaceDetailsOptions) =>
    detailsFor(
      options,
      workspaceId === 'b'
        ? { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n), scheduleEnabled: true }
        : { scheduleEnabled: true }
    );

  it("keeps the previous workspace's pending Run now and Pause off the new one", async () => {
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      scheduledDetails(workspaceId, options)
    );
    const alphaRun = deferred<void>();
    const alphaPause = deferred<void>();
    const betaRun = deferred<void>();
    const betaPause = deferred<void>();
    runWorkspaceNow.mockImplementation((workspaceId) =>
      workspaceId === 'a' ? alphaRun.promise : betaRun.promise
    );
    setWorkspaceSchedulePaused.mockImplementation((workspaceId) =>
      workspaceId === 'a' ? alphaPause.promise : betaPause.promise
    );
    renderSwitchableWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: 'Run now' }));
    expect(screen.getByRole('button', { name: 'Run now' })).toBeDisabled();
    // The optimistic pause swaps a's Pause for Resume and hides Run now.
    await userEvent.click(screen.getByRole('button', { name: 'Pause schedule' }));
    expect(screen.getByRole('button', { name: 'Resume schedule' })).toBeDisabled();

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByTitle('Click to rename');

    const runNow = screen.getByRole('button', { name: 'Run now' });
    expect(runNow).toBeEnabled();
    expect(screen.getByRole('button', { name: 'Pause schedule' })).toBeEnabled();
    await userEvent.click(runNow);
    expect(runWorkspaceNow).toHaveBeenCalledWith('b');

    // a's calls settling must not release b's own pending ones.
    await act(async () => {
      alphaRun.resolve();
    });
    expect(screen.getByRole('button', { name: 'Run now' })).toBeDisabled();
    await userEvent.click(screen.getByRole('button', { name: 'Pause schedule' }));
    await act(async () => {
      alphaPause.resolve();
    });
    expect(screen.getByRole('button', { name: 'Resume schedule' })).toBeDisabled();

    await act(async () => {
      betaRun.resolve();
      betaPause.resolve();
    });
  });

  it('keeps Run now enabled while a task only waits for its subtasks', async () => {
    const task = { ...FAILED_TASK, status: 'running' as const, completedAt: null, error: null };
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { scheduleEnabled: true, tasks: [{ ...task, runId: null }] })
    );
    const { unmount } = renderWorkspace();
    expect(await screen.findByRole('button', { name: 'Run now' })).toBeEnabled();
    unmount();

    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { scheduleEnabled: true, tasks: [task] })
    );
    renderWorkspace();
    expect(await screen.findByRole('button', { name: 'Run now' })).toBeDisabled();
  });

  it('still shows a pending Run now and Pause on returning to their workspace', async () => {
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      scheduledDetails(workspaceId, options)
    );
    const alphaRun = deferred<void>();
    const alphaPause = deferred<void>();
    const betaRun = deferred<void>();
    runWorkspaceNow.mockImplementation((workspaceId) =>
      workspaceId === 'a' ? alphaRun.promise : betaRun.promise
    );
    setWorkspaceSchedulePaused.mockImplementation(() => alphaPause.promise);
    renderSwitchableWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: 'Run now' }));
    await userEvent.click(screen.getByRole('button', { name: 'Pause schedule' }));

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByText('Beta');
    await userEvent.click(screen.getByRole('button', { name: 'Run now' }));
    await userEvent.click(screen.getByRole('button', { name: 'go to alpha' }));
    await screen.findByText('Alpha');

    // a's reload reports the schedule unpaused, so both controls are back.
    expect(await screen.findByRole('button', { name: 'Run now' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Pause schedule' })).toBeDisabled();

    await act(async () => {
      alphaRun.resolve();
      alphaPause.resolve();
      betaRun.resolve();
    });
  });

  it("keeps the previous workspace's pending import off the new one", async () => {
    const alphaImport = deferred<string[]>();
    importWorkspaceFiles.mockImplementation((workspaceId) =>
      workspaceId === 'a' ? alphaImport.promise : Promise.resolve([])
    );
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      workspaceId === 'b'
        ? detailsFor(options, { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n) })
        : detailsFor(options)
    );
    renderSwitchableWorkspace();
    const addFiles = 'Add files or folders to the workspace';
    await userEvent.click(await screen.findByRole('button', { name: /artifacts/i }));
    await userEvent.click(screen.getByRole('button', { name: addFiles }));
    await userEvent.click(screen.getByRole('menuitem', { name: 'Files…' }));
    expect(screen.getByRole('button', { name: addFiles })).toHaveAttribute('aria-disabled', 'true');

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByTitle('Click to rename');
    await userEvent.click(screen.getByRole('button', { name: /artifacts/i }));
    expect(screen.getByRole('button', { name: addFiles })).not.toHaveAttribute('aria-disabled');

    await act(async () => {
      alphaImport.reject(new Error('alpha import failed'));
    });

    expect(screen.queryByText('alpha import failed')).toBeNull();
    expect(document.querySelector(`.${styles.errorBanner}`)).toBeNull();
  });

  it("keeps the previous workspace's pending agent removal off the new one", async () => {
    const helper = {
      id: 'wa-1',
      agentDefinitionId: 'agent-1',
      displayName: 'Helper',
      enabled: true,
      isDefault: false,
      agentName: null,
      agentDescription: null,
    } as WorkspaceAgentResponse;
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      detailsFor(
        options,
        workspaceId === 'b'
          ? {
              workspaceId: 'b',
              title: 'Beta',
              session: sessionFor('b', 10n),
              assignedAgents: [{ ...helper, workspaceId: 'b' }],
            }
          : { assignedAgents: [{ ...helper, workspaceId: 'a' }] }
      )
    );
    const alphaRemove = deferred<void>();
    workspaceDeleteAgent.mockImplementation((workspaceId) =>
      workspaceId === 'a' ? alphaRemove.promise : Promise.resolve()
    );
    renderSwitchableWorkspace();
    const removeHelper = 'Remove Helper from the crew';
    await userEvent.click(await screen.findByRole('button', { name: /agents/i }));
    await userEvent.click(await screen.findByRole('button', { name: removeHelper }));
    expect(screen.getByRole('button', { name: removeHelper })).toBeDisabled();

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByTitle('Click to rename');
    await userEvent.click(screen.getByRole('button', { name: /agents/i }));
    expect(await screen.findByRole('button', { name: removeHelper })).toBeEnabled();

    await act(async () => {
      alphaRemove.reject(new Error('alpha remove failed'));
    });

    expect(screen.queryByText('alpha remove failed')).toBeNull();
  });

  it("clears the previous workspace's crew error on switch", async () => {
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      workspaceId === 'b'
        ? detailsFor(options, { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n) })
        : detailsFor(options, {
            assignedAgents: [
              {
                id: 'wa-1',
                workspaceId: 'a',
                agentDefinitionId: 'agent-1',
                displayName: 'Helper',
                enabled: true,
                isDefault: false,
                agentName: null,
                agentDescription: null,
              } as WorkspaceAgentResponse,
            ],
          })
    );
    workspaceDeleteAgent.mockRejectedValueOnce(new Error('alpha remove failed'));
    renderSwitchableWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: /agents/i }));
    await userEvent.click(
      await screen.findByRole('button', { name: 'Remove Helper from the crew' })
    );
    expect(await screen.findByText('alpha remove failed')).toBeInTheDocument();

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByTitle('Click to rename');
    await userEvent.click(screen.getByRole('button', { name: /agents/i }));

    expect(screen.queryByText('alpha remove failed')).toBeNull();
  });

  it("keeps a failed Stop from the previous workspace from releasing the new one's", async () => {
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      workspaceId === 'b'
        ? detailsFor(options, {
            workspaceId: 'b',
            title: 'Beta',
            session: sessionFor('b', 10n),
            runs: [{ ...ACTIVE_RUN, id: 'run-b', sessionId: 'sess-b' }],
          })
        : detailsFor(options, { runs: [ACTIVE_RUN] })
    );
    const alphaStop = deferred<never>();
    cancelRun.mockImplementation((_workspaceId, runId) =>
      runId === 'run-a' ? alphaStop.promise : new Promise<never>(() => {})
    );
    renderSwitchableWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: 'Stop current run' }));
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByTitle('Click to rename');
    await userEvent.click(await screen.findByRole('button', { name: 'Stop current run' }));
    expect(screen.getByRole('button', { name: 'Stop current run' })).toBeDisabled();

    await act(async () => {
      alphaStop.reject(new Error('alpha stop failed'));
    });

    expect(screen.getByRole('button', { name: 'Stop current run' })).toBeDisabled();
  });

  it.each([
    {
      action: 'Run now',
      hold: (call: Promise<never>) => runWorkspaceNow.mockImplementation(() => call),
    },
    {
      action: 'Pause schedule',
      hold: (call: Promise<never>) => setWorkspaceSchedulePaused.mockImplementation(() => call),
    },
    {
      action: 'Stop current run',
      hold: (call: Promise<never>) => cancelRun.mockImplementation(() => call),
    },
  ])(
    "keeps a failed $action from the previous workspace out of the new one's banner",
    async ({ action, hold }) => {
      getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
        workspaceId === 'b'
          ? scheduledDetails(workspaceId, options)
          : detailsFor(options, {
              scheduleEnabled: true,
              runs: action === 'Stop current run' ? [ACTIVE_RUN] : [],
            })
      );
      const alphaCall = deferred<never>();
      hold(alphaCall.promise);
      renderSwitchableWorkspace();
      await userEvent.click(await screen.findByRole('button', { name: action }));
      await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
      await screen.findByTitle('Click to rename');

      await act(async () => {
        alphaCall.reject(new Error('alpha call failed'));
      });

      expect(screen.queryByText('alpha call failed')).toBeNull();
      expect(document.querySelector(`.${styles.errorBanner}`)).toBeNull();
    }
  );

  it.each([
    {
      action: 'Run now',
      hold: (call: Promise<void>) => runWorkspaceNow.mockImplementation(() => call),
    },
    {
      action: 'Pause schedule',
      hold: (call: Promise<void>) => setWorkspaceSchedulePaused.mockImplementation(() => call),
    },
    {
      action: 'Stop current run',
      hold: (call: Promise<void>) =>
        cancelRun.mockImplementation(() => call.then(() => ACTIVE_RUN)),
    },
  ])(
    "keeps a late successful $action from clearing the new workspace's error",
    async ({ action, hold }) => {
      getWorkspaceDetails.mockImplementation(async (workspaceId, options) => {
        if (workspaceId === 'b') throw new Error('beta unavailable');
        return detailsFor(options, {
          scheduleEnabled: true,
          runs: action === 'Stop current run' ? [ACTIVE_RUN] : [],
        });
      });
      const alphaCall = deferred<void>();
      hold(alphaCall.promise);
      renderSwitchableWorkspace();
      await userEvent.click(await screen.findByRole('button', { name: action }));
      await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
      expect(await screen.findByText('beta unavailable')).toBeInTheDocument();

      await act(async () => {
        alphaCall.resolve();
      });

      expect(screen.getByText('beta unavailable')).toBeInTheDocument();
    }
  );

  it("keeps the new workspace's own error when a call from the previous one fails", async () => {
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) => {
      if (workspaceId === 'b') throw new Error('beta unavailable');
      return detailsFor(options, { scheduleEnabled: true });
    });
    const alphaRun = deferred<never>();
    runWorkspaceNow.mockImplementation(() => alphaRun.promise);
    renderSwitchableWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: 'Run now' }));
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    expect(await screen.findByText('beta unavailable')).toBeInTheDocument();

    await act(async () => {
      alphaRun.reject(new Error('alpha run failed'));
    });

    expect(screen.getByText('beta unavailable')).toBeInTheDocument();
    expect(screen.queryByText('alpha run failed')).toBeNull();
  });

  it('still shows a pending Stop on returning to its workspace', async () => {
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      workspaceId === 'b'
        ? detailsFor(options, { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n) })
        : detailsFor(options, { runs: [ACTIVE_RUN] })
    );
    cancelRun.mockImplementation(() => new Promise<never>(() => {}));
    renderSwitchableWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: 'Stop current run' }));
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByText('Beta');
    await userEvent.click(screen.getByRole('button', { name: 'go to alpha' }));
    await screen.findByText('Alpha');

    expect(await screen.findByRole('button', { name: 'Stop current run' })).toBeDisabled();
  });

  it("clears the previous workspace's error banner on switch", async () => {
    getWorkspaceDetails.mockRejectedValueOnce(new Error('backend unavailable'));
    renderSwitchableWorkspace();
    expect(await screen.findByText('backend unavailable')).toBeInTheDocument();

    const releaseBeta = holdBetaDetails(
      detailsFor(
        { includeFiles: true },
        { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n) }
      )
    );
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByText('Loading conversation…');

    expect(screen.queryByText('backend unavailable')).toBeNull();

    await releaseBeta();
  });

  it('ignores a failed details load for the workspace the user already left', async () => {
    const alphaDetails = deferred<WorkspaceDetails>();
    getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
      workspaceId === 'a'
        ? alphaDetails.promise
        : detailsFor(options, { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n) })
    );
    // Hold b's history so b is still hydrating when a's load fails.
    const betaMessages = deferred<AssistantMessagePage>();
    loadSessionMessagesPage.mockImplementation(() => betaMessages.promise);
    renderSwitchableWorkspace();
    await screen.findByText('Loading conversation…');

    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    await screen.findByTitle('Click to rename');
    expect(screen.getByText('Loading conversation…')).toBeInTheDocument();

    await act(async () => {
      alphaDetails.reject(new Error('alpha load failed'));
    });

    expect(screen.queryByText('alpha load failed')).toBeNull();
    // b's first load is still in flight: the placeholder must hold rather
    // than flip to the empty-conversation invite.
    expect(screen.getByText('Loading conversation…')).toBeInTheDocument();
    expect(screen.queryByText('Start a conversation')).toBeNull();

    await act(async () => {
      betaMessages.resolve(messagePage([]));
    });
  });
});

describe('Workspace file preview', () => {
  it('opens a link to an unlisted memory file as a memory, without the delete button', async () => {
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) =>
      path === MEMORY.path
        ? { path, viewer: 'markdown', content: '[notes](notes.md)' }
        : { path, viewer: 'markdown', content: '# Notes' }
    );
    renderWorkspace();

    await userEvent.click(await screen.findByRole('button', { name: /1 memories/ }));
    await userEvent.click(await screen.findByText(MEMORY.name));
    await userEvent.click(await screen.findByRole('link', { name: 'notes' }));

    expect(await screen.findByRole('region', { name: 'Memory: notes.md' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Delete file' })).toBeNull();
  });

  it('opens a workspace file linked from chat in the artifact preview', async () => {
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        {
          ...streamingAssistantMessage('sess-a', 'm1'),
          content: [{ type: 'text', text: 'Run [bisect.sh](/tmp/a/scratch/bisect.sh)' }],
        },
      ])
    );
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({
      path,
      viewer: 'code',
      content: 'echo bisect',
    }));
    renderWorkspace();

    await userEvent.click(await screen.findByRole('link', { name: 'bisect.sh' }));

    expect(await screen.findByRole('region', { name: 'Artifact: bisect.sh' })).toBeInTheDocument();
    expect(readWorkspaceFile.mock.calls.map((call) => call[1])).toContain('scratch/bisect.sh');
    expect(openWorkspaceArtifact).toHaveBeenCalledWith('a', 'scratch/bisect.sh', 'chat');
  });

  it('reloads the open file from disk when its chat link is clicked again', async () => {
    readWorkspaceFile.mockClear();
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        { ...streamingAssistantMessage('sess-a', 'm1'), content: [{ type: 'text', text: 'See [notes](notes.txt)' }] },
      ])
    );
    let disk = 'version one';
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: disk }));
    renderWorkspace();

    await userEvent.click(await screen.findByRole('link', { name: 'notes' }));
    const preview = await screen.findByRole('region', { name: 'Artifact: notes.txt' });
    expect(await within(preview).findByText('version one', { exact: false })).toBeInTheDocument();

    // An agent rewrites the file, keeping its size.
    disk = 'version two';
    await userEvent.click(screen.getByRole('link', { name: 'notes' }));

    expect(await within(preview).findByText('version two', { exact: false })).toBeInTheDocument();
    expect(within(preview).queryByText('version one', { exact: false })).toBeNull();
    expect(screen.getByRole('region', { name: 'Artifact: notes.txt' })).toBe(preview);
    expect(openWorkspaceArtifact.mock.calls).toEqual([
      ['a', 'notes.txt', 'chat'],
      ['a', 'notes.txt', 'chat'],
    ]);
    expect(readWorkspaceFile.mock.calls.filter((call) => call[1] === 'notes.txt')).toHaveLength(2);
  });

  it('reads an unlisted root-relative PNG as an image in the preview', async () => {
    const path = 'artifacts/r116-integrated/07009d1/reopen070.png';
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        { ...streamingAssistantMessage('sess-a', 'm1'), content: [{ type: 'text', text: `[Screenshot](/${path})` }] },
      ])
    );
    const base64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=';
    readWorkspaceFileBase64.mockResolvedValueOnce({ path, mime: 'image/png', base64 });
    renderWorkspace();
    await screen.findByRole('button', { name: /1 memories/ });
    await userEvent.click(await screen.findByRole('link', { name: 'Screenshot' }));

    const panel = await screen.findByRole('region', { name: 'Artifact: reopen070.png' });
    const image = await within(panel).findByRole('button', { name: 'Zoom reopen070.png' });
    expect(image).toHaveAttribute('src', `data:image/png;base64,${base64}`);
    expect(readWorkspaceFileBase64).toHaveBeenCalledWith('a', path);
    expect(readWorkspaceFile.mock.calls.some((call) => call[1] === path)).toBe(false);
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });

  it('leaves a relative PNG opened by the default app out of the preview', async () => {
    const path = 'artifacts/r116-integrated/07009d1/reopen070.png';
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        { ...streamingAssistantMessage('sess-a', 'm1'), content: [{ type: 'text', text: `[Screenshot](${path})` }] },
      ])
    );
    openWorkspaceArtifact.mockResolvedValueOnce('opened');
    readWorkspaceFileBase64.mockClear();
    renderWorkspace();
    await userEvent.click(await screen.findByRole('link', { name: 'Screenshot' }));

    expect(openWorkspaceArtifact.mock.calls).toEqual([['a', path, 'chat']]);
    expect(screen.queryByRole('region', { name: 'Artifact: reopen070.png' })).toBeNull();
    expect(readWorkspaceFileBase64).not.toHaveBeenCalled();
    expect(readWorkspaceFile.mock.calls.some((call) => call[1] === path)).toBe(false);
  });

  it('previews a chat link to a host path outside the workspace, never asking for the default app', async () => {
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        {
          ...streamingAssistantMessage('sess-a', 'm1'),
          content: [{ type: 'text', text: 'Wrote [out.md](/tmp/out.md)' }],
        },
      ])
    );
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'markdown', content: '# Out' }));
    renderWorkspace();
    // The workspace folder (/tmp/a) is known once the panel offers its files.
    await screen.findByRole('button', { name: /1 memories/ });

    await userEvent.click(await screen.findByRole('link', { name: 'out.md' }));

    expect(await screen.findByRole('region', { name: 'Artifact: out.md' })).toBeInTheDocument();
    expect(readWorkspaceFile.mock.calls.map((call) => call[1])).toContain('tmp/out.md');
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });

  it('deletes exactly the file a chat link with encoded whitespace previewed', async () => {
    deleteWorkspacePath.mockClear();
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        {
          ...streamingAssistantMessage('sess-a', 'm1'),
          content: [{ type: 'text', text: 'See [spaced](%20notes.md) next to [plain](notes.md)' }],
        },
      ])
    );
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'markdown', content: '# Notes' }));
    renderWorkspace();

    await userEvent.click(await screen.findByRole('link', { name: 'spaced' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Delete file' }));
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));

    await waitFor(() => expect(deleteWorkspacePath).toHaveBeenCalledTimes(1));
    expect(openWorkspaceArtifact).toHaveBeenCalledWith('a', ' notes.md', 'chat');
    expect(deleteWorkspacePath).toHaveBeenCalledWith('a', ' notes.md', { fileOnly: true });
  });

  it('asks for a file-only delete from the preview even when the read failed', async () => {
    deleteWorkspacePath.mockClear();
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        { ...streamingAssistantMessage('sess-a', 'm1'), content: [{ type: 'text', text: 'See [data](data)' }] },
      ])
    );
    // The default read fails, as it does for a folder.
    renderWorkspace();

    await userEvent.click(await screen.findByRole('link', { name: 'data' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Delete file' }));
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete' }));

    await waitFor(() => expect(deleteWorkspacePath).toHaveBeenCalledTimes(1));
    expect(deleteWorkspacePath).toHaveBeenCalledWith('a', 'data', { fileOnly: true });
  });

  it('keeps an Open in default app request across closing the preview and switching workspace', async () => {
    loadSessionMessagesPage.mockResolvedValue(
      messagePage([
        { ...streamingAssistantMessage('sess-a', 'm1'), content: [{ type: 'text', text: 'See [notes](notes.txt)' }] },
      ])
    );
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: 'notes body' }));
    const answers: Array<{ resolve: (value: 'opened') => void; reject: (reason: string) => void }> = [];
    openWorkspaceArtifact.mockImplementation((_workspaceId, _path, mode) =>
      mode === 'manual' ? new Promise((resolve, reject) => { answers.push({ resolve, reject }); }) : Promise.resolve('preview')
    );
    const manualOpens = () => openWorkspaceArtifact.mock.calls.filter((call) => call[2] === 'manual');
    const reopen = async () => {
      await userEvent.click(await screen.findByRole('link', { name: 'notes' }));
      const preview = await screen.findByRole('region', { name: 'Artifact: notes.txt' });
      await within(preview).findByText('notes body', { exact: false });
      return preview;
    };
    renderSwitchableWorkspace();

    let preview = await reopen();
    await userEvent.click(within(preview).getByRole('button', { name: 'Open in default app' }));
    expect(manualOpens()).toEqual([['a', 'notes.txt', 'manual']]);

    // Closed and opened again, the request is still in flight: no second launch.
    await userEvent.click(within(preview).getByRole('button', { name: 'Close preview' }));
    preview = await reopen();
    const button = within(preview).getByRole('button', { name: 'Open in default app' });
    expect(button).toBeDisabled();
    expect(button).toHaveAttribute('title', 'Opening…');
    await userEvent.click(button);
    expect(manualOpens()).toHaveLength(1);

    // It fails while the preview is closed and another workspace is shown.
    await userEvent.click(within(preview).getByRole('button', { name: 'Close preview' }));
    await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
    expect(await screen.findByText('Beta', { selector: 'h1' })).toBeInTheDocument();
    await act(async () => answers[0]?.reject('No application is associated with this file'));
    expect(screen.queryByText('No application is associated with this file')).toBeNull();

    // Back on the file, the failure shows above its preview.
    await userEvent.click(screen.getByRole('button', { name: 'go to alpha' }));
    preview = await reopen();
    expect(within(preview).getByRole('alert')).toHaveTextContent('No application is associated with this file');

    // A retry is a new launch, and its success clears the failure.
    await userEvent.click(within(preview).getByRole('button', { name: 'Open in default app' }));
    expect(manualOpens()).toHaveLength(2);
    expect(within(preview).queryByRole('alert')).toBeNull();
    await act(async () => answers[1]?.resolve('opened'));
    expect(within(preview).getByRole('button', { name: 'Open in default app' })).toBeEnabled();
    expect(within(preview).queryByRole('alert')).toBeNull();
  });

  it('deletes from the artifacts tree without the file-only restriction', async () => {
    deleteWorkspacePath.mockClear();
    onTestFinished(() => {
      listWorkspaceDir.mockImplementation(async () => []);
    });
    listWorkspaceDir.mockImplementation(async (_workspaceId, path) =>
      path === ''
        ? [
            { path: 'report.md', name: 'report.md', kind: 'file', viewer: 'markdown', size: 1n, updatedAt: 1n, childCount: null },
            { path: 'data', name: 'data', kind: 'directory', viewer: null, size: null, updatedAt: 1n, childCount: 2n },
          ]
        : []
    );
    renderWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: /artifacts/i }));

    await userEvent.click(await screen.findByRole('button', { name: 'Delete report.md' }));
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete report.md' }));
    await userEvent.click(screen.getByRole('button', { name: 'Delete data' }));
    await userEvent.click(screen.getByRole('button', { name: 'Click again to delete data' }));

    await waitFor(() => expect(deleteWorkspacePath).toHaveBeenCalledTimes(2));
    expect(deleteWorkspacePath.mock.calls).toEqual([
      ['a', 'report.md'],
      ['a', 'data'],
    ]);
  });

  it('previews a PDF from the artifacts tree, never launching it, and still opens other documents in their app', async () => {
    const openWorkspacePath = vi.mocked(workspaceClient.openWorkspacePath);
    onTestFinished(() => {
      listWorkspaceDir.mockImplementation(async () => []);
    });
    const file = (name: string, viewer: string) =>
      ({ path: name, name, kind: 'file', viewer, size: 1n, updatedAt: 1n, childCount: null });
    listWorkspaceDir.mockImplementation(async () => [file('program.pdf', 'pdf'), file('notes.docx', 'external')]);
    readWorkspaceFileBase64.mockRejectedValueOnce('unreadable');
    renderWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: /artifacts/i }));

    await userEvent.click(await screen.findByText('program.pdf'));
    const panel = await screen.findByRole('region', { name: 'Artifact: program.pdf' });
    expect(await within(panel).findByRole('alert')).toHaveTextContent('This PDF can’t be shown here. unreadable');
    expect(openWorkspacePath).not.toHaveBeenCalled();
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();

    await userEvent.click(screen.getByText('notes.docx'));
    expect(openWorkspacePath.mock.calls).toEqual([['a', 'notes.docx', 'system']]);
  });

  it('opens a Markdown link rendered and switches between rendered and source', async () => {
    loadSessionMessagesPage.mockResolvedValue(messagePage([{
      ...streamingAssistantMessage('sess-a', 'm1'),
      content: [{ type: 'text', text: 'See [notes](/tmp/a/notes.md)' }],
    }]));
    readWorkspaceFile.mockResolvedValue({
      path: 'notes.md',
      viewer: 'markdown',
      content: '# Notes\nA paragraph',
    });
    renderWorkspace();

    await userEvent.click(await screen.findByRole('link', { name: 'notes' }));
    const panel = await screen.findByRole('region', { name: 'Artifact: notes.md' });
    expect(await within(panel).findByRole('heading', { name: 'Notes' })).toBeInTheDocument();
    expect(within(panel).getByRole('button', { name: 'Rendered' })).toHaveAttribute('aria-pressed', 'true');

    await userEvent.click(within(panel).getByRole('button', { name: 'Source' }));
    expect(within(panel).queryByRole('heading', { name: 'Notes' })).toBeNull();
    expect(within(panel).getByRole('button', { name: 'Source' })).toHaveAttribute('aria-pressed', 'true');

    await userEvent.click(within(panel).getByRole('button', { name: 'Rendered' }));
    expect(within(panel).getByRole('heading', { name: 'Notes' })).toBeInTheDocument();
  });

  it('opens a Markdown line link in source and restores that line after switching views', async () => {
    loadSessionMessagesPage.mockResolvedValue(messagePage([{
      ...streamingAssistantMessage('sess-a', 'm1'),
      content: [{ type: 'text', text: 'See [source notes](/tmp/a/notes.md:2) or [rendered notes](/tmp/a/notes.md)' }],
    }]));
    readWorkspaceFile.mockResolvedValue({
      path: 'notes.md',
      viewer: 'markdown',
      content: '# Notes\nSecond line',
    });
    renderWorkspace();

    await userEvent.click(await screen.findByRole('link', { name: 'source notes' }));
    const panel = await screen.findByRole('region', { name: 'Artifact: notes.md' });
    expect(await within(panel).findByText('Second line')).toBeInTheDocument();
    expect(panel.querySelector('[data-preview-line="2"]')).toHaveClass(previewStyles.targetLine!);
    expect(within(panel).getByRole('button', { name: 'Source' })).toHaveAttribute('aria-pressed', 'true');

    await userEvent.click(within(panel).getByRole('button', { name: 'Rendered' }));
    expect(within(panel).getByRole('heading', { name: 'Notes' })).toBeInTheDocument();
    expect(panel.querySelector('[data-preview-line="2"]')).toBeNull();

    await userEvent.click(within(panel).getByRole('button', { name: 'Source' }));
    expect(panel.querySelector('[data-preview-line="2"]')).toHaveClass(previewStyles.targetLine!);

    await userEvent.click(screen.getByRole('link', { name: 'rendered notes' }));
    expect(within(panel).getByRole('button', { name: 'Rendered' })).toHaveAttribute('aria-pressed', 'true');
    expect(panel.querySelector('[data-preview-line="2"]')).toBeNull();

    await userEvent.click(screen.getByRole('link', { name: 'source notes' }));
    expect(within(panel).getByRole('button', { name: 'Source' })).toHaveAttribute('aria-pressed', 'true');
    // The link reloads the file: the line is marked once the new read lands.
    await waitFor(() => expect(panel.querySelector('[data-preview-line="2"]')).toHaveClass(previewStyles.targetLine!));
  });

  it('resets Markdown to Rendered when a memory is selected again from the list', async () => {
    const otherMemory: WorkspaceFileEntry = {
      ...MEMORY,
      path: '.clai/memory/notes.md',
      relativePath: '.clai/memory/notes.md',
      name: 'notes.md',
    };
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { memories: options.includeFiles ? [MEMORY, otherMemory] : [] })
    );
    readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({
      path,
      viewer: 'markdown',
      content: path === MEMORY.path ? '# Knowledge' : '# Notes',
    }));
    renderWorkspace();

    await userEvent.click(await screen.findByRole('button', { name: /2 memories/ }));
    const drawer = await screen.findByRole('complementary', { name: 'memories drawer' });
    await userEvent.click(within(drawer).getByRole('button', { name: /knowledge\.md/ }));
    const panel = await screen.findByRole('region', { name: 'Memory: knowledge.md' });
    await within(panel).findByRole('heading', { name: 'Knowledge' });
    await userEvent.click(within(panel).getByRole('button', { name: 'Source' }));
    expect(within(panel).getByRole('button', { name: 'Source' })).toHaveAttribute('aria-pressed', 'true');

    await userEvent.click(within(drawer).getByRole('button', { name: /notes\.md/ }));
    await within(panel).findByRole('heading', { name: 'Notes' });
    await userEvent.click(within(drawer).getByRole('button', { name: /knowledge\.md/ }));

    expect(within(panel).getByRole('button', { name: 'Rendered' })).toHaveAttribute('aria-pressed', 'true');
    expect(await within(panel).findByRole('heading', { name: 'Knowledge' })).toBeInTheDocument();
  });

  it('returns to a source line when the same chat link is opened again', async () => {
    loadSessionMessagesPage.mockResolvedValue(messagePage([{
      ...streamingAssistantMessage('sess-a', 'm1'),
      content: [{ type: 'text', text: 'See [report](/tmp/a/report.html:2)' }],
    }]));
    readWorkspaceFile.mockResolvedValue({
      path: 'report.html',
      viewer: 'html',
      content: '<p>first</p>\n<p>second</p>',
    });
    renderWorkspace();

    const link = await screen.findByRole('link', { name: 'report' });
    await userEvent.click(link);
    const panel = await screen.findByRole('region', { name: 'Artifact: report.html' });
    expect(await within(panel).findByText('second')).toBeInTheDocument();
    expect(panel.querySelector('[data-preview-line="2"]')).toBeInTheDocument();

    await userEvent.click(within(panel).getByRole('button', { name: 'Preview' }));
    expect(panel.querySelector('[data-preview-line="2"]')).toBeNull();
    await userEvent.click(link);
    // The repeat activation reads the file again before showing the line.
    await waitFor(() => expect(panel.querySelector('[data-preview-line="2"]')).toBeInTheDocument());
  });

  describe('a chat link to the open file that fails to open again', () => {
    const chatLinks = (text: string) =>
      loadSessionMessagesPage.mockResolvedValue(
        messagePage([{ ...streamingAssistantMessage('sess-a', 'm1'), content: [{ type: 'text', text }] }])
      );
    const openNotes = async () => {
      await userEvent.click(await screen.findByRole('link', { name: 'notes' }));
      const preview = await screen.findByRole('region', { name: 'Artifact: notes.md' });
      await within(preview).findByText('version one', { exact: false });
      return preview;
    };

    it.each([
      ['refused', (open: ReturnType<typeof deferred<'preview'>>) => open.reject('File not found: notes.md'), 'File not found: notes.md'],
      [
        'answered unexpectedly',
        (open: ReturnType<typeof deferred<'preview'>>) => open.resolve('launched' as 'preview'),
        'Unexpected response while opening notes.md.',
      ],
    ])('when %s, closes the stale preview without reading it, and a retry opens it again', async (_label, settle, message) => {
      deleteWorkspacePath.mockClear();
      chatLinks('See [notes](notes.md)');
      let disk = 'version one';
      readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: disk }));
      renderWorkspace();

      const preview = await openNotes();
      await userEvent.click(within(preview).getByRole('button', { name: 'Delete file' }));
      expect(within(preview).getByRole('button', { name: 'Click again to delete' })).toBeInTheDocument();

      // The file goes; its next open is held while the backend checks it.
      const reads = readWorkspaceFile.mock.calls.length;
      const open = deferred<'preview'>();
      openWorkspaceArtifact.mockImplementationOnce(() => open.promise);
      await userEvent.click(screen.getByRole('link', { name: 'notes' }));

      // Delete is disarmed at once, without a read; a click only arms it again.
      expect(within(preview).getByRole('button', { name: 'Delete file' })).toBeInTheDocument();
      await userEvent.click(within(preview).getByRole('button', { name: 'Delete file' }));
      expect(deleteWorkspacePath).not.toHaveBeenCalled();
      expect(readWorkspaceFile.mock.calls).toHaveLength(reads);

      await act(async () => settle(open));
      expect(await screen.findByText(message)).toBeInTheDocument();
      expect(screen.queryByRole('region', { name: 'Artifact: notes.md' })).toBeNull();
      expect(screen.queryByText('version one', { exact: false })).toBeNull();
      expect(readWorkspaceFile.mock.calls).toHaveLength(reads);
      expect(deleteWorkspacePath).not.toHaveBeenCalled();

      // It is back; a retry previews it fresh, with Delete unarmed.
      disk = 'version two';
      await userEvent.click(screen.getByRole('link', { name: 'notes' }));
      const reopened = await screen.findByRole('region', { name: 'Artifact: notes.md' });
      expect(await within(reopened).findByText('version two', { exact: false })).toBeInTheDocument();
      expect(within(reopened).getByRole('button', { name: 'Delete file' })).toBeInTheDocument();
    });

    it("leaves another file's preview alone", async () => {
      chatLinks('See [notes](notes.md) and [other](other.md)');
      readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: `${path} body` }));
      renderWorkspace();

      await userEvent.click(await screen.findByRole('link', { name: 'other' }));
      const preview = await screen.findByRole('region', { name: 'Artifact: other.md' });
      await within(preview).findByText('other.md body', { exact: false });
      openWorkspaceArtifact.mockRejectedValueOnce('File not found: notes.md');
      await userEvent.click(screen.getByRole('link', { name: 'notes' }));

      expect(await screen.findByText('File not found: notes.md')).toBeInTheDocument();
      expect(screen.getByRole('region', { name: 'Artifact: other.md' })).toBe(preview);
      expect(within(preview).getByText('other.md body', { exact: false })).toBeInTheDocument();
    });

    it('leaves the preview the user opened since, even of the same file', async () => {
      chatLinks('See [notes](notes.md)');
      readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({
        path,
        viewer: 'markdown',
        content: 'version one\n\n[again](notes.md)',
      }));
      renderWorkspace();

      const preview = await openNotes();
      const open = deferred<'preview'>();
      openWorkspaceArtifact.mockImplementationOnce(() => open.promise);
      await userEvent.click(screen.getByRole('link', { name: 'notes' }));
      // A link inside the preview opens the file again, without the chat.
      const reads = readWorkspaceFile.mock.calls.length;
      await userEvent.click(within(preview).getByRole('link', { name: 'again' }));
      await waitFor(() => expect(readWorkspaceFile.mock.calls.length).toBeGreaterThan(reads));
      await within(preview).findByText('version one', { exact: false });

      await act(async () => open.reject('File not found: notes.md'));
      expect(await screen.findByText('File not found: notes.md')).toBeInTheDocument();
      expect(screen.getByRole('region', { name: 'Artifact: notes.md' })).toBe(preview);
    });

    describe('while newer chat links were activated', () => {
      const LINKS = 'See [notes](notes.md), [plot](plot.png), [other](other.md) and [up](../plot.png)';
      const REFUSAL = 'Not opening ../plot.png: links from chat cannot use "..".';
      const notesReads = () => readWorkspaceFile.mock.calls.filter((call) => call[1] === 'notes.md').length;
      beforeEach(() => {
        deleteWorkspacePath.mockClear();
        chatLinks(LINKS);
        readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({
          path,
          viewer: 'text',
          content: path === 'notes.md' ? 'version one' : `${path} body`,
        }));
      });

      it.each([
        ['before', true],
        ['after', false],
      ])(
        'closes the stale preview and reports why when a newer link opens in the default app %s the failure',
        async (_label, pngFirst) => {
          renderWorkspace();
          await openNotes();
          const reads = notesReads();
          const notes = deferred<'preview'>();
          const plot = deferred<'opened'>();
          openWorkspaceArtifact.mockImplementationOnce(() => notes.promise).mockImplementationOnce(() => plot.promise);

          await userEvent.click(screen.getByRole('link', { name: 'notes' }));
          await userEvent.click(screen.getByRole('link', { name: 'plot' }));
          if (pngFirst) await act(async () => plot.resolve('opened'));
          await act(async () => notes.reject('File not found: notes.md'));
          if (!pngFirst) await act(async () => plot.resolve('opened'));

          expect(await screen.findByText('File not found: notes.md')).toBeInTheDocument();
          expect(screen.queryByRole('region', { name: 'Artifact: notes.md' })).toBeNull();
          expect(notesReads()).toBe(reads);
          expect(deleteWorkspacePath).not.toHaveBeenCalled();
          expect(openWorkspaceArtifact.mock.calls.filter((call) => call[1] === 'plot.png')).toHaveLength(1);
        }
      );

      it('refreshes the previewed file and still opens a newer link whose answer was pending', async () => {
        renderWorkspace();
        await openNotes();
        const reads = notesReads();
        const notes = deferred<'preview'>();
        const other = deferred<'preview'>();
        openWorkspaceArtifact.mockImplementationOnce(() => notes.promise).mockImplementationOnce(() => other.promise);

        await userEvent.click(screen.getByRole('link', { name: 'notes' }));
        await userEvent.click(screen.getByRole('link', { name: 'other' }));
        await act(async () => notes.resolve('preview'));
        await waitFor(() => expect(notesReads()).toBe(reads + 1));

        await act(async () => other.resolve('preview'));
        const preview = await screen.findByRole('region', { name: 'Artifact: other.md' });
        expect(await within(preview).findByText('other.md body', { exact: false })).toBeInTheDocument();
      });

      it.each([
        ['before', 'before', true, true],
        ['before', 'after', true, false],
        ['after', 'before', false, true],
        ['after', 'after', false, false],
        ['before', 'a failure alone', true, null],
        ['after', 'a failure alone', false, null],
      ] as const)(
        'refreshes the previewed file on every overlap without remounting: a newer link opens in the default app %s it, then %s',
        async (_first, _second, firstPngFirst, secondPngFirst) => {
          chatLinks('See [notes](notes.md), [notes at 2](/tmp/a/notes.md:2) and [plot](plot.png)');
          let disk = 'version one';
          readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({
            path,
            viewer: 'markdown',
            content: `${disk}\nsecond line`,
          }));
          renderWorkspace();
          await openNotes();
          const region = { name: 'Artifact: notes.md' };
          const dispatches = openWorkspaceArtifact.mock.calls.length;
          // Arms Delete, then activates the chat link to the previewed file,
          // which disarms it at once and reads nothing before the answer.
          const activate = async (name: string, version: string) => {
            const preview = screen.getByRole('region', region);
            await userEvent.click(within(preview).getByRole('button', { name: 'Delete file' }));
            expect(within(preview).getByRole('button', { name: 'Click again to delete' })).toBeInTheDocument();
            disk = version;
            const reads = notesReads();
            await userEvent.click(screen.getByRole('link', { name }));
            expect(within(preview).getByRole('button', { name: 'Delete file' })).toBeInTheDocument();
            expect(notesReads()).toBe(reads);
            return reads;
          };
          const overlap = async (name: string, pngFirst: boolean, version: string) => {
            const notes = deferred<'preview'>();
            const plot = deferred<'opened'>();
            openWorkspaceArtifact.mockImplementationOnce(() => notes.promise).mockImplementationOnce(() => plot.promise);
            const reads = await activate(name, version);
            await userEvent.click(screen.getByRole('link', { name: 'plot' }));
            if (pngFirst) await act(async () => plot.resolve('opened'));
            await act(async () => notes.resolve('preview'));
            if (!pngFirst) await act(async () => plot.resolve('opened'));

            const preview = screen.getByRole('region', region);
            await waitFor(() => expect(preview).toHaveTextContent(version));
            expect(notesReads()).toBe(reads + 1);
            expect(within(preview).getByRole('button', { name: 'Delete file' })).toBeInTheDocument();
            expect(screen.queryByRole('alert')).toBeNull();
            return preview;
          };

          // The first overlap reloads at the linked line.
          const first = await overlap('notes at 2', firstPngFirst, 'version two');
          expect(within(first).getByRole('button', { name: 'Source' })).toHaveAttribute('aria-pressed', 'true');
          await waitFor(() => expect(first.querySelector('[data-preview-line="2"]')).toHaveClass(previewStyles.targetLine!));

          if (secondPngFirst === null) {
            // The file goes; the next open of it fails on its own.
            const open = deferred<'preview'>();
            openWorkspaceArtifact.mockImplementationOnce(() => open.promise);
            const reads = await activate('notes', 'version one');
            await act(async () => open.reject('File not found: notes.md'));

            expect(await screen.findByText('File not found: notes.md')).toBeInTheDocument();
            expect(screen.queryByRole('region', region)).toBeNull();
            expect(screen.queryByText('version two', { exact: false })).toBeNull();
            expect(notesReads()).toBe(reads);
          } else {
            // The second reloads again, at the line its link names: none.
            const second = await overlap('notes', secondPngFirst, 'version three');
            expect(second).not.toHaveTextContent('version two');
            expect(within(second).getByRole('button', { name: 'Rendered' })).toHaveAttribute('aria-pressed', 'true');
            expect(second.querySelector('[data-preview-line]')).toBeNull();
          }

          // One dispatch per activation, and the image is never read.
          expect(openWorkspaceArtifact.mock.calls.slice(dispatches)).toEqual([
            ['a', 'notes.md', 'chat'],
            ['a', 'plot.png', 'chat'],
            ['a', 'notes.md', 'chat'],
            ...(secondPngFirst === null ? [] : [['a', 'plot.png', 'chat']]),
          ]);
          expect(readWorkspaceFile.mock.calls.some((call) => call[1] === 'plot.png')).toBe(false);
          expect(deleteWorkspacePath).not.toHaveBeenCalled();
        }
      );

      it.each([
        ['a link clicked in the HTML preview, then the answer', 'link-answer'],
        ['the answer, then a link clicked in the HTML preview', 'answer-link'],
        ['the answer handled, then a link clicked in the HTML preview', 'handled-link'],
      ] as const)(
        'keeps a navigation from the HTML preview that the view does not show yet when an older chat link answers: %s',
        async (_label, order) => {
          chatLinks('See [start](report.html) and [older](older.md)');
          readWorkspaceFile.mockImplementation(async (_workspaceId, path) =>
            path === 'report.html'
              ? { path, viewer: 'html', content: '<a href="next.md">next</a>' }
              : { path, viewer: 'text', content: `${path} body` }
          );
          const earlierReads = readWorkspaceFile.mock.calls.length;
          const reads = () => readWorkspaceFile.mock.calls.slice(earlierReads).map((call) => call[1]);
          renderWorkspace();
          await userEvent.click(await screen.findByRole('link', { name: 'start' }));
          const frame = await screen.findByTitle<HTMLIFrameElement>('report.html preview');
          const source = frame.contentWindow;
          expect(source).not.toBeNull();
          const older = deferred<'preview'>();
          openWorkspaceArtifact.mockImplementationOnce(() => older.promise);
          await userEvent.click(screen.getByRole('link', { name: 'older' }));
          // What the frame's injected script posts when its link is clicked.
          const clickNext = () =>
            window.dispatchEvent(
              new MessageEvent('message', { source, data: { type: 'clai-html-preview-open-artifact', href: 'next.md' } })
            );

          // Both changes are queued before React renders either, as when the
          // answer lands between the frame's message and the next render.
          // Awaiting the open's own promise runs after the page's handler.
          await act(async () => {
            if (order === 'link-answer') clickNext();
            older.resolve('preview');
            if (order === 'answer-link') clickNext();
            await older.promise;
            if (order === 'handled-link') clickNext();
          });

          const preview = await screen.findByRole('region', { name: 'Artifact: next.md' });
          expect(await within(preview).findByText('next.md body', { exact: false })).toBeVisible();
          expect(reads().at(-1)).toBe('next.md');
          expect(reads()).not.toContain('older.md');
          expect(screen.queryByRole('region', { name: 'Artifact: older.md' })).toBeNull();
          expect(openWorkspaceArtifact.mock.calls).toEqual([
            ['a', 'report.html', 'chat'],
            ['a', 'older.md', 'chat'],
          ]);
          expect(screen.queryByRole('alert')).toBeNull();
        }
      );

      it('does not refresh the previewed file once a newer link previewed another', async () => {
        renderWorkspace();
        await openNotes();
        const reads = notesReads();
        const notes = deferred<'preview'>();
        openWorkspaceArtifact.mockImplementationOnce(() => notes.promise).mockResolvedValueOnce('preview');

        await userEvent.click(screen.getByRole('link', { name: 'notes' }));
        await userEvent.click(screen.getByRole('link', { name: 'other' }));
        const preview = await screen.findByRole('region', { name: 'Artifact: other.md' });
        await within(preview).findByText('other.md body', { exact: false });
        await act(async () => notes.resolve('preview'));

        expect(screen.getByRole('region', { name: 'Artifact: other.md' })).toBe(preview);
        expect(screen.queryByRole('region', { name: 'Artifact: notes.md' })).toBeNull();
        expect(notesReads()).toBe(reads);
      });

      it.each([
        ['before', true],
        ['after', false],
      ])(
        'reports an earlier failed launch when a newer link opens in the default app %s it',
        async (_label, pngFirst) => {
          chatLinks(`${LINKS} and [report](report.pdf)`);
          renderWorkspace();
          const report = deferred<'opened'>();
          const plot = deferred<'opened'>();
          openWorkspaceArtifact.mockImplementationOnce(() => report.promise).mockImplementationOnce(() => plot.promise);

          await userEvent.click(await screen.findByRole('link', { name: 'report' }));
          await userEvent.click(screen.getByRole('link', { name: 'plot' }));
          if (pngFirst) await act(async () => plot.resolve('opened'));
          await act(async () => report.reject('No application is associated with report.pdf'));
          if (!pngFirst) await act(async () => plot.resolve('opened'));

          expect(await screen.findByText('No application is associated with report.pdf')).toBeInTheDocument();
          expect(openWorkspaceArtifact.mock.calls).toEqual([
            ['a', 'report.pdf', 'chat'],
            ['a', 'plot.png', 'chat'],
          ]);
        }
      );

      it.each([
        ['failed to open', false, 'plot', 'No application is associated with plot.png'],
        ['failed to open', true, 'plot', 'No application is associated with plot.png'],
        ['was refused', false, 'up', REFUSAL],
        ['was refused', true, 'up', REFUSAL],
      ])(
        'closes the stale preview but leaves the banner as it was once a newer link %s (dismissed: %s)',
        async (_label, dismissed, newer, message) => {
          renderWorkspace();
          await openNotes();
          const reads = notesReads();
          const notes = deferred<'preview'>();
          openWorkspaceArtifact.mockImplementationOnce(() => notes.promise);
          if (newer === 'plot') openWorkspaceArtifact.mockRejectedValueOnce(message);

          await userEvent.click(screen.getByRole('link', { name: 'notes' }));
          await userEvent.click(screen.getByRole('link', { name: newer }));
          expect(await screen.findByText(message)).toBeInTheDocument();
          if (dismissed) await userEvent.click(screen.getByRole('button', { name: 'Dismiss file error' }));

          await act(async () => notes.reject('File not found: notes.md'));
          expect(screen.queryByRole('region', { name: 'Artifact: notes.md' })).toBeNull();
          expect(screen.queryByText('File not found: notes.md')).toBeNull();
          if (dismissed) expect(screen.queryByRole('button', { name: 'Dismiss file error' })).toBeNull();
          else expect(screen.getByText(message)).toBeInTheDocument();
          expect(notesReads()).toBe(reads);
          expect(deleteWorkspacePath).not.toHaveBeenCalled();
        }
      );

      it.each([
        ['opens a file', 'opened'],
        ['fails', 'failed'],
        ['is refused', 'refused'],
      ])(
        'keeps a late failure for its own workspace after a link in another workspace %s',
        async (_label, beta) => {
          getWorkspaceDetails.mockImplementation(async (workspaceId, options) =>
            workspaceId === 'b'
              ? detailsFor(options, { workspaceId: 'b', title: 'Beta', session: sessionFor('b', 10n) })
              : detailsFor(options)
          );
          // Each workspace's own chat carries the links.
          loadSessionMessagesPage.mockImplementation(async ({ sessionId }) =>
            messagePage([
              {
                ...streamingAssistantMessage(sessionId, 'm1'),
                content: [{ type: 'text', text: `${LINKS} and [report](report.pdf)` }],
              },
            ])
          );
          const report = deferred<'opened'>();
          openWorkspaceArtifact.mockImplementationOnce(() => report.promise);
          if (beta === 'opened') openWorkspaceArtifact.mockResolvedValueOnce('opened');
          if (beta === 'failed') openWorkspaceArtifact.mockRejectedValueOnce('beta failed');
          const betaError = beta === 'failed' ? 'beta failed' : beta === 'refused' ? REFUSAL : null;
          const alphaError = 'No application is associated with report.pdf';
          renderSwitchableWorkspace();

          await userEvent.click(await screen.findByRole('link', { name: 'report' }));
          await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
          expect(await screen.findByText('Beta', { selector: 'h1' })).toBeInTheDocument();
          await userEvent.click(await screen.findByRole('link', { name: beta === 'refused' ? 'up' : 'plot' }));
          if (betaError) expect(await screen.findByText(betaError)).toBeInTheDocument();
          expect(openWorkspaceArtifact.mock.calls).toEqual([
            ['a', 'report.pdf', 'chat'],
            ...(beta === 'refused' ? [] : [['b', 'plot.png', 'chat']]),
          ]);

          // It lands on its own workspace's banner, not on the one shown.
          await act(async () => report.reject(alphaError));
          expect(screen.queryByText(alphaError)).toBeNull();
          if (betaError) expect(screen.getByText(betaError)).toBeInTheDocument();

          await userEvent.click(screen.getByRole('button', { name: 'go to alpha' }));
          expect(await screen.findByText(alphaError)).toBeInTheDocument();
          if (betaError) expect(screen.queryByText(betaError)).toBeNull();
        }
      );

      it('closes the stale preview and still opens a newer link whose answer was pending', async () => {
        renderWorkspace();
        await openNotes();
        const reads = notesReads();
        const notes = deferred<'preview'>();
        const other = deferred<'preview'>();
        openWorkspaceArtifact.mockImplementationOnce(() => notes.promise).mockImplementationOnce(() => other.promise);

        await userEvent.click(screen.getByRole('link', { name: 'notes' }));
        await userEvent.click(screen.getByRole('link', { name: 'other' }));
        await act(async () => notes.reject('File not found: notes.md'));
        expect(await screen.findByText('File not found: notes.md')).toBeInTheDocument();
        expect(screen.queryByRole('region', { name: 'Artifact: notes.md' })).toBeNull();

        await act(async () => other.resolve('preview'));
        const preview = await screen.findByRole('region', { name: 'Artifact: other.md' });
        expect(await within(preview).findByText('other.md body', { exact: false })).toBeInTheDocument();
        expect(screen.getByText('File not found: notes.md')).toBeInTheDocument();
        expect(notesReads()).toBe(reads);
      });

      it('does not open a newer pending link once the user moved on after the stale preview closed', async () => {
        renderWorkspace();
        await openNotes();
        const notes = deferred<'preview'>();
        const other = deferred<'preview'>();
        openWorkspaceArtifact.mockImplementationOnce(() => notes.promise).mockImplementationOnce(() => other.promise);

        await userEvent.click(screen.getByRole('link', { name: 'notes' }));
        await userEvent.click(screen.getByRole('link', { name: 'other' }));
        await act(async () => notes.reject('File not found: notes.md'));
        expect(screen.queryByRole('region', { name: 'Artifact: notes.md' })).toBeNull();
        await userEvent.click(screen.getByRole('button', { name: /artifacts/ }));

        await act(async () => other.resolve('preview'));
        expect(screen.queryByRole('region', { name: 'Artifact: other.md' })).toBeNull();
        expect(readWorkspaceFile.mock.calls.map((call) => call[1])).not.toContain('other.md');
      });
    });

    it('leaves the preview shown after leaving the workspace and coming back', async () => {
      chatLinks('See [notes](notes.md)');
      readWorkspaceFile.mockImplementation(async (_workspaceId, path) => ({ path, viewer: 'text', content: 'version one' }));
      renderSwitchableWorkspace();

      await openNotes();
      const open = deferred<'preview'>();
      openWorkspaceArtifact.mockImplementationOnce(() => open.promise);
      await userEvent.click(screen.getByRole('link', { name: 'notes' }));
      await userEvent.click(screen.getByRole('button', { name: 'go to beta' }));
      expect(await screen.findByText('Beta', { selector: 'h1' })).toBeInTheDocument();
      await userEvent.click(screen.getByRole('button', { name: 'go to alpha' }));
      // Shown again, the preview read the file again.
      const preview = await screen.findByRole('region', { name: 'Artifact: notes.md' });
      await within(preview).findByText('version one', { exact: false });

      await act(async () => open.reject('File not found: notes.md'));
      expect(await screen.findByText('File not found: notes.md')).toBeInTheDocument();
      expect(screen.getByRole('region', { name: 'Artifact: notes.md' })).toBe(preview);
    });
  });

  describe('the file error banner', () => {
    beforeEach(() => {
      loadSessionMessagesPage.mockResolvedValue(
        messagePage([
          {
            ...streamingAssistantMessage('sess-a', 'm1'),
            content: [{ type: 'text', text: 'See [first](first.md) and [second](second.md)' }],
          },
        ])
      );
    });

    it.each([
      ['refused', (open: ReturnType<typeof deferred<'preview'>>) => open.reject('first failed')],
      ['answered unexpectedly', (open: ReturnType<typeof deferred<'preview'>>) => open.resolve('launched' as 'preview')],
    ])('keeps a newer failure when an older open is %s later', async (_label, settle) => {
      renderWorkspace();
      const first = deferred<'preview'>();
      openWorkspaceArtifact.mockImplementationOnce(() => first.promise);
      openWorkspaceArtifact.mockRejectedValueOnce('second failed');

      await userEvent.click(await screen.findByRole('link', { name: 'first' }));
      await userEvent.click(screen.getByRole('link', { name: 'second' }));
      expect(await screen.findByText('second failed')).toBeInTheDocument();

      await act(async () => settle(first));
      expect(screen.getByText('second failed')).toBeInTheDocument();
      expect(screen.queryByText('first failed')).toBeNull();
      expect(screen.queryByText('Unexpected response while opening first.md.')).toBeNull();
    });

    it('does not come back for an older failure once the newer one was dismissed', async () => {
      renderWorkspace();
      const first = deferred<'preview'>();
      openWorkspaceArtifact.mockImplementationOnce(() => first.promise);
      openWorkspaceArtifact.mockRejectedValueOnce('second failed');

      await userEvent.click(await screen.findByRole('link', { name: 'first' }));
      await userEvent.click(screen.getByRole('link', { name: 'second' }));
      await screen.findByText('second failed');
      await userEvent.click(screen.getByRole('button', { name: 'Dismiss file error' }));

      await act(async () => first.reject('first failed'));
      expect(screen.queryByRole('button', { name: 'Dismiss file error' })).toBeNull();
      expect(screen.queryByText('first failed')).toBeNull();
    });
  });
});

const workspaceWithComposer = (composerKey: string | null = 'composer', showWorkspace = true) => (
  <WindowUiProvider><MemoryRouter initialEntries={['/workspace/a']}>
    <Routes>
      <Route element={<FleetOutlet />}>
        <Route path="/workspace/:workspaceId" element={showWorkspace ? <Workspace /> : null} />
      </Route>
    </Routes>
    {composerKey && <TerminalEmulator key={composerKey} onSendToChat={vi.fn(async () => ({}))} />}
  </MemoryRouter></WindowUiProvider>
);

describe('Workspace composer geometry', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  // jsdom has no layout: give the conversation column a 360px pane at x=100
  // and the card its 420px floor, slid left so its right edge meets the
  // pane's, as .chatFirstContent lays it out when the pane is that narrow.
  const rectOf = (left: number, width: number) =>
    ({ left, right: left + width, width, top: 0, bottom: 500, height: 500, x: left, y: 0 }) as DOMRect;

  it('keeps the published chat width inside a pane narrower than the 420px floor', async () => {
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        disconnect() {}
      }
    );
    vi.spyOn(Element.prototype, 'getBoundingClientRect').mockImplementation(function (this: Element) {
      if (this.matches(`.${styles.workspaceMain}`)) return rectOf(100, 360);
      if (this.matches(`.${styles.chatFirstContent}`)) return rectOf(40, 420);
      return rectOf(0, 0);
    });
    const view = render(workspaceWithComposer());
    const composer = view.container.querySelector<HTMLDivElement>(`.${terminalStyles.terminal}`)!;
    await waitFor(() => expect(composer.style.getPropertyValue('--chat-card-width')).toBe('360px'));
    expect(composer.style.getPropertyValue('--chat-card-center')).toBe('280px');
    expect(document.documentElement.style.getPropertyValue('--chat-card-width')).toBe('');
    expect(document.documentElement.style.getPropertyValue('--chat-card-center')).toBe('');

    view.rerender(workspaceWithComposer('composer', false));
    expect(composer.style.getPropertyValue('--chat-card-width')).toBe('');
    expect(composer.style.getPropertyValue('--chat-card-center')).toBe('');
  });

  it('floors the published chat width at 420px when the visible strip is narrower', async () => {
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        disconnect() {}
      }
    );
    // A 700px pane at x=100 with the drawer open beside the card: the card
    // keeps its 420px and slides left, so only 340px of it is in the pane.
    vi.spyOn(Element.prototype, 'getBoundingClientRect').mockImplementation(function (this: Element) {
      if (this.matches(`.${styles.workspaceMain}`)) return rectOf(100, 700);
      if (this.matches(`.${styles.chatFirstContent}`)) return rectOf(20, 420);
      return rectOf(0, 0);
    });
    const view = render(workspaceWithComposer(null));
    await screen.findByRole('button', { name: /artifacts/ });
    for (const key of ['first', 'replacement']) {
      view.rerender(workspaceWithComposer(key));
      const composer = view.container.querySelector<HTMLDivElement>(`.${terminalStyles.terminal}`)!;
      expect(composer.style.getPropertyValue('--chat-card-width')).toBe('420px');
      expect(composer.style.getPropertyValue('--chat-card-center')).toBe('310px');
    }
  });
});

describe('Workspace task transcript', () => {
  it('follows the polled task status after the panel opened', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const running: WorkspaceTaskResponse = {
      ...FAILED_TASK,
      status: 'running',
      error: null,
      completedAt: null,
      sessionId: 'sess-task-a',
    };
    let task = running;
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { tasks: [task] })
    );
    renderWorkspace();

    await userEvent.click(await screen.findByRole('button', { name: /1 tasks/ }));
    await userEvent.click(
      await screen.findByRole('button', { name: `Open the log of "${running.title}"` })
    );
    const panel = await screen.findByRole('region', { name: `Transcript for ${running.title}` });
    expect(panel).toHaveTextContent('Running');

    task = { ...running, status: 'completed', completedAt: 2n, updatedAt: 2n };
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    await waitFor(() => expect(panel).toHaveTextContent('Completed'));
    expect(panel).not.toHaveTextContent('Running');
  });

  it('opens a file clicked while the routed task was loading', async () => {
    const task = deferred<WorkspaceTaskResponse>();
    const file = deferred<'preview'>();
    vi.mocked(workspaceClient.getWorkspaceTask).mockReturnValueOnce(task.promise);
    openWorkspaceArtifact.mockReturnValueOnce(file.promise);
    readWorkspaceFile.mockResolvedValue({ path: 'notes.md', viewer: 'text', content: 'Notes' });
    loadSessionMessagesPage.mockResolvedValue(messagePage([
      { ...streamingAssistantMessage('sess-a', 'm1'), content: [{ type: 'text', text: '[notes](notes.md)' }] },
    ]));
    render(
      <MemoryRouter initialEntries={[{ pathname: '/workspace/a', state: { openTaskId: FAILED_TASK.id } }]}>
        <Routes>
          <Route path="/workspace/:workspaceId" element={<Workspace />} />
        </Routes>
      </MemoryRouter>
    );
    await userEvent.click(await screen.findByRole('link', { name: 'notes' }));
    await act(async () => task.resolve(FAILED_TASK));
    await screen.findByRole('region', { name: `Transcript for ${FAILED_TASK.title}` });
    await act(async () => file.resolve('preview'));
    await screen.findByRole('region', { name: 'Artifact: notes.md' });
  });

  it('opens the task a route arrives with', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { tasks: [FAILED_TASK] })
    );
    vi.mocked(workspaceClient.getWorkspaceTask).mockResolvedValueOnce(FAILED_TASK);
    render(
      <MemoryRouter initialEntries={[{ pathname: '/workspace/a', state: { openTaskId: FAILED_TASK.id } }]}>
        <Routes>
          <Route path="/workspace/:workspaceId" element={<Workspace />} />
        </Routes>
      </MemoryRouter>
    );
    await screen.findByRole('region', { name: `Transcript for ${FAILED_TASK.title}` });
  });
});

const AssistantEvents = () => {
  useAssistantEvents();
  return null;
};

describe('Workspace task store', () => {
  const RUNNING: WorkspaceTaskResponse = {
    ...FAILED_TASK,
    status: 'running',
    error: null,
    completedAt: null,
    sessionId: 'sess-task-a',
  };

  beforeEach(() => eventHandlers.clear());

  it('open panel status follows event without poll', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { tasks: [RUNNING] })
    );
    render(
      <MemoryRouter initialEntries={['/workspace/a']}>
        <AssistantEvents />
        <Routes>
          <Route path="/workspace/:workspaceId" element={<Workspace />} />
        </Routes>
      </MemoryRouter>
    );

    await userEvent.click(await screen.findByRole('button', { name: /1 tasks/ }));
    await userEvent.click(
      await screen.findByRole('button', { name: `Open the log of "${RUNNING.title}"` })
    );
    const panel = await screen.findByRole('region', { name: `Transcript for ${RUNNING.title}` });
    expect(panel).toHaveTextContent('Running');
    const polls = getWorkspaceDetails.mock.calls.length;

    act(() => {
      for (const handler of eventHandlers.get('assistant://event') ?? []) {
        handler({
          payload: {
            sessionId: 'sess-task-a',
            runId: null,
            workspaceId: 'a',
            timestamp: 0,
            event: {
              type: 'task_updated',
              payload: { task: { ...RUNNING, status: 'completed', updatedAt: 2n } },
            },
          },
        });
      }
    });

    expect(panel).toHaveTextContent('Completed');
    expect(getWorkspaceDetails.mock.calls.length).toBe(polls);
  });

  it('shows a request to another workspace and its result as their events arrive', async () => {
    render(
      <MemoryRouter initialEntries={['/workspace/a']}>
        <AssistantEvents />
        <Routes>
          <Route element={<FleetOutlet />}>
            <Route path="/workspace/:workspaceId" element={<Workspace />} />
          </Route>
        </Routes>
      </MemoryRouter>
    );
    await waitFor(() => expect(useAssistantStore.getState().sessions['sess-a']).toBeDefined());

    const emit = (event: unknown) => act(() => {
      for (const handler of eventHandlers.get('assistant://event') ?? []) {
        handler({ payload: { sessionId: 'sess-a', runId: 'run-1', workspaceId: 'a', timestamp: 0, event } });
      }
    });
    const call = {
      id: 'tc-1',
      runId: 'run-1',
      sessionId: 'sess-a',
      toolName: 'workspace_sendRequest',
      params: { message: 'Review PR #231.' },
      status: 'running',
      result: null,
      error: null,
      startedAt: 1n,
      completedAt: null,
      hasFullResult: false,
      hasFullInput: true,
    };
    emit({
      type: 'message_created',
      payload: {
        message: {
          ...streamingAssistantMessage('sess-a', 'm1'),
          content: [{ type: 'tool_use', tool_call_id: 'tc-1', tool_name: 'workspace_sendRequest', arguments: {} }],
          orderKey: 1n,
        },
      },
    });
    emit({ type: 'tool_call_started', payload: { tool_call: call } });
    expect(await screen.findByText('Review PR #231.')).toBeInTheDocument();
    expect(screen.queryByText('Message to')).toBeNull();

    emit({
      type: 'tool_call_completed',
      payload: { tool_call: { ...call, status: 'completed', completedAt: 2n, result: { ok: true, workspaceId: 'b', task: { id: 'task-9' } } } },
    });
    expect(screen.getByText('Message to').parentElement).toHaveTextContent('Message to Beta');

    emit({
      type: 'message_created',
      payload: {
        message: {
          ...userMessage('sess-a', 'm2', 'Two findings.'),
          orderKey: 2n,
          origin: {
            kind: 'workspace_task',
            workspaceId: 'b',
            workspaceTitle: 'Beta',
            taskId: 'task-9',
            title: 'Review PR',
            cycleNo: 1n,
            status: 'completed',
          },
        },
      },
    });
    expect(await screen.findByRole('article', { name: 'Result from Beta: Review PR, Completed' })).toBeInTheDocument();
  });

  it('first details load shows restart-stopped task without event', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { tasks: [{ ...RUNNING, status: 'stopped' }] })
    );
    renderWorkspace();

    await userEvent.click(await screen.findByRole('button', { name: /1 tasks/ }));
    expect(await screen.findByText('Stopped')).toBeInTheDocument();
    expect(useTaskStore.getState().tasks.a?.[RUNNING.id]?.status).toBe('stopped');
  });
});

describe('Workspace nested task logs', () => {
  const PARENT: WorkspaceTaskResponse = {
    ...FAILED_TASK,
    id: 'task-parent',
    title: 'Review PR',
    status: 'running',
    error: null,
    sessionId: 'sess-parent',
  };
  const CHILD: WorkspaceTaskResponse = {
    ...PARENT,
    id: 'task-child',
    title: 'Fix parse',
    status: 'completed',
    sessionId: 'sess-child',
    parentTaskId: PARENT.id,
    depth: 1n,
  };
  const childResult: AssistantMessage = {
    id: 'result-1',
    sessionId: 'sess-parent',
    role: 'user',
    content: [{ type: 'text', text: 'parse() fixed' }],
    createdAt: 1n,
    orderKey: 0n,
    providerMetadata: null,
    origin: {
      kind: 'task',
      taskId: CHILD.id,
      agent: { workspaceAgentId: 'wa-1', displayName: 'Helper', isDefault: false },
      title: CHILD.title,
      cycleNo: 1n,
      status: 'completed',
    },
  };
  const seedLog = (sessionId: string, messages: AssistantMessage[]) =>
    useAssistantStore.setState((state) => ({
      sessions: {
        ...state.sessions,
        [sessionId]: { messages, toolCalls: [], isStreaming: false },
      },
    }) as never);

  it('nested card in task log opens child and back returns', async () => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, { tasks: [PARENT, CHILD] })
    );
    seedLog('sess-parent', [childResult]);
    seedLog('sess-child', [
      {
        id: 'child-1',
        sessionId: 'sess-child',
        role: 'assistant',
        content: [{ type: 'text', text: 'child log' }],
        createdAt: 1n,
        orderKey: 0n,
        providerMetadata: null,
        origin: { kind: 'user' },
      },
    ]);
    renderWorkspace();

    await userEvent.click(await screen.findByRole('button', { name: /2 tasks/ }));
    await userEvent.click(
      await screen.findByRole('button', { name: `Open the log of "${PARENT.title}"` })
    );
    const parentLog = await screen.findByRole('region', { name: `Transcript for ${PARENT.title}` });
    expect(screen.queryByRole('button', { name: 'Back' })).toBeNull();

    await userEvent.click(within(parentLog).getByRole('button', { name: `Result from Helper: ${CHILD.title}, Completed` }));
    const childLog = await screen.findByRole('region', { name: `Transcript for ${CHILD.title}` });
    expect(childLog).toHaveTextContent('child log');
    expect(
      within(childLog).getByRole('navigation', { name: 'Task ancestry' })
    ).toHaveTextContent(PARENT.title);

    await userEvent.click(within(childLog).getByRole('button', { name: 'Back' }));
    const returnedLog = await screen.findByRole('region', { name: `Transcript for ${PARENT.title}` });
    expect(
      within(returnedLog).getByRole('button', { name: `Result from Helper: ${CHILD.title}, Completed` })
    ).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Back' })).toBeNull();
  });


});

describe('Workspace older tasks', () => {
  const NEWEST: WorkspaceTaskResponse = { ...FAILED_TASK, updatedAt: 5n };
  const PARENT: WorkspaceTaskResponse = {
    ...FAILED_TASK,
    id: 'task-parent',
    title: 'Review PR',
    status: 'completed',
    error: null,
    sessionId: 'sess-parent',
    updatedAt: 3n,
  };
  const CHILD: WorkspaceTaskResponse = {
    ...PARENT,
    id: 'task-child',
    title: 'Fix parse',
    sessionId: 'sess-child',
    parentTaskId: PARENT.id,
    depth: 1n,
    updatedAt: 4n,
  };

  const loadOlder = async (older: WorkspaceTaskResponse[]) => {
    getWorkspaceDetails.mockImplementation(async (_workspaceId, options) =>
      detailsFor(options, {
        tasks: [NEWEST],
        taskTotal: 3n,
        assignedAgents: [
          { id: 'wa-1', agentDefinitionId: 'agent-1', displayName: 'Helper', workspaceId: 'a', enabled: true, isDefault: false, agentName: null, agentDescription: null, avatar: null } as WorkspaceAgentResponse,
        ],
      })
    );
    vi.mocked(workspaceClient.getWorkspaceTasksBefore).mockResolvedValueOnce(older);
    renderWorkspace();
    await userEvent.click(await screen.findByRole('button', { name: /3 tasks/ }));
    await userEvent.click(await screen.findByRole('button', { name: 'Load older tasks' }));
    return screen.findByRole('button', { name: 'Open the log of "Fix parse"' });
  };

  it('lists the older tasks the button loads, and leaves them out of the crew', async () => {
    await loadOlder([{ ...CHILD, status: 'running' }, PARENT]);

    await userEvent.click(screen.getByRole('button', { name: /1 agents/ }));
    const drawer = await screen.findByRole('complementary', { name: 'agents drawer' });
    expect(within(drawer).getByText('Helper')).toBeInTheDocument();
    expect(within(drawer).queryByText('1 task running')).toBeNull();
  });

  it('opens an older task as listed, not as an earlier visit left it', async () => {
    useTaskStore.getState().upsertTask({ ...CHILD, status: 'running', updatedAt: 2n });
    await userEvent.click(await loadOlder([CHILD, PARENT]));

    const log = await screen.findByRole('region', { name: 'Transcript for Fix parse' });
    expect(log).toHaveTextContent('Completed');
    expect(within(log).queryByRole('button', { name: 'Stop task Fix parse' })).toBeNull();
  });

  it("opens an older subtask under its parent's link", async () => {
    await userEvent.click(await loadOlder([CHILD, PARENT]));

    const trail = await screen.findByRole('navigation', { name: 'Task ancestry' });
    expect(within(trail).getByRole('button', { name: 'Review PR' })).toBeInTheDocument();
  });
});

describe('Ctrl/Cmd+Shift+A', () => {
  beforeEach(() => {
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        disconnect() {}
      }
    );
  });
  afterEach(() => vi.unstubAllGlobals());

  const pressA = (init: KeyboardEventInit) => fireEvent.keyDown(document.activeElement!, { key: 'A', code: 'KeyA', ...init });
  const artifacts = () => screen.getByRole('button', { name: /artifacts/ });

  it('shows and hides the artifacts panel from the focused composer, which never sees the key', async () => {
    render(workspaceWithComposer());
    await screen.findByRole('button', { name: /artifacts/ });
    const composer = screen.getByPlaceholderText(/Message this workspace/);
    expect(composer).toHaveFocus();
    const reachedComposer = vi.fn();
    composer.addEventListener('keydown', reachedComposer);

    expect(pressA({ ctrlKey: true, shiftKey: true })).toBe(false);
    expect(artifacts()).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByRole('complementary', { name: 'artifacts drawer' })).toBeInTheDocument();
    expect(composer).toHaveFocus();

    pressA({ metaKey: true, shiftKey: true });
    expect(artifacts()).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByRole('complementary', { name: /drawer/ })).toBeNull();
    expect(reachedComposer).not.toHaveBeenCalled();
    expect(composer).toHaveValue('');
  });

  it('acts once while held: repeats are swallowed and change nothing', async () => {
    render(workspaceWithComposer());
    await screen.findByRole('button', { name: /artifacts/ });
    pressA({ ctrlKey: true, shiftKey: true });
    expect(pressA({ ctrlKey: true, shiftKey: true, repeat: true })).toBe(false);
    expect(artifacts()).toHaveAttribute('aria-pressed', 'true');
  });

  it('switches to artifacts from another open panel', async () => {
    render(workspaceWithComposer());
    await userEvent.click(await screen.findByRole('button', { name: /tasks/ }));
    expect(screen.getByRole('complementary', { name: 'tasks drawer' })).toBeInTheDocument();
    // In act: the artifacts list loads its first folder once shown.
    await act(async () => {
      pressA({ ctrlKey: true, shiftKey: true });
    });
    expect(screen.getByRole('complementary', { name: 'artifacts drawer' })).toBeInTheDocument();
  });

  it.each([
    ['Alt+Ctrl+Shift+A', { altKey: true, ctrlKey: true, shiftKey: true }],
    ['Ctrl+A', { ctrlKey: true }],
    ['Shift+A', { shiftKey: true }],
  ])('leaves %s alone', async (_, init) => {
    render(workspaceWithComposer());
    await screen.findByRole('button', { name: /artifacts/ });
    expect(pressA(init)).toBe(true);
    expect(artifacts()).toHaveAttribute('aria-pressed', 'false');
  });
});
