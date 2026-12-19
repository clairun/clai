import { useEffect, useState } from 'react';

import { compactionPause } from '../../assistant/client';
import { describeCompaction } from '../../assistant/compactionCopy';
import { revisionOf, useCompactionStatusStore } from '../../assistant/compactionStatusStore';
import type { SettingsEvent } from '../../utils/settingsEvents';
import { getOrCreateWorkspaceSession } from '../../workspace/client';
import styles from './CompactionStatus.module.css';

/** setTimeout's ceiling; a longer pause is re-checked when this fires. */
const MAX_TIMER_MS = 2 ** 31 - 1;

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
}

/**
 * The session's compaction status, outside the transcript: an attempt in
 * progress, its outcome, and an active automatic-compaction pause. A
 * polite status, never an alert: the conversation carries on regardless.
 */
const CompactionStatus = ({ workspaceId, sessionId, routeKey }: CompactionStatusProps) => {
  const notice = useCompactionStatusStore((state) => state.notices[sessionId]);
  const dismiss = useCompactionStatusStore((state) => state.dismiss);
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

  const description = notice ? describeCompaction(notice, now) : null;

  // The live region wraps only the sentence and stays mounted, so screen
  // readers announce each new sentence once without the button's name.
  return (
    <div className={styles.region}>
      <div className={description ? styles.status : undefined} data-tone={description?.tone}>
        <span className={styles.text} role="status">
          {description?.text}
        </span>
        {description && (
          <button
            type="button"
            className={styles.dismiss}
            aria-label="Dismiss compaction status"
            onClick={() => dismiss(sessionId)}
          >
            <span aria-hidden="true">×</span>
          </button>
        )}
      </div>
    </div>
  );
};

export default CompactionStatus;
