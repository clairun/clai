import { describe, expect, it } from 'vitest';

import type { CompactionFailureKind } from '../generated/bindings';
import {
  BUSY_RUN_ERROR,
  compactionLabel,
  describeCompaction,
  formatPauseTime,
  manualCompactionError,
} from './compactionCopy';
import type { CompactionNotice } from './compactionStatusStore';

const NOW = 1_800_000_000_000;
const PAUSE = NOW + 30 * 60_000;
const SECRET = 'sk-live-SENTINEL-4242 /home/someone/private.txt {"payload":1}';

const notice = (over: Partial<CompactionNotice> = {}): CompactionNotice => ({
  attemptId: 'a1',
  trigger: 'automatic',
  phase: 'failed',
  failure: 'timed_out',
  historyUnchanged: true,
  pausedUntil: null,
  runId: 'run-1',
  ...over,
});

const KINDS: CompactionFailureKind[] = [
  'timed_out',
  'summary_too_large',
  'summary_empty',
  'summary_incomplete',
  'history_too_large',
  'insufficient_room',
  'superseded',
  'provider_error',
  'internal',
];

describe('compactionLabel', () => {
  it('names the reason in a few words, one per failure kind', () => {
    expect(compactionLabel(notice(), NOW)).toBe('Compaction timed out');
    const labels = KINDS.map((failure) => compactionLabel(notice({ failure }), NOW));
    expect(new Set(labels).size).toBe(KINDS.length);
    expect(compactionLabel(notice({ phase: 'started', failure: null }), NOW)).toBeNull();
  });

  it('keeps an active pause in sight, saying "paused" once', () => {
    const until = formatPauseTime(PAUSE);
    expect(compactionLabel(notice({ pausedUntil: PAUSE }), NOW)).toBe(`Compaction timed out · paused until ${until}`);
    expect(compactionLabel(notice({ phase: 'skipped', failure: null, pausedUntil: PAUSE }), NOW)).toBe(
      `Automatic compaction paused until ${until}`
    );
    // An expired pause is not mentioned.
    expect(compactionLabel(notice({ pausedUntil: PAUSE }), PAUSE)).toBe('Compaction timed out');
  });
});

describe('describeCompaction', () => {
  it('states the failure, that history is unchanged, and until when retries pause', () => {
    expect(describeCompaction(notice({ pausedUntil: PAUSE }), NOW)).toEqual({
      text: `Compaction timed out. History unchanged. Automatic compaction paused until ${formatPauseTime(PAUSE)}.`,
      tone: 'warning',
    });
  });

  it.each(KINDS)('gives %s its own fixed sentence', (failure) => {
    const text = describeCompaction(notice({ failure }), NOW)?.text ?? '';
    expect(text).toMatch(/^Compaction /);
    expect(text).toContain('History unchanged.');
  });

  it('keeps the categories distinguishable', () => {
    const texts = KINDS.map((failure) => describeCompaction(notice({ failure }), NOW)?.text);
    expect(new Set(texts).size).toBe(KINDS.length);
  });

  it('says so when part of the history changed before the failure', () => {
    const text = describeCompaction(notice({ historyUnchanged: false }), NOW)?.text;
    expect(text).toContain('Part of the history was already compacted.');
    expect(text).not.toContain('History unchanged.');
  });

  it('tells cancellation apart from failure', () => {
    expect(describeCompaction(notice({ phase: 'cancelled', failure: null }), NOW)).toEqual({
      text: 'Compaction cancelled. History unchanged.',
      tone: 'neutral',
    });
  });

  it('names what triggered a running attempt', () => {
    const started = (trigger: CompactionNotice['trigger']) =>
      describeCompaction(notice({ phase: 'started', failure: null, trigger }), NOW);
    expect(started('manual')).toEqual({ text: 'Compacting the conversation…', tone: 'progress' });
    expect(started('automatic')?.text).toMatch(/^Compacting older history/);
    expect(started('error_recovery')?.text).toMatch(/hit the model’s limit/);
  });

  it('drops the pause sentence once the pause is over, and a pause-only notice entirely', () => {
    expect(describeCompaction(notice({ pausedUntil: PAUSE }), PAUSE)?.text).toBe(
      'Compaction timed out. History unchanged.'
    );
    const skipped = notice({ phase: 'skipped', failure: null, pausedUntil: PAUSE });
    expect(describeCompaction(skipped, PAUSE - 1)?.text).toBe(
      `Automatic compaction paused until ${formatPauseTime(PAUSE)}. An earlier attempt failed.`
    );
    expect(describeCompaction(skipped, PAUSE)).toBeNull();
  });

  it('confirms success', () => {
    expect(describeCompaction(notice({ phase: 'completed', failure: null }), NOW)).toEqual({
      text: 'Conversation history compacted.',
      tone: 'success',
    });
  });
});

describe('manualCompactionError', () => {
  it('never repeats backend error text', () => {
    for (const err of [SECRET, new Error(SECRET), { message: SECRET }, undefined]) {
      expect(manualCompactionError(err, undefined)).toBe('Compaction failed.');
    }
  });

  it('describes the failure by its category when the update arrived first', () => {
    const failed = notice({ trigger: 'manual', runId: null, failure: 'summary_too_large', pausedUntil: PAUSE });
    expect(manualCompactionError(SECRET, failed)).toBe(
      'Compaction failed: the summary grew too long to continue. History unchanged.'
    );
  });

  it('ignores a notice that is not this manual failure', () => {
    expect(manualCompactionError(SECRET, notice({ trigger: 'automatic' }))).toBe('Compaction failed.');
    expect(manualCompactionError(SECRET, notice({ trigger: 'manual', phase: 'started' }))).toBe('Compaction failed.');
  });

  it('passes the busy-run refusal through', () => {
    expect(manualCompactionError(BUSY_RUN_ERROR, undefined)).toBe(BUSY_RUN_ERROR);
    expect(manualCompactionError(new Error(BUSY_RUN_ERROR), undefined)).toBe(BUSY_RUN_ERROR);
  });
});
