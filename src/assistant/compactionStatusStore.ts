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
  /** Pause expiry the user dismissed, per session: a later skip of the same pause stays quiet. */
  dismissedPauses: Record<string, number>;
  /** Count of updates received per session; a pause lookup is stale once it moves. */
  revisions: Record<string, number>;
  /**
   * Count of failures and skips put on screen per session. Their pause is
   * the route they ran on, which a switch meanwhile may have replaced, so
   * each one calls for a fresh lookup of the current route's pause.
   */
  pauseChecks: Record<string, number>;
  apply: (sessionId: string, runId: string | null, update: CompactionUpdate) => void;
  /** The run ended: an attempt it left `started` cannot still be running. */
  endRun: (sessionId: string, runId: string) => void;
  /** A run started: earlier success and cancellation notices have served their purpose. */
  startRun: (sessionId: string) => void;
  /** The manual command returned: its attempt is no longer running, whatever the events say. */
  endManual: (sessionId: string) => void;
  /**
   * The pause, if any, of the session's current route, as read by a lookup
   * that started at `revision` (read it with `revisionOf` before the lookup).
   */
  loadPause: (sessionId: string, pausedUntil: number | null, now: number, revision: number) => void;
  dismiss: (sessionId: string) => void;
  clearSession: (sessionId: string) => void;
}

const isPauseOnly = (notice: CompactionNotice): boolean =>
  notice.phase === 'skipped' && notice.attemptId === null;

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

  if (update.phase === 'started') {
    return { notices: { ...state.notices, [sessionId]: notice } };
  }

  if (update.phase === 'skipped') {
    // One alert per pause: the failure that started it already said so,
    // and a dismissed pause stays dismissed until it changes.
    if (pausedUntil != null && state.dismissedPauses[sessionId] === pausedUntil) return state;
    if (current?.pausedUntil === pausedUntil && current.phase !== 'started') return state;
    // A pause never interrupts an attempt still on screen as running.
    if (current?.phase === 'started') return state;
    return { notices: { ...state.notices, [sessionId]: notice } };
  }

  // Terminal phases. A late terminal event of an older attempt must not
  // replace a newer attempt that is still running.
  if (current?.phase === 'started' && current.attemptId !== update.attemptId) return state;

  if (update.phase === 'completed') {
    // Success clears every pause of the session.
    const { [sessionId]: _dismissed, ...dismissedPauses } = state.dismissedPauses;
    return { notices: { ...state.notices, [sessionId]: notice }, dismissedPauses };
  }
  return { notices: { ...state.notices, [sessionId]: notice } };
};

export const useCompactionStatusStore = create<CompactionStatusState>()((set) => ({
  notices: {},
  dismissedPauses: {},
  revisions: {},
  pauseChecks: {},

  apply: (sessionId, runId, update) =>
    set((state) => {
      const revisions = { ...state.revisions, [sessionId]: (state.revisions[sessionId] ?? 0) + 1 };
      const { notices, dismissedPauses } = applyUpdate(state, sessionId, runId, update);
      const shown =
        notices !== state.notices && (update.phase === 'failed' || update.phase === 'skipped');
      const pauseChecks = shown
        ? { ...state.pauseChecks, [sessionId]: (state.pauseChecks[sessionId] ?? 0) + 1 }
        : state.pauseChecks;
      return { notices, dismissedPauses, revisions, pauseChecks };
    }),

  endRun: (sessionId, runId) =>
    set((state) => {
      const current = state.notices[sessionId];
      if (current?.phase !== 'started' || current.runId !== runId) return state;
      const { [sessionId]: _ended, ...notices } = state.notices;
      return { notices };
    }),

  startRun: (sessionId) =>
    set((state) => {
      const current = state.notices[sessionId];
      if (current?.phase !== 'completed' && current?.phase !== 'cancelled') return state;
      const { [sessionId]: _old, ...notices } = state.notices;
      return { notices };
    }),

  endManual: (sessionId) =>
    set((state) => {
      const current = state.notices[sessionId];
      if (current?.phase !== 'started' || current.trigger !== 'manual') return state;
      const { [sessionId]: _ended, ...notices } = state.notices;
      return { notices };
    }),

  loadPause: (sessionId, pausedUntil, now, revision) =>
    set((state) => {
      // An update that arrived meanwhile is newer than what the lookup read.
      if ((state.revisions[sessionId] ?? 0) !== revision) return state;
      const current = state.notices[sessionId];
      const active = pausedUntil != null && pausedUntil > now ? pausedUntil : null;
      const drop = () => {
        if (!current) return state;
        const { [sessionId]: _stale, ...notices } = state.notices;
        return { notices };
      };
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

  dismiss: (sessionId) =>
    set((state) => {
      const current = state.notices[sessionId];
      if (!current) return state;
      const { [sessionId]: _dismissed, ...notices } = state.notices;
      return {
        notices,
        dismissedPauses:
          current.pausedUntil != null
            ? { ...state.dismissedPauses, [sessionId]: current.pausedUntil }
            : state.dismissedPauses,
      };
    }),

  clearSession: (sessionId) =>
    set((state) => {
      const known = [state.notices, state.dismissedPauses, state.revisions, state.pauseChecks];
      if (!known.some((record) => sessionId in record)) return state;
      const { [sessionId]: _notice, ...notices } = state.notices;
      const { [sessionId]: _dismissed, ...dismissedPauses } = state.dismissedPauses;
      const { [sessionId]: _revision, ...revisions } = state.revisions;
      const { [sessionId]: _checks, ...pauseChecks } = state.pauseChecks;
      return { notices, dismissedPauses, revisions, pauseChecks };
    }),
}));
