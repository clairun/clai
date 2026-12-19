import { beforeEach, describe, expect, it } from 'vitest';

import type { CompactionUpdate } from '../generated/bindings';
import { revisionOf, useCompactionStatusStore } from './compactionStatusStore';

const S = 'sess-1';
const PAUSE = 1_800_000_000_000;

// `pausedUntil` is an i64: a JSON number at runtime despite the bigint binding.
const update = (over: Partial<Omit<CompactionUpdate, 'pausedUntil'>> & { pausedUntil?: number | null } = {}) =>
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

const store = () => useCompactionStatusStore.getState();
const notice = () => store().notices[S];

beforeEach(() => {
  useCompactionStatusStore.setState(useCompactionStatusStore.getInitialState());
});

describe('compaction status store', () => {
  it('follows an attempt from start to failure with its pause', () => {
    store().apply(S, 'run-1', update());
    expect(notice()).toMatchObject({ phase: 'started', runId: 'run-1', trigger: 'automatic' });

    store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
    expect(notice()).toMatchObject({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE, historyUnchanged: true });
  });

  it('keeps a newer running attempt when an older attempt’s terminal update arrives late', () => {
    store().apply(S, 'run-2', update({ attemptId: 'a2' }));
    store().apply(S, 'run-1', update({ attemptId: 'a1', phase: 'failed', failure: 'provider_error' }));
    expect(notice()).toMatchObject({ attemptId: 'a2', phase: 'started' });
  });

  it('shows a failure that had no started update (rejected before any provider call)', () => {
    store().apply(S, 'run-1', update({ phase: 'failed', failure: 'insufficient_room', pausedUntil: PAUSE }));
    expect(notice()).toMatchObject({ phase: 'failed', failure: 'insufficient_room' });
  });

  it('clears a running attempt when its run is stopped, but not another run’s', () => {
    store().apply(S, 'run-1', update());
    store().endRun(S, 'run-other');
    expect(notice()?.phase).toBe('started');
    store().endRun(S, 'run-1');
    expect(notice()).toBeUndefined();
  });

  it('shows the cancelled update even when it lands after the run ended', () => {
    store().apply(S, 'run-1', update());
    store().endRun(S, 'run-1');
    store().apply(S, 'run-1', update({ phase: 'cancelled' }));
    expect(notice()).toMatchObject({ phase: 'cancelled', historyUnchanged: true });
  });

  it('does not let a run ending clear a finished outcome', () => {
    store().apply(S, 'run-1', update());
    store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
    store().endRun(S, 'run-1');
    expect(notice()?.phase).toBe('failed');
  });

  it('drops success and cancellation notices when the next run starts, keeps failures', () => {
    store().apply(S, 'run-1', update({ phase: 'completed' }));
    store().startRun(S);
    expect(notice()).toBeUndefined();

    store().apply(S, 'run-2', update({ attemptId: 'a2', phase: 'cancelled' }));
    store().startRun(S);
    expect(notice()).toBeUndefined();

    store().apply(S, 'run-3', update({ attemptId: 'a3', phase: 'failed', failure: 'summary_empty' }));
    store().startRun(S);
    expect(notice()?.phase).toBe('failed');
  });

  describe('pause alerts', () => {
    it('does not replace the failure that started a pause with its skips', () => {
      store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
      const failed = notice();
      store().apply(S, 'run-2', update({ attemptId: 'a2', phase: 'skipped', pausedUntil: PAUSE }));
      expect(notice()).toBe(failed);
    });

    it('stays quiet for a dismissed pause across runs, and speaks again for a new pause', () => {
      store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
      store().dismiss(S);
      expect(notice()).toBeUndefined();

      store().apply(S, 'run-2', update({ attemptId: 'a2', phase: 'skipped', pausedUntil: PAUSE }));
      store().apply(S, 'run-3', update({ attemptId: 'a3', phase: 'skipped', pausedUntil: PAUSE }));
      expect(notice()).toBeUndefined();

      store().apply(S, 'run-4', update({ attemptId: 'a4', phase: 'skipped', pausedUntil: PAUSE + 60_000 }));
      expect(notice()).toMatchObject({ phase: 'skipped', pausedUntil: PAUSE + 60_000 });
    });

    it('shows a skip once when the failure was never seen (other window, earlier app run)', () => {
      store().apply(S, 'run-1', update({ phase: 'skipped', pausedUntil: PAUSE }));
      const first = notice();
      expect(first).toMatchObject({ phase: 'skipped', pausedUntil: PAUSE });
      store().apply(S, 'run-2', update({ attemptId: 'a2', phase: 'skipped', pausedUntil: PAUSE }));
      expect(notice()).toBe(first);
    });

    it('lets success forget a dismissed pause', () => {
      store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
      store().dismiss(S);
      store().apply(S, null, update({ attemptId: 'm1', trigger: 'manual', phase: 'completed' }));
      expect(store().dismissedPauses[S]).toBeUndefined();
    });
  });

  describe('pause read on load', () => {
    const NOW = PAUSE - 600_000;

    it('shows an active pause when nothing newer is on screen', () => {
      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      expect(notice()).toMatchObject({ phase: 'skipped', attemptId: null, pausedUntil: PAUSE });
    });

    it('ignores expired or absent pauses', () => {
      store().loadPause(S, PAUSE, PAUSE + 1, revisionOf(S));
      store().loadPause(S, null, NOW, revisionOf(S));
      expect(notice()).toBeUndefined();
    });

    it('never replaces an event notice, and drops its own pause when the route is no longer paused', () => {
      store().apply(S, 'run-1', update());
      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      expect(notice()?.phase).toBe('started');

      useCompactionStatusStore.setState(useCompactionStatusStore.getInitialState());
      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      store().loadPause(S, null, NOW, revisionOf(S));
      expect(notice()).toBeUndefined();
    });

    it('replaces the pause a failure shows with the current route’s, after a switch and back', () => {
      store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
      // Same connection, another model: not paused.
      store().loadPause(S, null, NOW, revisionOf(S));
      expect(notice()).toMatchObject({ phase: 'failed', failure: 'timed_out', pausedUntil: null });
      // Back to the failing model: its pause still holds.
      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      expect(notice()).toMatchObject({ phase: 'failed', pausedUntil: PAUSE });
    });

    it('drops a skip, or a loaded pause, once the current route is not paused', () => {
      store().apply(S, 'run-1', update({ phase: 'skipped', pausedUntil: PAUSE }));
      store().loadPause(S, null, NOW, revisionOf(S));
      expect(notice()).toBeUndefined();

      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      store().loadPause(S, PAUSE + 60_000, NOW, revisionOf(S));
      expect(notice()).toMatchObject({ attemptId: null, pausedUntil: PAUSE + 60_000 });
    });

    it('discards a lookup overtaken by an update, even one it would not show', () => {
      const before = revisionOf(S);
      store().apply(S, null, update({ attemptId: 'm1', trigger: 'manual', phase: 'completed' }));
      store().startRun(S);
      expect(notice()).toBeUndefined();
      // Read before the success cleared every pause.
      store().loadPause(S, PAUSE, NOW, before);
      expect(notice()).toBeUndefined();

      const beforeFailure = revisionOf(S);
      store().apply(
        S,
        'run-2',
        update({ attemptId: 'a2', phase: 'failed', failure: 'provider_error', pausedUntil: PAUSE + 1 })
      );
      store().dismiss(S);
      store().loadPause(S, PAUSE, NOW, beforeFailure);
      expect(notice()).toBeUndefined();

      // An ignored skip still moves the revision.
      const beforeSkip = revisionOf(S);
      store().apply(S, 'run-3', update({ attemptId: 'a3', phase: 'skipped', pausedUntil: PAUSE + 1 }));
      expect(notice()).toBeUndefined();
      store().loadPause(S, PAUSE, NOW, beforeSkip);
      expect(notice()).toBeUndefined();
    });

    it('leaves running and finished attempts alone', () => {
      store().apply(S, 'run-1', update());
      store().loadPause(S, null, NOW, revisionOf(S));
      expect(notice()?.phase).toBe('started');
      store().apply(S, 'run-1', update({ phase: 'completed' }));
      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      expect(notice()).toMatchObject({ phase: 'completed', pausedUntil: null });
    });

    it('respects a dismissed pause', () => {
      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      store().dismiss(S);
      store().loadPause(S, PAUSE, NOW, revisionOf(S));
      expect(notice()).toBeUndefined();
    });
  });

  it('asks for a pause check only when a failure or skip reaches the screen', () => {
    const checks = () => store().pauseChecks[S] ?? 0;
    store().apply(S, 'run-1', update());
    expect(checks()).toBe(0);
    store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
    expect(checks()).toBe(1);
    // The same pause again: nothing new on screen.
    store().apply(S, 'run-2', update({ attemptId: 'a2', phase: 'skipped', pausedUntil: PAUSE }));
    expect(checks()).toBe(1);
    store().apply(S, 'run-3', update({ attemptId: 'a3', phase: 'skipped', pausedUntil: PAUSE + 1 }));
    expect(checks()).toBe(2);
    store().apply(S, null, update({ attemptId: 'm1', trigger: 'manual', phase: 'completed' }));
    expect(checks()).toBe(2);
    store().dismiss(S);
    expect(checks()).toBe(2);
  });

  it('ends a manual attempt when the command returns, leaving outcomes alone', () => {
    store().apply(S, null, update({ trigger: 'manual' }));
    store().endManual(S);
    expect(notice()).toBeUndefined();

    store().apply(S, null, update({ trigger: 'manual', phase: 'failed', failure: 'summary_too_large' }));
    store().endManual(S);
    expect(notice()?.phase).toBe('failed');
  });

  it('forgets a removed session entirely', () => {
    store().apply(S, 'run-1', update({ phase: 'failed', failure: 'timed_out', pausedUntil: PAUSE }));
    store().dismiss(S);
    store().apply('sess-2', 'run-9', update());
    store().clearSession(S);
    expect(store().notices).toEqual({ 'sess-2': expect.objectContaining({ phase: 'started' }) });
    expect(store().dismissedPauses).toEqual({});
    expect(Object.keys(store().revisions)).toEqual(['sess-2']);
    expect(store().pauseChecks).toEqual({});
  });
});
