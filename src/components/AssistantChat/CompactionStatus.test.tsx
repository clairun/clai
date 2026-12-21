import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen } from '@testing-library/react';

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

const { default: CompactionStatus, CompactionTimerBar } = await import('./CompactionStatus');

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
/** The tone the region shows, or null when it shows nothing. */
const tone = () => status().parentElement?.getAttribute('data-tone') ?? null;
const bar = () => status().parentElement?.querySelector('span[data-tone]') ?? null;
/** Let setTimeout run on the fake clock too. */
const fakeTimers = () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
  vi.setSystemTime(NOW);
};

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
    // The bar says it; the sentence is for screen readers only.
    expect(tone()).toBe('progress');
    expect(bar()).not.toBeNull();
    expect(status()).toHaveClass('sr-only');
    expect(screen.queryByRole('button')).toBeNull();
  });

  it('keeps a running attempt on screen, then fills it on success and clears it after 3 s', async () => {
    fakeTimers();
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    apply({ phase: 'started' });
    act(() => vi.advanceTimersByTime(60 * 60_000));
    expect(tone()).toBe('progress');

    apply({ phase: 'completed' });
    expect(tone()).toBe('success');
    expect(status()).toHaveTextContent('Conversation history compacted.');
    expect(status()).toHaveClass('sr-only');
    act(() => vi.advanceTimersByTime(2_999));
    expect(tone()).toBe('success');
    act(() => vi.advanceTimersByTime(1));
    expect(tone()).toBeNull();
    expect(bar()).toBeNull();
    expect(status()).toBeEmptyDOMElement();
  });

  it('does not replay a success once the session was left', async () => {
    const { rerender } = render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    apply({ phase: 'completed' });
    expect(tone()).toBe('success');

    rerender(<CompactionStatus workspaceId="ws" sessionId="sess-2" routeKey="c1" />);
    rerender(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    expect(tone()).toBeNull();
    expect(status()).toBeEmptyDOMElement();
  });

  it('shows a manual attempt with no run in progress', async () => {
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    act(() => useCompactionStatusStore.getState().apply(S, null, update({ trigger: 'manual' })));
    expect(status()).toHaveTextContent('Compacting the conversation…');
    expect(tone()).toBe('progress');
  });

  it('keeps one live region and expiry as the run timer comes and goes', async () => {
    fakeTimers();
    const pinned = (timerShown: boolean) => (
      <CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" timerShown={timerShown} />
    );
    const { rerender } = render(pinned(true));
    await act(async () => {});
    const region = status();

    // The timer carries the running bar: the pinned region only speaks.
    apply({ phase: 'started' });
    expect(status()).toHaveTextContent(/^Compacting older history/);
    expect(tone()).toBeNull();
    expect(bar()).toBeNull();

    // A failure needs reading: amber, wrapped text under the conversation.
    apply({ phase: 'failed', failure: 'timed_out' });
    expect(tone()).toBe('warning');
    expect(bar()).not.toBeNull();
    expect(screen.getByText('Compaction timed out')).toBeInTheDocument();

    // The run ends: same region, same countdown.
    act(() => vi.advanceTimersByTime(5_000));
    rerender(pinned(false));
    expect(status()).toBe(region);
    expect(status()).toHaveTextContent('Compaction timed out. History unchanged.');
    act(() => vi.advanceTimersByTime(3_000));
    expect(status()).toBeEmptyDOMElement();

    // A manual attempt with no run shows its own bar here.
    act(() => useCompactionStatusStore.getState().apply(S, null, update({ attemptId: 'm1', trigger: 'manual' })));
    expect(tone()).toBe('progress');
    expect(bar()).not.toBeNull();
    expect(status()).toBe(region);
  });

  it('draws the timer bar for a running or just-finished attempt of its own session only', () => {
    const { container } = render(<CompactionTimerBar sessionId={S} />);
    const timerBar = () => container.querySelector('[aria-hidden="true"]');
    expect(timerBar()).toBeNull();

    apply({ phase: 'started' }, 'sess-2');
    expect(timerBar()).toBeNull();
    apply({ phase: 'started' });
    expect(timerBar()).toHaveAttribute('data-tone', 'progress');
    apply({ phase: 'completed' });
    expect(timerBar()).toHaveAttribute('data-tone', 'success');

    apply({ attemptId: 'a2', phase: 'started' });
    apply({ attemptId: 'a2', phase: 'failed', failure: 'timed_out' });
    expect(timerBar()).toBeNull();
  });

  it('reports failure, unchanged history and the pause in sight, then clears it by itself', async () => {
    fakeTimers();
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    // The failing model is still the current one.
    compactionPause.mockResolvedValue(PAUSE);
    apply({ phase: 'started' });
    apply({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE });
    await act(async () => {});
    expect(status()).toHaveTextContent(
      `Compaction timed out. History unchanged. Automatic compaction paused until ${formatPauseTime(PAUSE)}.`
    );
    // A few words on screen, the pause included; the full sentence for screen readers.
    expect(screen.getByText(`Compaction timed out · paused until ${formatPauseTime(PAUSE)}`)).toHaveAttribute(
      'aria-hidden',
      'true'
    );
    expect(status()).toHaveClass('sr-only');
    expect(tone()).toBe('warning');
    expect(screen.queryByRole('button')).toBeNull();

    act(() => vi.advanceTimersByTime(7_999));
    expect(tone()).toBe('warning');
    act(() => vi.advanceTimersByTime(1));
    expect(status()).toBeEmptyDOMElement();
    expect(tone()).toBeNull();
    await act(async () => {});
    const lookups = compactionPause.mock.calls.length;

    // A later run skipped by the same pause does not bring it back, or read it again.
    apply({ attemptId: 'a2', phase: 'skipped', pausedUntil: PAUSE });
    await act(async () => {});
    expect(status()).toBeEmptyDOMElement();
    expect(compactionPause).toHaveBeenCalledTimes(lookups);
  });

  it('drops the pause sentence when the pause ends while shown', async () => {
    fakeTimers();
    const soon = NOW + 5_000;
    compactionPause.mockResolvedValue(soon);
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    apply({ phase: 'failed', failure: 'summary_incomplete', pausedUntil: soon });
    await act(async () => {});
    expect(status()).toHaveTextContent(/paused until/);

    act(() => vi.advanceTimersByTime(4_999));
    expect(status()).toHaveTextContent(/paused until/);
    expect(screen.getByText(/^Compaction summary incomplete · paused until/)).toBeInTheDocument();
    act(() => vi.advanceTimersByTime(1));
    expect(status()).toHaveTextContent('Compaction failed: the summary was cut off before it finished. History unchanged.');
    expect(status()).not.toHaveTextContent(/paused/);
    expect(screen.getByText('Compaction summary incomplete')).toBeInTheDocument();
  });

  it('shows a pause read on load once, then keeps it quiet on later reads', async () => {
    fakeTimers();
    compactionPause.mockResolvedValue(PAUSE);
    render(<CompactionStatus workspaceId="ws" sessionId={S} routeKey="c1" />);
    await act(async () => {});
    expect(status()).toHaveTextContent(`Automatic compaction paused until ${formatPauseTime(PAUSE)}.`);
    expect(screen.getByText(`Automatic compaction paused until ${formatPauseTime(PAUSE)}`)).toBeInTheDocument();
    expect(tone()).toBe('neutral');

    act(() => vi.advanceTimersByTime(8_000));
    expect(status()).toBeEmptyDOMElement();
    await act(async () => {
      window.dispatchEvent(new CustomEvent('workspace-settings-changed'));
    });
    expect(compactionPause).toHaveBeenCalledTimes(2);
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
