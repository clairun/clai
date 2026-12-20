/**
 * Compaction status per session, shown outside the transcript.
 *
 * Fed by `compaction_update` events, the end of the run an attempt belongs
 * to, the manual `/compact` command and the pause lookup on load. Each
 * session holds at most one notice: the latest attempt's state, or the
 * active automatic-compaction pause when nothing newer happened.
 *
 * A pause lookup answers for the session's current route (connection and
 * model) at the moment it ran, so its answer replaces the pause shown, but
 * only if no update for the session arrived after the lookup started.
 */

import { create } from 'zustand';

import type {
  CompactionFailureKind,
  CompactionPhase,
  CompactionTrigger,
  CompactionUpdate,
} from '../generated/bindings';

export interface CompactionNotice {
  /** Null for a pause learned on load, which belongs to no attempt. */
  attemptId: string | null;
  trigger: CompactionTrigger;
  phase: CompactionPhase;
  failure: CompactionFailureKind | null;
  historyUnchanged: boolean;
  /** Epoch ms until automatic compaction stays paused, or null. */
  pausedUntil: number | null;
  /** The run the attempt ran in; null for manual attempts and loaded pauses. */
  runId: string | null;
}

interface CompactionStatusState {
  notices: Record<string, CompactionNotice>;
  /** Pause expiry already shown and cleared, per session: a later skip of the same pause stays quiet. */
  dismissedPauses: Record<string, number>;
  /**
   * Count of updates received per session, ignored ones included; a pause
   * lookup is stale once it moves.
   */
  revisions: Record<string, number>;
  apply: (sessionId: string, runId: string | null, update: CompactionUpdate) => void;
  /**
   * The run ended, or with a null `runId` the manual command returned (the
   * only attempts outside a run): an attempt it left `started` cannot still
   * be running.
   */
  endRun: (sessionId: string, runId: string | null) => void;
  /** A run started: earlier success and cancellation notices have served their purpose. */
  startRun: (sessionId: string) => void;
  /**
   * The pause, if any, of the session's current route, as read by a lookup
   * that started at `revision` (read it with `revisionOf` before the lookup).
   */
  loadPause: (sessionId: string, pausedUntil: number | null, now: number, revision: number) => void;
  /** `notice` was shown long enough: clear it, unless a newer notice replaced it. */
  expire: (sessionId: string, notice: CompactionNotice) => void;
  clearSession: (sessionId: string) => void;
}

const isPauseOnly = (notice: CompactionNotice): boolean =>
  notice.phase === 'skipped' && notice.attemptId === null;

const omit = <T>(record: Record<string, T>, key: string): Record<string, T> => {
  const { [key]: _omitted, ...rest } = record;
  return rest;
};

/** The session's update count, to pass to `loadPause` when its lookup returns. */
export const revisionOf = (sessionId: string): number =>
  useCompactionStatusStore.getState().revisions[sessionId] ?? 0;

type NoticeState = Pick<CompactionStatusState, 'notices' | 'dismissedPauses'>;

/** The notices after `update`, before its revision is counted. */
const applyUpdate = (
  state: NoticeState,
  sessionId: string,
  runId: string | null,
  update: CompactionUpdate
): NoticeState => {
  const current = state.notices[sessionId];
  // i64 fields arrive as JSON numbers despite the `bigint` binding.
  const pausedUntil = update.pausedUntil == null ? null : Number(update.pausedUntil);
  const notice: CompactionNotice = {
    attemptId: update.attemptId,
    trigger: update.trigger,
    phase: update.phase,
    failure: update.failure,
    historyUnchanged: update.historyUnchanged,
    pausedUntil,
    runId,
  };
  const show = (dismissedPauses = state.dismissedPauses): NoticeState => ({
    notices: { ...state.notices, [sessionId]: notice },
    dismissedPauses,
  });

  if (update.phase === 'started') return show();

  if (update.phase === 'skipped') {
    // One alert per pause: the failure that started it already said so,
    // and a pause already shown stays quiet until it changes.
    if (pausedUntil != null && state.dismissedPauses[sessionId] === pausedUntil) return state;
    // A pause is said once, and never interrupts an attempt still running.
    if (current?.phase === 'started' || current?.pausedUntil === pausedUntil) return state;
    return show();
  }

  // Terminal phases. A late terminal event of an older attempt must not
  // replace a newer attempt that is still running.
  if (current?.phase === 'started' && current.attemptId !== update.attemptId) return state;

  if (update.phase === 'completed') {
    // Success clears every pause of the session.
    return show(omit(state.dismissedPauses, sessionId));
  }
  return show();
};

export const useCompactionStatusStore = create<CompactionStatusState>()((set) => ({
  notices: {},
  dismissedPauses: {},
  revisions: {},

  apply: (sessionId, runId, update) =>
    set((state) => {
      const { notices, dismissedPauses } = applyUpdate(state, sessionId, runId, update);
      const revisions = { ...state.revisions, [sessionId]: (state.revisions[sessionId] ?? 0) + 1 };
      return { notices, dismissedPauses, revisions };
    }),

  endRun: (sessionId, runId) =>
    set((state) => {
      const current = state.notices[sessionId];
      if (current?.phase !== 'started' || current.runId !== runId) return state;
      return { notices: omit(state.notices, sessionId) };
    }),

  startRun: (sessionId) =>
    set((state) => {
      const current = state.notices[sessionId];
      if (current?.phase !== 'completed' && current?.phase !== 'cancelled') return state;
      return { notices: omit(state.notices, sessionId) };
    }),

  loadPause: (sessionId, pausedUntil, now, revision) =>
    set((state) => {
      // An update that arrived meanwhile is newer than what the lookup read.
      if ((state.revisions[sessionId] ?? 0) !== revision) return state;
      const current = state.notices[sessionId];
      const active = pausedUntil != null && pausedUntil > now ? pausedUntil : null;
      const drop = () => (current ? { notices: omit(state.notices, sessionId) } : state);
      // A skip only says that a pause is on; nothing left to say without one.
      const quiet = active == null || state.dismissedPauses[sessionId] === active;

      // A failure or skip states the pause of the route it ran on; after a
      // switch of connection or model the lookup's answer replaces it.
      if (current && !isPauseOnly(current)) {
        if (current.phase !== 'failed' && current.phase !== 'skipped') return state;
        if (current.pausedUntil === active) return state;
        if (current.phase === 'skipped' && quiet) return drop();
        return { notices: { ...state.notices, [sessionId]: { ...current, pausedUntil: active } } };
      }

      if (quiet) return drop();
      if (current?.pausedUntil === active) return state;
      const notice: CompactionNotice = {
        attemptId: null,
        trigger: 'automatic',
        phase: 'skipped',
        failure: null,
        historyUnchanged: true,
        pausedUntil: active,
        runId: null,
      };
      return { notices: { ...state.notices, [sessionId]: notice } };
    }),

  expire: (sessionId, notice) =>
    set((state) => {
      if (state.notices[sessionId] !== notice) return state;
      return {
        notices: omit(state.notices, sessionId),
        dismissedPauses:
          notice.pausedUntil != null
            ? { ...state.dismissedPauses, [sessionId]: notice.pausedUntil }
            : state.dismissedPauses,
      };
    }),

  clearSession: (sessionId) =>
    set((state) => {
      const known = [state.notices, state.dismissedPauses, state.revisions];
      if (!known.some((record) => sessionId in record)) return state;
      return {
        notices: omit(state.notices, sessionId),
        dismissedPauses: omit(state.dismissedPauses, sessionId),
        revisions: omit(state.revisions, sessionId),
      };
    }),
}));
