import React, { useCallback, useEffect, useMemo, useState } from 'react';
import { assistantClient, useAssistantStore } from '../assistant';
import { CHAT_REFRESH_INTERVAL_MS, hydrateSession, useSessionChatActions } from '../assistant/sessionChat';
import type {
  AssistantMessage,
  ToolInvocation,
  WorkspaceAgentResponse,
  WorkspaceTaskResponse,
} from '../generated/bindings';
import ChatMessageList from './AssistantChat/ChatMessageList';
import ChatComposer from './AssistantChat/ChatComposer';
import { resolveAgent, resolveSessionOwner } from './AssistantChat/messageSender';
import AgentAvatar from './Agents/AgentAvatar';
import TaskBreadcrumb from './Agents/TaskBreadcrumb';
import StopChip from './Agents/StopChip';
import TaskStopButton from './Agents/TaskStopButton';
import { taskActivity } from './Agents/TaskList';
import { taskIdentity } from './Agents/agentIdentity';
import { isTaskTerminal, taskDisplayStatus } from '../utils/taskDisplay';
import { sendWorkspaceTaskMessage } from '../workspace/client';
import { useTaskStore } from '../workspace/taskStore';
import styles from './WorkspaceTaskTranscriptPanel.module.css';

const EMPTY_ROSTER: readonly WorkspaceAgentResponse[] = [];
const EMPTY_MESSAGES: AssistantMessage[] = [];
const EMPTY_TOOL_CALLS: ToolInvocation[] = [];
const EMPTY_IDS: string[] = [];
const EMPTY_STREAMING: Record<string, string> = {};

const errorText = (err: unknown): string =>
  typeof err === 'string' ? err : err instanceof Error ? err.message : 'Failed to send message.';

interface WorkspaceTaskTranscriptPanelProps {
  workspaceId: string;
  task: WorkspaceTaskResponse | null;
  /** The crew, so the header shows the assignee's face; empty is fine. */
  roster?: readonly WorkspaceAgentResponse[];
  onClose: () => void;
  /** Open another task's log from this one: a card in it, or an ancestor. */
  onOpenTask?: (taskId: string) => void;
  /** Return to the log this one was opened from; omit when there is none. */
  onBack?: () => void;
}

export default function WorkspaceTaskTranscriptPanel({
  workspaceId,
  task,
  // A constant, not a fresh `[]` per render: the cards below memoize on it.
  roster = EMPTY_ROSTER,
  onClose,
  onOpenTask,
  onBack,
}: WorkspaceTaskTranscriptPanelProps) {
  const sessionId = task?.sessionId || null;
  const { onLoadOlderMessages } = useSessionChatActions(workspaceId, sessionId);
  const sessionState = useAssistantStore((state) =>
    sessionId ? state.sessions[sessionId] : null
  );
  const streamingText = useAssistantStore(
    (state) => (sessionId && state.streamingText[sessionId]) || EMPTY_STREAMING
  );
  // Keyed on the assignee, not the task: the poll hands a new task object
  // every 5s, and a new owner would repaint the whole transcript.
  const assignedToWorkspaceAgentId = task?.assignedToWorkspaceAgentId ?? '';
  const assignedAgentDefinitionId = task?.assignedAgentDefinitionId ?? '';
  const assignedAgentDisplayName = task?.assignedAgentDisplayName ?? '';
  const owner = useMemo(
    () =>
      resolveSessionOwner(roster, {
        assignedToWorkspaceAgentId,
        assignedAgentDefinitionId,
        assignedAgentDisplayName,
      }),
    [roster, assignedToWorkspaceAgentId, assignedAgentDefinitionId, assignedAgentDisplayName]
  );
  const upsertTask = useTaskStore((state) => state.upsertTask);
  const taskId = task?.id ?? '';
  const handleSend = useCallback(
    async (text: string): Promise<{ error?: string }> => {
      try {
        const res = await sendWorkspaceTaskMessage(workspaceId, taskId, text);
        const store = useAssistantStore.getState();
        store.addMessage(res.message.sessionId, res.message);
        // A queued message waits for a run; `queued_messages_delivered` clears
        // the chip.
        if (res.queued) {
          store.markMessageQueued(res.message.sessionId, res.message.id);
        }
        upsertTask(res.task);
        return {};
      } catch (err) {
        return { error: errorText(err) };
      }
    },
    [workspaceId, taskId, upsertTask]
  );
  const [bootstrapError, setBootstrapError] = useState('');
  const [bootstrapping, setBootstrapping] = useState(false);

  const terminal = !!task && isTaskTerminal(task);
  const cycleNo = task?.cycleNo;
  useEffect(() => {
    if (!sessionId) {
      // eslint-disable-next-line react-hooks/set-state-in-effect -- async bootstrap: clear UI state on sessionId change; the effect then either resolves synchronously (session is already in the store) or fetches the session and updates bootstrapping/error state on completion. The lint rule cannot model the async load.
      setBootstrapping(false);
      setBootstrapError('');
      return undefined;
    }
    const cached = useAssistantStore.getState().sessions[sessionId];
    if (cached?.latestPageOrder !== undefined && !terminal) {
      setBootstrapping(false);
      setBootstrapError('');
      return undefined;
    }

    let cancelled = false;
    let retryTimer: number | undefined;
    setBootstrapping(true);
    setBootstrapError('');

    const load = async () => {
      let installed = false;
      try {
        const current = useAssistantStore.getState().sessions[sessionId];
        const session = current?.session ?? await assistantClient.getSession(workspaceId, sessionId);
        if (cancelled) return;
        if (!session) {
          setBootstrapError('Session not found.');
          return;
        }
        installed = await hydrateSession(workspaceId, session, {
          isCurrent: () => !cancelled,
          requireFreshRead: terminal,
        });
        if (!cancelled && installed) setBootstrapError('');
      } catch (err) {
        if (cancelled) return;
        setBootstrapError(
          typeof err === 'string' ? err : err instanceof Error ? err.message : 'Failed to load transcript.'
        );
      } finally {
        if (!cancelled) setBootstrapping(false);
      }
      if (!cancelled && !installed) retryTimer = window.setTimeout(load, CHAT_REFRESH_INTERVAL_MS);
    };
    load();
    return () => {
      cancelled = true;
      window.clearTimeout(retryTimer);
    };
  }, [cycleNo, sessionId, taskId, terminal, workspaceId]);

  const taskActive = task?.status === 'queued' || task?.status === 'running' || task?.status === 'stopping';
  useEffect(() => {
    if (!sessionId || !taskActive) return;
    let cancelled = false;
    let refreshing = false;
    const refresh = async () => {
      const current = useAssistantStore.getState().sessions[sessionId];
      if (refreshing || current?.latestPageOrder === undefined) return;
      refreshing = true;
      try {
        await hydrateSession(workspaceId, current.session, { isCurrent: () => !cancelled });
      } catch (err) {
        console.error('[assistant] Failed to refresh task transcript:', err);
      } finally {
        refreshing = false;
      }
    };
    const timer = window.setInterval(refresh, CHAT_REFRESH_INTERVAL_MS);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [cycleNo, sessionId, taskActive, taskId, workspaceId]);

  if (!task) return null;

  const { key: statusKey, label: statusLabel } = taskDisplayStatus(task);
  const agentName = owner ? resolveAgent(owner, roster).name : task.assignedAgentDisplayName;
  const statusClass = styles[`status_${statusKey}`] || '';

  const messages = sessionState?.messages || EMPTY_MESSAGES;
  const toolCalls = sessionState?.toolCalls || EMPTY_TOOL_CALLS;
  const queuedMessageIds = sessionState?.queuedMessageIds || EMPTY_IDS;
  const isStreaming = !!sessionState?.isStreaming;
  const hasOlderMessages = !!sessionState?.hasOlderMessages;
  const isLoadingOlderMessages = !!sessionState?.isLoadingOlderMessages;
  return (
    <aside
      className={styles.panel}
      role="region"
      aria-label={`Transcript for ${task.title}`}
    >
      <div className={styles.header}>
        <div className={styles.headerLeft}>
          {onBack && (
            <button
              type="button"
              className={styles.closeButton}
              onClick={onBack}
              aria-label="Back"
              title="Back"
            >
              ←
            </button>
          )}
          <AgentAvatar
            identity={taskIdentity(task, roster)}
            size={20}
            activity={taskActivity(task)}
            label={agentName}
          />
          <span className={styles.title} title={task.title}>{task.title}</span>
          <span className={`${styles.statusPill} ${statusClass}`}>{statusLabel}</span>
        </div>
        <TaskStopButton
          key={`${task.id}:${task.cycleNo}`}
          task={task}
          label={`Stop task ${task.title}`}
        />
        <button
          type="button"
          className={styles.closeButton}
          onClick={onClose}
          aria-label="Close transcript"
          title="Close"
        >
          ×
        </button>
      </div>

      <div className={styles.body}>
        {task.parentTaskId && onOpenTask && (
          <div className={styles.bodyMeta}>
            <TaskBreadcrumb task={task} onOpenTask={onOpenTask} />
          </div>
        )}
        {!sessionId && (
          <div className={styles.empty}>
            This task has no session transcript — it has not run yet, or its
            session was discarded.
          </div>
        )}
        {sessionId && bootstrapping && messages.length === 0 && (
          <div className={styles.empty}>Loading transcript…</div>
        )}
        {sessionId && bootstrapError && messages.length === 0 && (
          <div className={styles.error}>{bootstrapError}</div>
        )}
        {sessionId && !bootstrapping && !bootstrapError && messages.length === 0 && (
          <div className={styles.empty}>No messages recorded for this session.</div>
        )}
        {sessionId && messages.length > 0 && (
          <div className={styles.transcript}>
            {/* Keyed by session so switching between task transcripts resets
                the scroll to the bottom instead of inheriting the previous
                transcript's position. */}
            <ChatMessageList
              key={sessionId}
              messages={messages}
              workspaceId={workspaceId}
              toolCalls={toolCalls}
              streamingText={streamingText}
              isStreaming={isStreaming}
              // No running footer here: the header face above already shows
              // this agent running, and the store only knows `isStreaming` /
              // `runStartedAt` for runs it saw start live — a transcript
              // opened mid-run showed nothing at all, which read as a bug.
              hasOlderMessages={hasOlderMessages}
              isLoadingOlderMessages={isLoadingOlderMessages}
              onLoadOlderMessages={onLoadOlderMessages}
              // A sub-agent can delegate further; its task cards get faces
              // from the same crew and open the child's log, with Back.
              taskRoster={roster}
              onOpenTask={onOpenTask}
              owner={owner}
              queuedMessageIds={queuedMessageIds}
            />
          </div>
        )}
        <div className={styles.chips}>
          <StopChip status={task.status} />
        </div>
      </div>
      <ChatComposer
        // Remount per task so a draft never carries over to another task.
        key={task.id}
        placeholder={`Message ${agentName}…`}
        disabled={!sessionId}
        ariaLabel={`Message ${agentName} about ${task.title}`}
        onSend={handleSend}
      />
    </aside>
  );
}
