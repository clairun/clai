import { useEffect, useState } from 'react';
import * as assistantClient from './client';
import useAssistantStore from './sessionStore';

/** The open workspace header's persisted conversation total. */
export function useSessionMessageCount(workspaceId: string, sessionId: string | null): number | null {
  const [lastCount, setLastCount] = useState<{ workspaceId: string; sessionId: string; count: number } | null>(null);

  useEffect(() => {
    if (!sessionId) return;
    let active = true;
    let reading = false;
    let dirty = false;

    const read = async () => {
      reading = true;
      while (active && dirty) {
        dirty = false;
        try {
          const count = await assistantClient.countSessionMessages(workspaceId, sessionId);
          // A change during the read makes its answer stale, even if it
          // resolves after the event. The next loop reads the new count.
          if (active && !dirty) setLastCount({ workspaceId, sessionId, count });
        } catch {
          // Keep the last successful count; the next poll retries.
        }
      }
      reading = false;
    };
    const invalidate = () => {
      dirty = true;
      if (!reading) void read();
    };
    const unsubscribe = useAssistantStore.subscribe((state, previous) => {
      if (state.messageCountRefreshBySession[sessionId] !== previous.messageCountRefreshBySession[sessionId]) {
        invalidate();
      }
    });
    invalidate();
    return () => {
      active = false;
      unsubscribe();
    };
  }, [workspaceId, sessionId]);

  return lastCount?.workspaceId === workspaceId && lastCount.sessionId === sessionId
    ? lastCount.count
    : null;
}
