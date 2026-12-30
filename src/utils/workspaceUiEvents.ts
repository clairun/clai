/**
 * Window-level UI command events.
 *
 * The floating terminal (MainLayout) and the workspace chrome
 * (FleetLayout) live in separate React subtrees, so slash commands that
 * trigger workspace UI (settings modal, fork) are delivered as window
 * CustomEvents — the same decoupling the MCP/provider "changed" events
 * already use.
 */

import type { Quote } from './quote';

export const WORKSPACE_UI_COMMAND_EVENT = 'clai-workspace-ui-command';
const PENDING_FORK_PROMPTS_KEY = 'clai.pendingForkPrompts';

export type WorkspaceUiAction = 'settings' | 'fork';

export interface WorkspaceUiCommandDetail {
  action: WorkspaceUiAction;
  workspaceId: string;
  prompt?: string | null;
}

export const dispatchWorkspaceUiCommand = (detail: WorkspaceUiCommandDetail): void => {
  window.dispatchEvent(new CustomEvent(WORKSPACE_UI_COMMAND_EVENT, { detail }));
};

export const onWorkspaceUiCommand = (
  handler: (detail: WorkspaceUiCommandDetail) => void
): (() => void) => {
  const listener = (event: Event) => {
    const detail = (event as CustomEvent<WorkspaceUiCommandDetail>).detail;
    if (!detail?.action || !detail.workspaceId) return;
    handler(detail);
  };
  window.addEventListener(WORKSPACE_UI_COMMAND_EVENT, listener);
  return () => window.removeEventListener(WORKSPACE_UI_COMMAND_EVENT, listener);
};

const readPendingForkPrompts = (): Record<string, string> => {
  try {
    const raw = sessionStorage.getItem(PENDING_FORK_PROMPTS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object') return {};
    return Object.fromEntries(
      Object.entries(parsed).filter(([, value]) => typeof value === 'string')
    ) as Record<string, string>;
  } catch {
    return {};
  }
};

const writePendingForkPrompts = (prompts: Record<string, string>): void => {
  try {
    sessionStorage.setItem(PENDING_FORK_PROMPTS_KEY, JSON.stringify(prompts));
  } catch {
    /* ignore storage failure */
  }
};

export const setPendingForkPrompt = (workspaceId: string, prompt: string): void => {
  const trimmed = prompt.trim();
  if (!workspaceId || !trimmed) return;
  const prompts = readPendingForkPrompts();
  prompts[workspaceId] = trimmed;
  writePendingForkPrompts(prompts);
};

export const takePendingForkPrompt = (workspaceId: string): string | null => {
  if (!workspaceId) return null;
  const prompts = readPendingForkPrompts();
  const prompt = prompts[workspaceId] || null;
  if (prompt !== null) {
    delete prompts[workspaceId];
    writePendingForkPrompts(prompts);
  }
  return prompt;
};

/**
 * Put the keyboard in the shared terminal's input, as Ctrl+L does: after the
 * Fleet's switcher or a card click picks a workspace, typing goes to it at once.
 */
export const FOCUS_TERMINAL_EVENT = 'clai-focus-terminal';

export const dispatchFocusTerminal = (): void => {
  window.dispatchEvent(new Event(FOCUS_TERMINAL_EVENT));
};

const LEAVE_WORKSPACE_EVENT = 'clai-leave-workspace';

/**
 * Runs `go`, which opens another workspace. While a Workspace Settings window
 * is open, that window runs it instead, once its unsaved changes are settled.
 */
export const leaveWorkspace = (go: () => void): void => {
  if (window.dispatchEvent(new CustomEvent(LEAVE_WORKSPACE_EVENT, { detail: go, cancelable: true }))) go();
};

export const onLeaveWorkspace = (handler: (go: () => void) => void): (() => void) => {
  const listener = (event: Event) => {
    event.preventDefault();
    handler((event as CustomEvent<() => void>).detail);
  };
  window.addEventListener(LEAVE_WORKSPACE_EVENT, listener);
  return () => window.removeEventListener(LEAVE_WORKSPACE_EVENT, listener);
};

const QUOTE_EVENT = 'clai-quote';

/** Adds a quote to the message box's draft. Nothing is sent. */
export const dispatchQuote = (quote: Quote): void => {
  window.dispatchEvent(new CustomEvent(QUOTE_EVENT, { detail: quote }));
};

export const onQuote = (handler: (quote: Quote) => void): (() => void) => {
  const listener = (event: Event) => handler((event as CustomEvent<Quote>).detail);
  window.addEventListener(QUOTE_EVENT, listener);
  return () => window.removeEventListener(QUOTE_EVENT, listener);
};

/**
 * Fire-and-forget signal asking the active chat conversation to scroll to the
 * bottom (if the reader was already near the bottom). Used when entering
 * terminal mode shrinks the conversation viewport, so the latest messages stay
 * in view instead of being scrolled off the top.
 */
export const SCROLL_CHAT_TO_BOTTOM_EVENT = 'clai-scroll-chat-bottom';

export const dispatchScrollChatToBottom = (): void => {
  window.dispatchEvent(new Event(SCROLL_CHAT_TO_BOTTOM_EVENT));
};

export const onScrollChatToBottom = (handler: () => void): (() => void) => {
  const listener = () => handler();
  window.addEventListener(SCROLL_CHAT_TO_BOTTOM_EVENT, listener);
  return () => window.removeEventListener(SCROLL_CHAT_TO_BOTTOM_EVENT, listener);
};
