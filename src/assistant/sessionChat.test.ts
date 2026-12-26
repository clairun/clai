import { beforeEach, expect, it, vi } from 'vitest';
import type { AssistantMessage, AssistantSession } from '../generated/bindings';

vi.mock('./client', () => ({
  loadSessionMessagesPage: vi.fn(async () => ({ messages: [], toolCalls: [], nextCursor: null, hasMore: false, totalCount: 0 })),
}));

import { loadSessionMessagesPage } from './client';
import { hydrateSession } from './sessionChat';
import useAssistantStore from './sessionStore';

const SESSION = { id: 'sess-1' } as AssistantSession;

beforeEach(() => {
  useAssistantStore.setState({ sessions: {} });
});

it.each([
  { loaded: 0, limit: 100 },
  { loaded: 300, limit: 300 },
  { loaded: 700, limit: 500 },
])('a refresh with $loaded messages loaded reads the newest $limit', async ({ loaded, limit }) => {
  if (loaded > 0) {
    const messages = Array.from({ length: loaded }, (_, i) => ({ id: `m-${i}` }) as AssistantMessage);
    useAssistantStore.getState().loadSessionData(SESSION.id, SESSION, messages);
  }
  await hydrateSession('ws-1', SESSION, { runs: [] });
  expect(loadSessionMessagesPage).toHaveBeenLastCalledWith({ workspaceId: 'ws-1', sessionId: SESSION.id, limit });
});
