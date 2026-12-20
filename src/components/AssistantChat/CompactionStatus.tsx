import { useEffect, useState } from 'react';

import { compactionPause } from '../../assistant/client';
import { describeCompaction } from '../../assistant/compactionCopy';
import { revisionOf, useCompactionStatusStore } from '../../assistant/compactionStatusStore';
import type { SettingsEvent } from '../../utils/settingsEvents';
import { getOrCreateWorkspaceSession } from '../../workspace/client';
import styles from './CompactionStatus.module.css';

/** setTimeout's ceiling; a longer pause is re-checked when this fires. */
const MAX_TIMER_MS = 2 ** 31 - 1;

/** How long an outcome stays: success only fades the bar, other outcomes are read. */
const SUCCESS_MS = 1_000;
const OUTCOME_MS = 8_000;

/** Saves that can change the session's connection or its model. */
const ROUTE_EVENTS: SettingsEvent[] = [
  'assistant-provider-connections-changed',
  'workspace-settings-changed',
];

interface CompactionStatusProps {
  workspaceId: string;
  sessionId: string;
  /** Changes when the workspace's provider selection does, to re-read its pause. */
  routeKey: string;
  /**
   * Rendered beside the running timer: the bar hangs under the timer and the
   * text stays on one line, so the footer keeps its height. Otherwise the
   * status stands alone under the conversation (a manual `/compact` runs
   * with no timer).
   */
  underTimer?: boolean;
}

/**
 * The session's compaction status, under the running timer or the
 * conversation: a thin animated bar while an attempt runs, which fades
 * on success or turns amber with a short explanation on failure, then
 * clears by itself. A polite status, never an alert: the conversation
 * carries on regardless, and nothing asks for a click.
 */
const CompactionStatus = ({
  workspaceId,
  sessionId,
  routeKey,
  underTimer = false,
}: CompactionStatusProps) => {
  const notice = useCompactionStatusStore((state) => state.notices[sessionId]);
  const expire = useCompactionStatusStore((state) => state.expire);
  // A failure or skip states the pause of the route it ran on, which may
  // have been switched away from meanwhile: each one shown asks for a fresh
  // read. A read never shows an attempt, so reads cannot chain.
  const shownAttempt =
    notice?.phase === 'failed' || notice?.phase === 'skipped' ? notice.attemptId : null;
  const [now, setNow] = useState(() => Date.now());
  const [settingsVersion, setSettingsVersion] = useState(0);

  useEffect(() => {
    const reload = () => setSettingsVersion((version) => version + 1);
    ROUTE_EVENTS.forEach((event) => window.addEventListener(event, reload));
    return () => ROUTE_EVENTS.forEach((event) => window.removeEventListener(event, reload));
  }, []);

  // A pause outlives restarts and session switches without a new event, so
  // read the current route's pause whenever the session, the connection or
  // its model changes, and after a failure or skip. A newer read cancels an
  // older one, and the store drops a read overtaken by an update.
  useEffect(() => {
    let cancelled = false;
    const load = async () => {
      const revision = revisionOf(sessionId);
      const binding = await getOrCreateWorkspaceSession(workspaceId);
      const connectionId = binding.providerConnectionId;
      if (cancelled || binding.session.id !== sessionId || !connectionId) return;
      const pausedUntil = await compactionPause(workspaceId, sessionId, connectionId);
      if (cancelled) return;
      useCompactionStatusStore.getState().loadPause(sessionId, pausedUntil, Date.now(), revision);
    };
    load().catch(() => {
      // Optional: without it the pause still shows on the next skipped attempt.
    });
    return () => {
      cancelled = true;
    };
  }, [workspaceId, sessionId, routeKey, settingsVersion, shownAttempt]);

  // Re-render when the pause ends so its sentence drops out. `now` may be
  // stale when a notice arrives; the first timer then fires at once.
  const pausedUntil = notice?.pausedUntil ?? null;
  useEffect(() => {
    if (pausedUntil == null || pausedUntil <= now) return undefined;
    const id = window.setTimeout(
      () => setNow(Date.now()),
      Math.min(Math.max(pausedUntil - Date.now(), 0), MAX_TIMER_MS)
    );
    return () => window.clearTimeout(id);
  }, [pausedUntil, now]);

  // Every outcome clears itself once shown; only a running attempt stays.
  // An outcome reached while another session is open shows when this one does.
  useEffect(() => {
    if (!notice || notice.phase === 'started') return undefined;
    const id = window.setTimeout(
      () => expire(sessionId, notice),
      notice.phase === 'completed' ? SUCCESS_MS : OUTCOME_MS
    );
    return () => window.clearTimeout(id);
  }, [sessionId, notice, expire]);

  const description = notice ? describeCompaction(notice, now) : null;
  const tone = description?.tone;
  // Progress and success are told by the bar alone; screen readers still hear them.
  const quiet = tone === 'progress' || tone === 'success';

  // The live region stays mounted, so screen readers announce each new
  // sentence once.
  return (
    <div className={underTimer ? styles.underTimer : styles.region} data-tone={tone}>
      {description && <span className={styles.bar} aria-hidden="true" />}
      <span className={quiet ? 'sr-only' : styles.text} role="status">
        {description?.text}
      </span>
    </div>
  );
};

export default CompactionStatus;
