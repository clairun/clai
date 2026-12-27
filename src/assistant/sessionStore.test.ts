import { beforeEach, describe, expect, it } from 'vitest';
import useAssistantStore, { activeRunStartedAt } from './sessionStore';
import type {
  AssistantMessage,
  AssistantMessageCursor,
  AssistantRun,
  AssistantSession,
} from '../generated/bindings';

// Minimal typed fixtures — the store only reads ids/status/content, so we
// cast partial shapes rather than spell out every required field.
const SESSION = { id: 'sess-1' } as unknown as AssistantSession;

const msg = (id: string): AssistantMessage =>
  ({ id, content: [], orderKey: 0n }) as unknown as AssistantMessage;
const run = (id: string, status: string, startedAt = 0): AssistantRun =>
  ({ id, status, startedAt }) as unknown as AssistantRun;

const RETRY = { runId: 'run-1', attempt: 2, maxAttempts: 3, delayMs: 8000, retryAt: 8000 };

const ASK_REQUEST = {
  pendingId: 'pending-abc',
  question: 'Pick one',
  options: [{ label: 'A' }, { label: 'B' }],
  extraContext: null,
};

beforeEach(() => {
  // Zustand exposes setState on the hook itself; reset the slice that
  // every test below mutates. Avoids cross-test bleed.
  useAssistantStore.setState({
    sessions: {},
    streamingText: {},
    deliveredQueuedMessageIds: {},
    activeSessionByTab: {},
    messageCountRefreshBySession: {},
    recoverablePrompts: {},
  });
});

describe('initSession', () => {
  it('creates a fresh entry when none exists', () => {
    useAssistantStore.getState().initSession(SESSION);
    const s = useAssistantStore.getState().sessions[SESSION.id]!;
    expect(s).toBeDefined();
    expect(s.messages).toEqual([]);
    expect(s.pendingAskUser).toBeNull();
  });

  it('is idempotent — does not clobber an existing entry', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    store.initSession(SESSION);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.pendingAskUser).toEqual(
      ASK_REQUEST,
    );
  });
});

describe('setAskUserPending / clearAskUserPending', () => {
  it('writes the request onto the session', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.pendingAskUser).toEqual(
      ASK_REQUEST,
    );
  });

  it('is a no-op when the session has not been initialized', () => {
    useAssistantStore.getState().setAskUserPending('unknown-session', ASK_REQUEST);
    expect(useAssistantStore.getState().sessions['unknown-session']).toBeUndefined();
  });

  it('clears the pending request when pendingId matches', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    store.clearAskUserPending(SESSION.id, ASK_REQUEST.pendingId);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.pendingAskUser).toBeNull();
  });

  it('ignores a clear with a stale pendingId so a late resolve does not wipe a newer question', () => {
    // Documented invariant in sessionStore.js — a late-arriving
    // ask_user_resolved for a previous question must not unmount the
    // panel for the current question.
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    store.clearAskUserPending(SESSION.id, 'stale-pending-id');
    expect(useAssistantStore.getState().sessions[SESSION.id]!.pendingAskUser).toEqual(
      ASK_REQUEST,
    );
  });
});

describe('loadSessionData — snapshot refresh preserves in-flight FE state', () => {
  // Regression: ask_user panel was being unmounted within ~5s because
  // Workspace.tsx polls workspace_get_details every 5s and the wholesale
  // replacement in loadSessionData was wiping pendingAskUser. Same race
  // existed (and is also fixed) for streaming text/isStreaming.

  it('preserves pendingAskUser across a snapshot refresh', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-1', 'waiting_for_tool'));
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', 'waiting_for_tool')], []);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.pendingAskUser).toEqual(
      ASK_REQUEST,
    );
  });

  it('preserves a pending provider retry across a snapshot refresh', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-1', 'running'));
    store.setRunRetry(SESSION.id, RETRY);
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', 'running')], []);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.runRetry).toEqual(RETRY);
  });

  it('preserves streaming text across a snapshot refresh', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.appendDelta(SESSION.id, 'msg-1', 'Hello ');
    store.appendDelta(SESSION.id, 'msg-1', 'world');
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', 'running')], []);
    expect(useAssistantStore.getState().streamingText[SESSION.id]!['msg-1']).toBe(
      'Hello world',
    );
    expect(useAssistantStore.getState().sessions[SESSION.id]!.isStreaming).toBe(true);
  });

  it('clears a stale streaming state when the snapshot shows every run terminal', () => {
    // A missed run_completed event must not leave the run timer ticking.
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-1', 'running'));
    store.appendDelta(SESSION.id, 'msg-1', 'Hello');
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    store.setRunRetry(SESSION.id, RETRY);
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', 'completed')], []);
    const state = useAssistantStore.getState();
    const s = state.sessions[SESSION.id]!;
    expect(s.isStreaming).toBe(false);
    expect(activeRunStartedAt(s)).toBeNull();
    expect(s.pendingAskUser).toBeNull();
    expect(s.runRetry).toBeNull();
    expect(state.streamingText[SESSION.id]).toBeUndefined();
  });

  it.each(['running', 'waiting_for_tool', 'queued'])(
    'keeps the run timer across a snapshot that still shows the run %s',
    (status) => {
      const store = useAssistantStore.getState();
      store.initSession(SESSION);
      store.setRunStatus(SESSION.id, run('run-1', 'running', 5));
      store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', status, 5)], []);
      const s = useAssistantStore.getState().sessions[SESSION.id]!;
      expect(s.isStreaming).toBe(true);
      expect(activeRunStartedAt(s)).toBe(5);
    },
  );

  it('times a run this window never saw start from the run record', () => {
    // After a restart or reload the run_started event is gone; the snapshot
    // and a later delta are all this window gets.
    const store = useAssistantStore.getState();
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', 'running', 5)], []);
    store.appendDelta(SESSION.id, 'msg-1', 'Hello');
    const s = useAssistantStore.getState().sessions[SESSION.id]!;
    expect(s.isStreaming).toBe(true);
    expect(activeRunStartedAt(s)).toBe(5);
  });

  it('times the next run in the session from its own start', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-1', 'running', 1));
    store.setRunStatus(SESSION.id, run('run-1', 'completed', 1));
    expect(activeRunStartedAt(useAssistantStore.getState().sessions[SESSION.id])).toBeNull();
    store.setRunStatus(SESSION.id, run('run-2', 'queued', 9));
    expect(activeRunStartedAt(useAssistantStore.getState().sessions[SESSION.id])).toBe(9);
  });

  it.each([
    [1, 2],
    [2, 1],
  ])('times the newest run while an older one still looks active (%i then %i)', (first, second) => {
    // The older run missed its end event, so the store still holds it active.
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run(`run-${first}`, 'running', first));
    store.setRunStatus(SESSION.id, run(`run-${second}`, 'running', second));
    expect(activeRunStartedAt(useAssistantStore.getState().sessions[SESSION.id])).toBe(2);
  });

  it('keeps a run that started after the snapshot was fetched', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-2', 'running', 2));
    store.appendDelta(SESSION.id, 'msg-2', 'Hi');
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', 'completed', 1)], []);
    const state = useAssistantStore.getState();
    const s = state.sessions[SESSION.id]!;
    expect(s.isStreaming).toBe(true);
    expect(activeRunStartedAt(s)).toBe(2);
    expect(s.runs.map((r) => r.id)).toEqual(['run-1', 'run-2']);
    expect(state.streamingText[SESSION.id]!['msg-2']).toBe('Hi');
    expect(s.pendingAskUser).toEqual(ASK_REQUEST);
  });

  it('keeps the newest live run when an older one missed its end event', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-1', 'running', 1));
    store.setRunStatus(SESSION.id, run('run-2', 'running', 2));
    store.appendDelta(SESSION.id, 'msg-2', 'Hi');
    store.setAskUserPending(SESSION.id, ASK_REQUEST);
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-1', 'completed', 1)], []);
    const state = useAssistantStore.getState();
    const s = state.sessions[SESSION.id]!;
    expect(s.isStreaming).toBe(true);
    expect(activeRunStartedAt(s)).toBe(2);
    expect(state.streamingText[SESSION.id]!['msg-2']).toBe('Hi');
    expect(s.pendingAskUser).toEqual(ASK_REQUEST);
  });

  it('ends the live run when the snapshot holds a newer terminal run', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-1', 'running', 1));
    store.loadSessionData(SESSION.id, SESSION, [], [run('run-2', 'completed', 2)], []);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.isStreaming).toBe(false);
  });

  it('overwrites messages/runs/toolCalls with the snapshot payload', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.addMessage(SESSION.id, msg('old-msg'));
    store.loadSessionData(
      SESSION.id,
      SESSION,
      [msg('new-msg-1'), msg('new-msg-2')],
      [run('run-1', 'completed')],
      [],
    );
    const s = useAssistantStore.getState().sessions[SESSION.id]!;
    expect(s.messages.map((m) => m.id)).toEqual(['new-msg-1', 'new-msg-2']);
    expect(s.runs.map((r) => r.id)).toEqual(['run-1']);
  });
});

describe('addMessage', () => {
  it('deduplicates by id', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.addMessage(SESSION.id, msg('msg-1'));
    store.addMessage(SESSION.id, msg('msg-1'));
    expect(useAssistantStore.getState().sessions[SESSION.id]!.messages).toHaveLength(1);
  });

  describe('places the message by durable order key', () => {
    const at = (id: string, createdAt: number, orderKey: number): AssistantMessage =>
      ({ id, content: [], createdAt: BigInt(createdAt), orderKey: BigInt(orderKey) }) as unknown as AssistantMessage;
    const ids = () => useAssistantStore.getState().sessions[SESSION.id]!.messages.map((m) => m.id);

    it('puts a reply before a queued message even when its wall clock is later', () => {
      const store = useAssistantStore.getState();
      store.loadSessionData(SESSION.id, SESSION, [at('u-1', 100, 10), at('q-1', 200, 30)]);
      store.addMessage(SESSION.id, at('a-1', 300, 20));
      expect(ids()).toEqual(['u-1', 'a-1', 'q-1']);
    });

    it('orders messages with equal creation times by key', () => {
      const store = useAssistantStore.getState();
      store.loadSessionData(SESSION.id, SESSION, [at('m-2', 100, 20), at('q-1', 300, 40)]);
      store.addMessage(SESSION.id, at('m-1', 100, 10));
      store.addMessage(SESSION.id, at('m-3', 100, 30));
      expect(ids()).toEqual(['m-1', 'm-2', 'm-3', 'q-1']);
    });

    it('leaves keys at or below the older-page cursor for pagination', () => {
      const cursor: AssistantMessageCursor = {
        sessionId: SESSION.id, createdAt: 100n, messageId: 'm-2', orderKey: 20n,
      };
      const store = useAssistantStore.getState();
      store.loadSessionData(SESSION.id, SESSION, [at('m-2', 100, 20), at('m-4', 100, 40)], [], [], [], cursor, true);
      store.addMessage(SESSION.id, at('m-1', 300, 10));
      store.addMessage(SESSION.id, at('m-3', 50, 30));
      expect(ids()).toEqual(['m-2', 'm-3', 'm-4']);
      store.prependMessagePage(SESSION.id, [at('m-1', 300, 10)], [], null, false);
      expect(ids()).toEqual(['m-1', 'm-2', 'm-3', 'm-4']);
    });
  });
});

describe('queuedMessageIds — live events win over snapshot hydrations', () => {
  it('is seeded from the snapshot on the first hydration', () => {
    const store = useAssistantStore.getState();
    store.loadSessionData(SESSION.id, SESSION, [msg('m-q')], [], [], ['m-q']);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual(['m-q']);
  });

  it('does not resurrect a delivered chip from a stale snapshot', () => {
    // Regression: a snapshot fetched before the queue delivery committed
    // could be applied *after* the queued_messages_delivered event, putting
    // the cleared chip back. The event was one-shot, and streaming gates
    // further hydrations, so the stale chip survived the whole follow-up
    // run. Once an entry exists, the event-driven set is authoritative.
    const store = useAssistantStore.getState();
    store.loadSessionData(SESSION.id, SESSION, [msg('m-q')], [], [], ['m-q']);
    store.markQueuedMessagesDelivered(SESSION.id, ['m-q']);
    store.loadSessionData(SESSION.id, SESSION, [msg('m-q')], [], [], ['m-q']);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual([]);
  });

  it('keeps a live-queued chip across a hydration that lacks queue state', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.markMessageQueued(SESSION.id, 'm-q');
    store.loadSessionData(SESSION.id, SESSION, [msg('m-q')], [], []);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual(['m-q']);
  });

  it('records a delivery that lands before the session is hydrated', () => {
    // The event listener is app-global and fires whether or not the session
    // has been loaded yet. Before tombstones this delivery was dropped, and
    // the snapshot fetched two IPC round trips earlier then seeded the chip
    // it should have cleared.
    const store = useAssistantStore.getState();
    store.markQueuedMessagesDelivered(SESSION.id, ['m-q']);
    store.loadSessionData(SESSION.id, SESSION, [msg('m-q')], [], [], ['m-q']);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual([]);
  });

  it('still seeds ids the delivery did not cover', () => {
    const store = useAssistantStore.getState();
    store.markQueuedMessagesDelivered(SESSION.id, ['m-delivered']);
    store.loadSessionData(
      SESSION.id, SESSION, [msg('m-delivered'), msg('m-waiting')], [], [],
      ['m-delivered', 'm-waiting'],
    );
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual([
      'm-waiting',
    ]);
  });

  it('ignores a queue mark for a message already delivered', () => {
    // The send round trip resolves after the command returns, which has been
    // measured landing *after* the run picked the message up. Marking then
    // produced a chip with no event left to clear it.
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.markQueuedMessagesDelivered(SESSION.id, ['m-q']);
    store.markMessageQueued(SESSION.id, 'm-q');
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual([]);
  });

  it('still marks a message that has not been delivered', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.markQueuedMessagesDelivered(SESSION.id, ['m-other']);
    store.markMessageQueued(SESSION.id, 'm-q');
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual(['m-q']);
  });

  it('scopes tombstones to their session', () => {
    const store = useAssistantStore.getState();
    store.initSession({ ...SESSION, id: 'sess-2' });
    store.markQueuedMessagesDelivered(SESSION.id, ['m-q']);
    store.markMessageQueued('sess-2', 'm-q');
    expect(useAssistantStore.getState().sessions['sess-2']!.queuedMessageIds).toEqual(['m-q']);
  });

  it('accumulates tombstones across events without duplicating ids', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.markMessageQueued(SESSION.id, 'm-2');
    store.markQueuedMessagesDelivered(SESSION.id, ['m-1']);
    store.markQueuedMessagesDelivered(SESSION.id, ['m-1', 'm-2']);
    expect(useAssistantStore.getState().deliveredQueuedMessageIds[SESSION.id]).toEqual([
      'm-1',
      'm-2',
    ]);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual([]);
  });

  it('bounds the tombstone list across deliveries, oldest first', () => {
    const store = useAssistantStore.getState();
    store.markQueuedMessagesDelivered(
      SESSION.id,
      Array.from({ length: 150 }, (_, i) => `a-${i}`),
    );
    store.markQueuedMessagesDelivered(
      SESSION.id,
      Array.from({ length: 150 }, (_, i) => `b-${i}`),
    );
    const tombstones = useAssistantStore.getState().deliveredQueuedMessageIds[SESSION.id]!;
    expect(tombstones).toHaveLength(200);
    expect(tombstones[0]).toBe('a-100');
    expect(tombstones.at(-1)).toBe('b-149');
  });

  it('never trims the delivery it is recording', () => {
    // The backend delivers a session's whole pending queue in one event and
    // does not cap it. Trimming to the standing limit here would drop the
    // oldest ids of that very batch, and a snapshot fetched before the
    // delivery would then re-seed them as chips nothing can clear.
    const store = useAssistantStore.getState();
    const ids = Array.from({ length: 250 }, (_, i) => `m-${i}`);
    store.markQueuedMessagesDelivered(SESSION.id, ids);
    store.loadSessionData(SESSION.id, SESSION, ids.map(msg), [], [], ids);
    expect(useAssistantStore.getState().sessions[SESSION.id]!.queuedMessageIds).toEqual([]);
  });

  it('drops tombstones with the session they belong to', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.markQueuedMessagesDelivered(SESSION.id, ['m-q']);
    expect(useAssistantStore.getState().deliveredQueuedMessageIds[SESSION.id]).toEqual(['m-q']);
    store.removeSession(SESSION.id);
    expect(useAssistantStore.getState().deliveredQueuedMessageIds[SESSION.id]).toBeUndefined();
  });
});

describe('setRunStatus', () => {
  it('clears streaming state on terminal status', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.appendDelta(SESSION.id, 'msg-1', 'partial');
    store.setRunStatus(SESSION.id, run('run-1', 'completed'));
    const s = useAssistantStore.getState().sessions[SESSION.id]!;
    expect(s.isStreaming).toBe(false);
    expect(useAssistantStore.getState().streamingText[SESSION.id]).toBeUndefined();
  });

  it('sets streaming on queued/running/waiting_for_tool', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.setRunStatus(SESSION.id, run('run-1', 'queued'));
    expect(useAssistantStore.getState().sessions[SESSION.id]!.isStreaming).toBe(true);
  });
});

describe('removeMessage — recoverable prompt capture', () => {
  const userMsg = (id: string, text: string): AssistantMessage =>
    ({ id, role: 'user', content: [{ type: 'text', text }], orderKey: 0n }) as unknown as AssistantMessage;

  it('stashes a retracted user message text so the composer can restore it', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.addMessage(SESSION.id, userMsg('u-1', '  hello there  '));
    store.removeMessage(SESSION.id, 'u-1');
    // Trimmed text is recoverable, keyed by session.
    expect(useAssistantStore.getState().recoverablePrompts[SESSION.id]).toBe('hello there');
  });

  it('does not stash when an assistant message is removed', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    const assistant = { id: 'a-1', role: 'assistant', content: [{ type: 'text', text: 'hi' }], orderKey: 0n } as unknown as AssistantMessage;
    store.addMessage(SESSION.id, assistant);
    store.removeMessage(SESSION.id, 'a-1');
    expect(useAssistantStore.getState().recoverablePrompts[SESSION.id]).toBeUndefined();
  });

  it('does not stash an empty/whitespace-only user message', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.addMessage(SESSION.id, userMsg('u-2', '   '));
    store.removeMessage(SESSION.id, 'u-2');
    expect(useAssistantStore.getState().recoverablePrompts[SESSION.id]).toBeUndefined();
  });

  it('clearRecoverablePrompt removes the stashed text', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.addMessage(SESSION.id, userMsg('u-3', 'keep me'));
    store.removeMessage(SESSION.id, 'u-3');
    expect(useAssistantStore.getState().recoverablePrompts[SESSION.id]).toBe('keep me');
    store.clearRecoverablePrompt(SESSION.id);
    expect(useAssistantStore.getState().recoverablePrompts[SESSION.id]).toBeUndefined();
  });
});

describe('appendDelta — session identity stability (streaming perf contract)', () => {
  // The accumulator lives OUTSIDE SessionState precisely so that per-token
  // deltas do not hand `sessions[sessionId]` a new identity, which would
  // re-render every whole-session subscriber (the Workspace page shell)
  // many times per second. These tests pin that contract.

  it('accumulates text in the top-level streamingText map', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.appendDelta(SESSION.id, 'msg-1', 'Hello ');
    store.appendDelta(SESSION.id, 'msg-1', 'world');
    expect(useAssistantStore.getState().streamingText[SESSION.id]!['msg-1']).toBe(
      'Hello world',
    );
  });

  it('does not change the session object identity after the first delta', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    // First delta flips isStreaming (one legitimate session write).
    store.appendDelta(SESSION.id, 'msg-1', 'a');
    const before = useAssistantStore.getState().sessions[SESSION.id];
    store.appendDelta(SESSION.id, 'msg-1', 'b');
    store.appendDelta(SESSION.id, 'msg-2', 'c');
    const after = useAssistantStore.getState().sessions[SESSION.id];
    expect(after).toBe(before);
  });

  it('is a no-op for an unknown session (no orphan accumulator)', () => {
    useAssistantStore.getState().appendDelta('ghost', 'msg-1', 'x');
    expect(useAssistantStore.getState().streamingText['ghost']).toBeUndefined();
  });

  it('completeMessage atomically clears the accumulator for that message', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.addMessage(SESSION.id, msg('msg-1'));
    store.appendDelta(SESSION.id, 'msg-1', 'partial');
    store.appendDelta(SESSION.id, 'msg-2', 'other');
    store.completeMessage(SESSION.id, msg('msg-1'));
    const streaming = useAssistantStore.getState().streamingText[SESSION.id]!;
    expect(streaming['msg-1']).toBeUndefined();
    expect(streaming['msg-2']).toBe('other');
  });

  it('removeSession drops the session accumulator', () => {
    const store = useAssistantStore.getState();
    store.initSession(SESSION);
    store.appendDelta(SESSION.id, 'msg-1', 'x');
    store.removeSession(SESSION.id);
    expect(useAssistantStore.getState().streamingText[SESSION.id]).toBeUndefined();
  });
});
