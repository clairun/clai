/**
 * Loading a session's chat into the assistant store, and the chat's own
 * actions (older page, queued edit/delete).
 */
import { useMemo } from 'react';
import * as assistantClient from './client';
import useAssistantStore, { compareMessageOrder } from './sessionStore';
import { beginMessagePageRead } from './messagePageRead';
import type { AssistantSession } from '../generated/bindings';

const MESSAGE_PAGE_LIMIT = 100;
export const CHAT_REFRESH_INTERVAL_MS = 5000;

type Hydration = {
  session: AssistantSession;
  queuedMessageIds?: string[];
  isCurrent?: () => boolean;
};
const tailReads = new Map<string, { callers: Hydration[]; done: Promise<boolean> }>();

// Snapshot values win unless a live event replaced the same object during the read.
function mergeRows<T extends { id: string }>(
  before: T[],
  current: T[],
  page: T[],
  retainEarlier: boolean
) {
  const prior = new Map(before.map((row) => [row.id, row]));
  const result = new Map(page.map((row) => [row.id, row]));
  for (const row of current) {
    if (row !== prior.get(row.id) || (retainEarlier && !result.has(row.id)))
      result.set(row.id, row);
  }
  return [...result.values()];
}

function recoverDeletedPrompt(sessionId: string, text?: string) {
  if (text) useAssistantStore.setState((state) => {
    state.recoverablePrompts[sessionId] = text;
  });
}

async function refreshTail(workspaceId: string, sessionId: string, callers: Hydration[]) {
  const store = useAssistantStore.getState();
  store.initSession(callers[0]!.session);
  const before = useAssistantStore.getState().sessions[sessionId]!;
  const streamingBefore = store.streamingText[sessionId];
  const read = beginMessagePageRead(sessionId);
  try {
    const request = { workspaceId, sessionId, limit: MESSAGE_PAGE_LIMIT };
    const [tail, runs] = await Promise.all([
      assistantClient.loadSessionMessagesPage(request),
      assistantClient.listRuns(workspaceId, sessionId),
    ]);
    let page = tail;
    const messages = [...tail.messages];
    const tools = [...tail.toolCalls];
    // More than a page may have arrived between refreshes. Bridge to the last
    // durable tail before retaining the older, already-loaded window.
    while (
      before.latestPageOrder != null &&
      page.nextCursor &&
      page.nextCursor.orderKey > before.latestPageOrder
    ) {
      page = await assistantClient.loadSessionMessagesPage({ ...request, before: page.nextCursor });
      messages.push(...page.messages);
      tools.push(...page.toolCalls);
    }
    const caller = [...callers].reverse().find((c) => !c.isCurrent || c.isCurrent());
    const state = useAssistantStore.getState();
    const current = state.sessions[sessionId];
    if (!caller || !current || current.session !== before.session) return false;

    const result = new Map(messages.map((m) => [m.id, m]));
    recoverDeletedPrompt(sessionId, read.takeDeletedPrompt(result));
    const boundary = page.nextCursor;
    for (const row of current.messages) {
      if (
        (current.latestPageOrder !== undefined && boundary && row.orderKey < boundary.orderKey) ||
        state.streamingText[sessionId]?.[row.id]
      ) {
        if (!result.has(row.id)) result.set(row.id, row);
      }
    }
    const retainCursor =
      !!boundary &&
      current.latestPageOrder != null &&
      (!current.olderMessageCursor || current.olderMessageCursor.orderKey <= boundary.orderKey);
    const cursor = retainCursor ? current.olderMessageCursor : boundary;
    for (const [id, row] of read.changes) {
      if (!row) result.delete(id);
      else if (!cursor || row.orderKey >= cursor.orderKey) result.set(id, row);
    }
    const queued = callers.find(
      (c) => c.queuedMessageIds && (!c.isCurrent || c.isCurrent())
    )?.queuedMessageIds;
    const receivedLiveState =
      state.streamingText[sessionId] !== streamingBefore ||
      current.pendingAskUser !== before.pendingAskUser ||
      current.runRetry !== before.runRetry;
    state.loadSessionData(
      sessionId,
      caller.session,
      [...result.values()].sort(compareMessageOrder),
      mergeRows(before.runs, current.runs, runs, false),
      mergeRows(before.toolCalls, current.toolCalls, tools, !!boundary),
      queued?.filter((id) => read.changes.get(id) !== null),
      cursor,
      retainCursor ? current.hasOlderMessages : page.hasMore,
      tail.messages.at(-1)?.orderKey ?? null,
      receivedLiveState
    );
    return true;
  } finally {
    read.finish();
  }
}

export async function hydrateSession(
  workspaceId: string,
  session: AssistantSession,
  { requireFreshRead, ...options }: Omit<Hydration, 'session'> & { requireFreshRead?: boolean } = {}
): Promise<boolean> {
  const key = JSON.stringify([workspaceId, session.id]);
  let pending = tailReads.get(key);
  const caller = { ...options, session };
  if (pending && requireFreshRead) {
    // Finish reconciling events collected by the older read, then fetch a
    // page selected after the caller observed the terminal task status.
    if (pending.callers[0]!.session.updatedAt === session.updatedAt) pending.callers.push(caller);
    await pending.done.catch(() => false);
    if (options.isCurrent && !options.isCurrent()) return false;
    return hydrateSession(workspaceId, session, options);
  }
  if (pending && pending.callers[0]!.session.updatedAt !== session.updatedAt) {
    await pending.done;
    if (options.isCurrent && !options.isCurrent()) return false;
    return hydrateSession(workspaceId, session, options);
  }
  if (pending) pending.callers.push(caller);
  else {
    const callers = [caller];
    pending = {
      callers,
      done: refreshTail(workspaceId, session.id, callers).finally(() => tailReads.delete(key)),
    };
    tailReads.set(key, pending);
  }
  return (await pending.done) && (!options.isCurrent || options.isCurrent());
}

export async function loadOlderMessages(workspaceId: string, sessionId: string) {
  const store = useAssistantStore.getState();
  const current = store.sessions[sessionId];
  const before = current?.olderMessageCursor;
  if (!before || !current.hasOlderMessages || current.isLoadingOlderMessages) return;
  const read = beginMessagePageRead(sessionId);
  store.setOlderMessagesLoading(sessionId, true);
  try {
    const page = await assistantClient.loadSessionMessagesPage({
      workspaceId,
      sessionId,
      before,
      limit: MESSAGE_PAGE_LIMIT,
    });
    const latest = useAssistantStore.getState().sessions[sessionId];
    const upper = latest?.olderMessageCursor;
    if (!latest?.isLoadingOlderMessages) return;
    const messages = new Map(page.messages.map((row) => [row.id, row]));
    recoverDeletedPrompt(sessionId, read.takeDeletedPrompt(messages));
    if (!upper) return;
    // A concurrent tail refresh may already cover the top of this page.
    if (page.nextCursor && page.nextCursor.orderKey >= upper.orderKey) return;
    for (const row of messages.values()) {
      if (row.orderKey >= upper.orderKey) messages.delete(row.id);
    }
    for (const [id, row] of read.changes) {
      if (!row) messages.delete(id);
      else if (
        row.orderKey < upper.orderKey &&
        (!page.nextCursor || row.orderKey >= page.nextCursor.orderKey)
      )
        messages.set(id, row);
    }
    store.prependMessagePage(
      sessionId,
      [...messages.values()],
      page.toolCalls,
      page.nextCursor,
      page.hasMore
    );
  } catch (err) {
    console.error('[assistant] Failed to load older messages:', err);
  } finally {
    read.finish();
    store.setOlderMessagesLoading(sessionId, false);
  }
}

export function useSessionChatActions(workspaceId: string, sessionId: string | null) {
  return useMemo(
    () => ({
      // MessageDeleted from the backend removes it from the store; on a lost
      // race ("already picked up") the chip clears via
      // queued_messages_delivered instead, so both outcomes self-resolve.
      onDeleteQueuedMessage: (messageId: string) => {
        if (!sessionId) return;
        assistantClient.deleteQueuedMessage(workspaceId, sessionId, messageId).catch((err) => {
          console.error('[assistant] Failed to delete queued message:', err);
        });
      },
      // AssistantMessageUpdated from the backend swaps the text in the store.
      // On a lost race the edit errors and the original text is left untouched.
      onEditQueuedMessage: async (messageId: string, text: string) => {
        if (!sessionId) return;
        try {
          await assistantClient.editQueuedMessage(workspaceId, sessionId, messageId, text);
        } catch (err) {
          console.error('[assistant] Failed to edit queued message:', err);
        }
      },
      onLoadOlderMessages: () => {
        if (!sessionId) return;
        void loadOlderMessages(workspaceId, sessionId);
      },
    }),
    [workspaceId, sessionId]
  );
}
