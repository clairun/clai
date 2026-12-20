/**
 * What the user reads about a compaction attempt. Every sentence here is
 * fixed text chosen by category: provider errors, payloads and paths never
 * reach the status line or the `/compact` reply.
 */

import type { CompactionFailureKind } from '../generated/bindings';
import type { CompactionNotice } from './compactionStatusStore';

const FAILURE_SENTENCES: Record<CompactionFailureKind, string> = {
  timed_out: 'Compaction timed out.',
  summary_too_large: 'Compaction failed: the summary grew too long to continue.',
  summary_empty: 'Compaction failed: the model returned an empty summary.',
  summary_incomplete: 'Compaction failed: the summary was cut off before it finished.',
  history_too_large: 'Compaction failed: the history is too large to summarize with this model.',
  insufficient_room: 'Compaction failed: this model leaves no room to summarize the history.',
  superseded: 'Compaction was discarded because the model or history changed meanwhile.',
  provider_error: 'Compaction failed: the provider returned an error.',
  internal: 'Compaction failed.',
};

const failureSentence = (failure: CompactionFailureKind | null): string =>
  (failure && FAILURE_SENTENCES[failure]) ?? 'Compaction failed.';

const STARTED: Record<CompactionNotice['trigger'], string> = {
  manual: 'Compacting the conversation…',
  automatic: 'Compacting older history to keep the conversation within the model’s limit…',
  error_recovery: 'The conversation hit the model’s limit. Compacting older history…',
};

/** Hour and minute in the user's locale, e.g. "14:30". */
export const formatPauseTime = (epochMs: number): string =>
  new Date(epochMs).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });

const pauseSentence = (pausedUntil: number | null, now: number): string | null =>
  pausedUntil != null && pausedUntil > now
    ? `Automatic compaction paused until ${formatPauseTime(pausedUntil)}.`
    : null;

const historySentence = (notice: CompactionNotice): string =>
  notice.historyUnchanged ? 'History unchanged.' : 'Part of the history was already compacted.';

export type CompactionTone = 'progress' | 'success' | 'neutral' | 'warning';

export interface CompactionDescription {
  text: string;
  tone: CompactionTone;
}

/**
 * The status line for `notice` at `now`, or null once nothing is left to
 * say (a pause-only notice whose pause has expired).
 */
export const describeCompaction = (notice: CompactionNotice, now: number): CompactionDescription | null => {
  const pause = pauseSentence(notice.pausedUntil, now);
  const join = (...parts: (string | null)[]) => parts.filter(Boolean).join(' ');
  switch (notice.phase) {
    case 'started':
      return { text: STARTED[notice.trigger], tone: 'progress' };
    case 'completed':
      return { text: 'Conversation history compacted.', tone: 'success' };
    case 'cancelled':
      return { text: join('Compaction cancelled.', historySentence(notice)), tone: 'neutral' };
    case 'failed':
      return { text: join(failureSentence(notice.failure), historySentence(notice), pause), tone: 'warning' };
    case 'skipped':
      return pause ? { text: join(pause, 'An earlier attempt failed.'), tone: 'neutral' } : null;
    default: {
      const _exhaustive: never = notice.phase;
      void _exhaustive;
      return null;
    }
  }
};

const FAILURE_LABELS: Record<CompactionFailureKind, string> = {
  timed_out: 'Compaction timed out',
  summary_too_large: 'Compaction summary too long',
  summary_empty: 'Compaction summary empty',
  summary_incomplete: 'Compaction summary incomplete',
  history_too_large: 'History too large to compact',
  insufficient_room: 'No room to compact',
  superseded: 'Compaction discarded',
  provider_error: 'Compaction provider error',
  internal: 'Compaction failed',
};

/**
 * The few words shown for an outcome that needs reading, with the active
 * automatic pause if any, beside the full sentence that `describeCompaction`
 * gives screen readers; null when the bar alone says it (running,
 * succeeded).
 */
export const compactionLabel = (notice: CompactionNotice, now: number): string | null => {
  const until =
    notice.pausedUntil != null && notice.pausedUntil > now
      ? formatPauseTime(notice.pausedUntil)
      : null;
  switch (notice.phase) {
    case 'failed': {
      const reason = (notice.failure && FAILURE_LABELS[notice.failure]) ?? 'Compaction failed';
      return until ? `${reason} · paused until ${until}` : reason;
    }
    case 'cancelled':
      return 'Compaction cancelled';
    case 'skipped':
      return until ? `Automatic compaction paused until ${until}` : null;
    default:
      return null;
  }
};

/** The backend's only manual-compaction refusal worth repeating verbatim. */
export const BUSY_RUN_ERROR = 'Wait for the current assistant run to finish before compacting.';

/**
 * The `/compact` reply for a failed command. `notice` is the session's
 * failure notice if its event already arrived; the backend's error text is
 * only repeated when it is the known busy-run refusal.
 */
export const manualCompactionError = (err: unknown, notice: CompactionNotice | undefined): string => {
  const raw = typeof err === 'string' ? err : err instanceof Error ? err.message : '';
  if (raw.trim() === BUSY_RUN_ERROR) return BUSY_RUN_ERROR;
  if (notice?.phase === 'failed' && notice.trigger === 'manual') {
    return [failureSentence(notice.failure), historySentence(notice)].join(' ');
  }
  return 'Compaction failed.';
};
