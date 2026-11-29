import { act, renderHook, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { AssistantMessage, AssistantSession } from '../generated/bindings';
import useAssistantStore from './sessionStore';

const countSessionMessages = vi.fn<(workspaceId: string, sessionId: string) => Promise<number>>();
vi.mock('./client', () => ({ countSessionMessages: (...args: [string, string]) => countSessionMessages(...args) }));
const { useSessionMessageCount } = await import('./useSessionMessageCount');

const SESSION = { id: 'session-a' } as AssistantSession;
const message = (id: string, orderKey: bigint) =>
  ({ id, sessionId: SESSION.id, orderKey, createdAt: orderKey, content: [],
    role: 'assistant', providerMetadata: null, origin: { kind: 'user' } }) as AssistantMessage;
const deferred = <T,>() => {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
};

beforeEach(() => {
  countSessionMessages.mockReset();
  useAssistantStore.setState({ sessions: {}, messageCountRefreshBySession: {} });
});

describe('useSessionMessageCount', () => {
  it.each([
    { name: 'already counted replay', refreshedCount: 250 },
    { name: 'new insert behind the cursor', refreshedCount: 251 },
  ])('reconciles a $name without changing the loaded window', async ({ refreshedCount }) => {
    const store = useAssistantStore.getState();
    const cursor = { sessionId: SESSION.id, createdAt: 20n, messageId: 'm20', orderKey: 20n };
    store.loadSessionData(SESSION.id, SESSION, [message('m20', 20n)], [], [], [], cursor, true);
    countSessionMessages.mockResolvedValueOnce(250).mockResolvedValueOnce(refreshedCount);
    const { result } = renderHook(() => useSessionMessageCount('workspace-a', SESSION.id));
    await waitFor(() => expect(result.current).toBe(250));

    act(() => {
      store.addMessage(SESSION.id, message('m10', 10n));
      store.invalidateMessageCount(SESSION.id);
    });
    await waitFor(() => expect(countSessionMessages).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(result.current).toBe(refreshedCount));
    expect(useAssistantStore.getState().sessions[SESSION.id]?.messages.map((m) => m.id)).toEqual(['m20']);

    // An older page can arrive late with an obsolete totalCount. The count
    // remains the answer from the scalar query.
    act(() => store.prependMessagePage(SESSION.id, [message('m10', 10n)], [], null, false));
    expect(result.current).toBe(refreshedCount);
    expect(useAssistantStore.getState().sessions[SESSION.id]?.messages.map((m) => m.id)).toEqual(['m10', 'm20']);
  });

  it('refreshes for an unseen deletion and a compaction', async () => {
    countSessionMessages.mockResolvedValueOnce(250).mockResolvedValueOnce(249).mockResolvedValueOnce(200);
    const { result } = renderHook(() => useSessionMessageCount('workspace-a', SESSION.id));
    await waitFor(() => expect(result.current).toBe(250));
    act(() => useAssistantStore.getState().invalidateMessageCount(SESSION.id));
    await waitFor(() => expect(result.current).toBe(249));
    act(() => useAssistantStore.getState().invalidateMessageCount(SESSION.id));
    await waitFor(() => expect(result.current).toBe(200));
  });

  it('discards a delayed answer and reads again after an invalidation', async () => {
    const first = deferred<number>();
    const second = deferred<number>();
    countSessionMessages.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const { result } = renderHook(() => useSessionMessageCount('workspace-a', SESSION.id));
    expect(countSessionMessages).toHaveBeenCalledTimes(1);
    act(() => useAssistantStore.getState().invalidateMessageCount(SESSION.id));
    expect(countSessionMessages).toHaveBeenCalledTimes(1);

    await act(async () => { first.resolve(250); await first.promise; });
    expect(result.current).toBeNull();
    expect(countSessionMessages).toHaveBeenCalledTimes(2);
    await act(async () => { second.resolve(251); await second.promise; });
    expect(result.current).toBe(251);
  });

  it('ignores a previous session answer after switching sessions', async () => {
    const old = deferred<number>();
    countSessionMessages.mockReturnValueOnce(old.promise).mockResolvedValueOnce(7);
    const { result, rerender } = renderHook(
      ({ sessionId }) => useSessionMessageCount('workspace-a', sessionId),
      { initialProps: { sessionId: 'session-a' } },
    );
    rerender({ sessionId: 'session-b' });
    await waitFor(() => expect(result.current).toBe(7));
    await act(async () => { old.resolve(250); await old.promise; });
    expect(result.current).toBe(7);
    expect(countSessionMessages.mock.calls).toEqual([
      ['workspace-a', 'session-a'], ['workspace-a', 'session-b'],
    ]);
  });

  it('retains the last successful count when a refresh fails, then retries', async () => {
    countSessionMessages.mockResolvedValueOnce(250).mockRejectedValueOnce(new Error('offline')).mockResolvedValueOnce(251);
    const { result } = renderHook(() => useSessionMessageCount('workspace-a', SESSION.id));
    await waitFor(() => expect(result.current).toBe(250));
    act(() => useAssistantStore.getState().invalidateMessageCount(SESSION.id));
    await waitFor(() => expect(countSessionMessages).toHaveBeenCalledTimes(2));
    expect(result.current).toBe(250);
    act(() => useAssistantStore.getState().invalidateMessageCount(SESSION.id));
    await waitFor(() => expect(result.current).toBe(251));
  });
});
