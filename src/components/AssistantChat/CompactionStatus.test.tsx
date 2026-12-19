import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

import type { CompactionUpdate } from '../../generated/bindings';
import { useCompactionStatusStore } from '../../assistant/compactionStatusStore';
import { formatPauseTime } from '../../assistant/compactionCopy';

const getOrCreateWorkspaceSession = vi.fn();
const compactionPause = vi.fn();
vi.mock('../../workspace/client', () => ({
  getOrCreateWorkspaceSession: (id: string) => getOrCreateWorkspaceSession(id),
}));
vi.mock('../../assistant/client', () => ({
  compactionPause: (...args: unknown[]) => compactionPause(...args),
}));

const { default: CompactionStatus } = await import('./CompactionStatus');

const S = 'sess-1';
const NOW = new Date('2026-12-19T14:00:00Z').getTime();
const PAUSE = NOW + 30 * 60_000;

const update = (over: Record<string, unknown>) =>
  ({
    attemptId: 'a1',
    trigger: 'automatic',
    phase: 'started',
    failure: null,
    historyUnchanged: true,
    pausedUntil: null,
    connectionId: 'c1',
    modelId: 'm1',
    ...over,
  }) as unknown as CompactionUpdate;

const apply = (over: Record<string, unknown>, sessionId = S) =>
  act(() => useCompactionStatusStore.getState().apply(sessionId, 'run-1', update(over)));

const status = () => screen.getByRole('status');

beforeEach(() => {
  // Pauses are compared with the clock: pin it so PAUSE stays in the future.
  vi.useFakeTimers({ toFake: ['Date'] });
  vi.setSystemTime(NOW);
  useCompactionStatusStore.setState(useCompactionStatusStore.getInitialState());
  getOrCreateWorkspaceSession.mockResolvedValue({ session: { id: S }, providerConnectionId: 'c1' });
  compactionPause.mockResolvedValue(null);
});

afterEach(() => {
  vi.useRealTimers();
  vi.clearAllMocks();
});

describe('CompactionStatus', () => {
  it('keeps an empty live region mounted until there is something to say', async () => {
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    expect(status()).toBeEmptyDOMElement();
    expect(screen.queryByRole('button')).toBeNull();
    await act(async () => {});
    expect(compactionPause).toHaveBeenCalledWith('ws', S, 'c1');

    apply({ phase: 'started' });
    expect(status()).toHaveTextContent(/^Compacting older history/);
  });

  it('reports failure, unchanged history and the pause, then dismisses by keyboard', async () => {
    const user = userEvent.setup();
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    // The failing model is still the current one.
    compactionPause.mockResolvedValue(PAUSE);
    apply({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE });
    await act(async () => {});
    expect(status()).toHaveTextContent(
      `Compaction timed out. History unchanged. Automatic compaction paused until ${formatPauseTime(PAUSE)}.`
    );

    await user.tab();
    expect(screen.getByRole('button', { name: 'Dismiss compaction status' })).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(status()).toBeEmptyDOMElement();
    await act(async () => {});
    const lookups = compactionPause.mock.calls.length;

    // A later run skipped by the same pause does not bring it back, or read it again.
    apply({ attemptId: 'a2', phase: 'skipped', pausedUntil: PAUSE });
    await act(async () => {});
    expect(status()).toBeEmptyDOMElement();
    expect(compactionPause).toHaveBeenCalledTimes(lookups);
  });

  it('drops the pause sentence when the pause ends', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
    vi.setSystemTime(NOW);
    compactionPause.mockResolvedValue(PAUSE);
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    apply({ phase: 'failed', failure: 'summary_incomplete', pausedUntil: PAUSE });
    await act(async () => {});
    expect(status()).toHaveTextContent(/paused until/);

    act(() => vi.advanceTimersByTime(PAUSE - NOW - 1));
    expect(status()).toHaveTextContent(/paused until/);
    act(() => vi.advanceTimersByTime(1));
    expect(status()).toHaveTextContent('Compaction failed: the summary was cut off before it finished. History unchanged.');
    expect(status()).not.toHaveTextContent(/paused/);
  });

  it('shows a pause read on load, and hides it when it expires', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
    vi.setSystemTime(NOW);
    compactionPause.mockResolvedValue(PAUSE);
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    expect(status()).toHaveTextContent(`Automatic compaction paused until ${formatPauseTime(PAUSE)}.`);

    act(() => vi.advanceTimersByTime(PAUSE - NOW));
    expect(status()).toBeEmptyDOMElement();
  });

  it('re-reads the pause when the provider selection changes', async () => {
    compactionPause.mockResolvedValueOnce(PAUSE + 3_600_000);
    const { rerender } = render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    expect(status()).toHaveTextContent(/paused until/);

    getOrCreateWorkspaceSession.mockResolvedValue({ session: { id: S }, providerConnectionId: 'c2' });
    compactionPause.mockResolvedValueOnce(null);
    rerender(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c2" />);
    await act(async () => {});
    expect(compactionPause).toHaveBeenLastCalledWith('ws', S, 'c2');
    expect(status()).toBeEmptyDOMElement();
  });

  it('re-reads the pause when a saved setting changes the model of the same connection', async () => {
    // Model A paused, model B not, then back to A: the connection id never changes.
    compactionPause.mockResolvedValueOnce(PAUSE).mockResolvedValueOnce(null).mockResolvedValueOnce(PAUSE);
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    expect(status()).toHaveTextContent(`Automatic compaction paused until ${formatPauseTime(PAUSE)}.`);

    await act(async () => {
      window.dispatchEvent(new CustomEvent('assistant-provider-connections-changed'));
    });
    expect(compactionPause).toHaveBeenCalledTimes(2);
    expect(compactionPause).toHaveBeenLastCalledWith('ws', S, 'c1');
    expect(status()).toBeEmptyDOMElement();

    await act(async () => {
      window.dispatchEvent(new CustomEvent('workspace-settings-changed'));
    });
    expect(compactionPause).toHaveBeenCalledTimes(3);
    expect(status()).toHaveTextContent(`Automatic compaction paused until ${formatPauseTime(PAUSE)}.`);
  });

  it('drops the pause a failure shows once the current model is not paused', async () => {
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    apply({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE });
    expect(status()).toHaveTextContent(/paused until/);

    compactionPause.mockResolvedValueOnce(null);
    await act(async () => {
      window.dispatchEvent(new CustomEvent('assistant-provider-connections-changed'));
    });
    expect(status()).toHaveTextContent(/^Compaction timed out\. History unchanged\.$/);
  });

  describe('a failure or skip that ends after a switch of model', () => {
    const OTHER_PAUSE = PAUSE + 10 * 60_000;
    const switchModel = async () => {
      await act(async () => {
        window.dispatchEvent(new CustomEvent('assistant-provider-connections-changed'));
      });
    };

    it.each([
      ['not paused', null, /^Compaction timed out\. History unchanged\.$/],
      ['paused on its own', OTHER_PAUSE, `paused until ${formatPauseTime(OTHER_PAUSE)}.`],
    ])('shows the current model’s pause when it is %s', async (_label, current, expected) => {
      render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
      await act(async () => {});
      apply({ phase: 'started' });
      // B's lookup finishes before A's attempt does.
      compactionPause.mockResolvedValue(current);
      await switchModel();
      expect(status()).toHaveTextContent(/^Compacting/);
      const lookupsBeforeFailure = compactionPause.mock.calls.length;

      apply({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE });
      await act(async () => {});
      expect(compactionPause).toHaveBeenCalledTimes(lookupsBeforeFailure + 1);
      expect(status()).toHaveTextContent(expected);
      expect(status()).not.toHaveTextContent(formatPauseTime(PAUSE));

      // The lookup's answer sends no update, so it does not look up again.
      await act(async () => {});
      expect(compactionPause).toHaveBeenCalledTimes(lookupsBeforeFailure + 1);
    });

    it('drops a late skip of the old model when the current one is not paused', async () => {
      render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
      await act(async () => {});
      await switchModel();

      apply({ attemptId: 'a2', phase: 'skipped', pausedUntil: PAUSE });
      await act(async () => {});
      expect(status()).toBeEmptyDOMElement();
    });

    it('keeps the pause when the failing model is still the current one', async () => {
      render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
      await act(async () => {});
      compactionPause.mockResolvedValue(PAUSE);
      apply({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE });
      await act(async () => {});
      expect(status()).toHaveTextContent(`paused until ${formatPauseTime(PAUSE)}.`);
    });
  });

  it('applies only the newest lookup when an older one resolves last', async () => {
    let resolveFirst: (v: number | null) => void = () => {};
    compactionPause.mockReturnValueOnce(new Promise((r) => (resolveFirst = r))).mockResolvedValueOnce(null);
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    await act(async () => {
      window.dispatchEvent(new CustomEvent('assistant-provider-connections-changed'));
    });
    await act(async () => resolveFirst(PAUSE));
    expect(status()).toBeEmptyDOMElement();
  });

  it('ignores a lookup that resolves after a newer update', async () => {
    let resolvePause: (v: number | null) => void = () => {};
    compactionPause.mockReturnValueOnce(new Promise((r) => (resolvePause = r)));
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});

    // The success cleared every pause after the lookup read one.
    apply({ attemptId: 'm1', trigger: 'manual', phase: 'completed' });
    act(() => useCompactionStatusStore.getState().startRun(S));
    await act(async () => resolvePause(PAUSE));
    expect(status()).toBeEmptyDOMElement();
  });

  it('stops listening for setting changes once unmounted', async () => {
    const { unmount } = render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    unmount();
    window.dispatchEvent(new CustomEvent('assistant-provider-connections-changed'));
    await act(async () => {});
    expect(compactionPause).toHaveBeenCalledTimes(1);
  });

  it('shows only the open session’s status and ignores a pause read for a session left behind', async () => {
    let resolveFirst: (v: number | null) => void = () => {};
    compactionPause.mockReturnValueOnce(new Promise((r) => (resolveFirst = r)));
    const { rerender } = render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});

    apply({ phase: 'failed', failure: 'provider_error' });
    getOrCreateWorkspaceSession.mockResolvedValue({ session: { id: 'sess-2' }, providerConnectionId: 'c1' });
    rerender(<CompactionStatus workspaceId="ws" sessionId="sess-2" routeKey="c1" />);
    await act(async () => {});
    expect(status()).toBeEmptyDOMElement();

    await act(async () => resolveFirst(PAUSE));
    expect(useCompactionStatusStore.getState().notices[S]?.phase).toBe('failed');
    expect(status()).toBeEmptyDOMElement();

    apply({ phase: 'started' }, 'sess-2');
    expect(status()).toHaveTextContent(/^Compacting/);
  });

  it('still works when the pause cannot be read', async () => {
    compactionPause.mockRejectedValue(new Error('no such command'));
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    apply({ phase: 'completed' });
    expect(status()).toHaveTextContent('Conversation history compacted.');
  });
});
