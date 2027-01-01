import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { flushSync } from 'react-dom';
import { listen } from '@tauri-apps/api/event';
import { Outlet, useMatch, useNavigate } from 'react-router';
import {
  listWorkspaces,
  deleteWorkspace,
  forkWorkspace,
  getWorkspaceDetails,
  runWorkspaceNow,
  setWorkspaceSchedulePaused,
  setWorkspaceStarred,
  getSchedulerPaused,
  setSchedulerPaused,
  createWorkspace,
  copyWorkspacePath,
} from '../workspace/client';
import WorkspaceRail from '../components/Fleet/WorkspaceRail';
import WorkspaceSettingsModal from '../components/Settings/WorkspaceSettingsModal';
import AppUpdateBadge from '../components/AppUpdateBadge';
import { useAvailableAppUpdate } from '../hooks/useAvailableAppUpdate';
import { isModalOpen } from '../hooks/useOverlayLayer';
import { createSingleFlight, type RefreshSource } from '../utils/singleFlight';
import { openGlobalSettings } from '../utils/globalSettings';
import { useWindowUi, openWorkspaceWindow } from '../windowUi';
import ConfirmDialog from '../components/ConfirmDialog';
import ProgressDialog from '../components/ProgressDialog';
import { useFleetActivity } from '../hooks/useFleetActivity';
import { optimisticRunNowId, useFleetActivityStore } from '../stores/fleetActivityStore';
import { usePermissionAttention } from '../hooks/usePermissionAttention';
import { useMediaQuery } from '../hooks/useMediaQuery';
import { errText } from '../fleet/workspaceStatus';
import { cardAttention } from '../fleet/fleetModel';
import { useFleetStore } from '../fleet/fleetStore';
import { useFleetToggle } from '../fleet/useFleetToggle';
import { dispatchFocusTerminal, leaveWorkspace, onWorkspaceUiCommand, setPendingForkPrompt } from '../utils/workspaceUiEvents';
import { useComposerFocus } from '../hooks/useComposerFocus';
import type { WorkspaceDetails, WorkspaceListEntry } from '../generated/bindings';
import styles from './FleetLayout.module.css';

const REFRESH_INTERVAL_MS = 5000;
const OPTIMISTIC_RUN_TTL_MS = 12000;
const COLLAPSED_KEY = 'fleet.rail.collapsed';
// Up to this window width the rail shows as icons whatever the saved
// preference, leaving the room to the workspace. It is the widest window
// whose expanded-rail pane would open the side panels as sheets: the
// sheet breakpoint (810, Workspace.module.css) + the expanded rail (248)
// + the page padding (2 * 24) = 1106. Collapsing from there keeps the
// panels beside the chat until the collapsed-rail pane reaches 810, so a
// shrinking window turns them into sheets once instead of back and forth.
// scripts/workspaceSheetBreakpoint.test.mjs checks the sum.
const NARROW_WINDOW_QUERY = '(max-width: 1106px)';

/** The rail's workspace list, for whoever shows or changes part of it. */
export interface WorkspaceList {
  workspaces: WorkspaceListEntry[];
  /** Why the last read failed: what `workspaces` holds may be out of date. */
  workspacesError: string;
  /** Resolves after a read that started after the call, also if it failed. */
  loadWorkspaces: () => Promise<void>;
}

/**
 * Shared via `<Outlet context={...}>` so the nested Workspace view can read
 * the rail's workspace list and trigger an immediate refresh (e.g. after an
 * inline title rename) instead of waiting for the 5s poll.
 */
export interface FleetOutletContext extends WorkspaceList {
  attentionCounts: Record<string, number>;
  showAttention: () => void;
}

interface SettingsState {
  open: boolean;
  workspaceId: string | null;
  details: WorkspaceDetails | null;
}

interface PendingDelete {
  id: string;
  title: string;
}

// The workspace settings modal reads only workspace metadata (title, assigned
// agents, schedule), so it skips the filesystem walk: nothing it renders comes
// from the memory or artifact lists, and the walk is the one part of the call
// whose cost grows with the workspace.
const SETTINGS_DETAILS_OPTIONS = {
  includeFiles: false,
};

const CompactUpdateAccess = () => {
  const { update } = useAvailableAppUpdate();
  if (!update) return null;
  return <button type="button" onClick={() => openGlobalSettings({ tab: 'about' })} aria-label={`Update available: CLAI v${update.version}`} title={`Update available: CLAI v${update.version}`}>●</button>;
};

/**
 * Unified Fleet/Workspace shell: a persistent (collapsible) workspace
 * rail on the left and the selected workspace's full view in the
 * `<Outlet>` on the right. Replaces the old standalone Fleet card grid —
 * the rail is the navigator, and the main area is the real Workspace
 * component (rendered by the `/workspace/:id` route nested under this
 * layout).
 *
 * This layout owns the cross-workspace concerns the grid used to: the
 * workspace list + polling, and the create / clone /
 * delete / settings / run / pause actions plus their modals.
 */
const FleetLayout = () => {
  const navigate = useNavigate();
  const match = useMatch('/workspace/:workspaceId');
  const selectedId = match?.params.workspaceId ?? null;
  const { railHidden, showRail, toggleRail } = useWindowUi();
  useComposerFocus(selectedId);
  const [attentionRequest, setAttentionRequest] = useState(0);
  const showAttention = useCallback(() => {
    showRail();
    setAttentionRequest((request) => request + 1);
  }, [showRail]);
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (!(event.ctrlKey || event.metaKey) || !event.shiftKey || event.altKey || event.code !== 'KeyF') return;
      event.preventDefault();
      event.stopPropagation();
      toggleRail();
    };
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [toggleRail]);

  const [workspaces, setWorkspaces] = useState<WorkspaceListEntry[]>([]);
  const [workspacesError, setWorkspacesError] = useState('');
  const [error, setError] = useState('');
  const [launcherWarning, setLauncherWarning] = useState('');
  const [flash, setFlash] = useState('');
  const flashTimerRef = useRef<number | null>(null);
  const [collapsed, setCollapsed] = useState<boolean>(() => {
    try {
      return localStorage.getItem(COLLAPSED_KEY) === '1';
    } catch {
      return false;
    }
  });
  // In a narrow window the rail is collapsed and its toggle expands it only
  // for as long as the window stays narrow: the saved preference is the
  // wide-window one, and widening the window brings it back.
  const narrow = useMediaQuery(NARROW_WINDOW_QUERY);
  const [expandedWhileNarrow, setExpandedWhileNarrow] = useState(false);
  if (!narrow && expandedWhileNarrow) setExpandedWhileNarrow(false);
  const railCollapsed = narrow ? !expandedWhileNarrow : collapsed;

  const [settingsState, setSettingsState] = useState<SettingsState>({
    open: false,
    workspaceId: null,
    details: null,
  });
  const [pendingDelete, setPendingDelete] = useState<PendingDelete | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [forkBusyId, setForkBusyId] = useState<string | null>(null);
  const [runNowBusyId, setRunNowBusyId] = useState<string | null>(null);
  const [pauseBusyId, setPauseBusyId] = useState<string | null>(null);
  // Global pause state is persisted by the backend and broadcast to every window.
  const [schedulerPaused, setSchedulerPausedState] = useState(false);
  const [schedulerPauseBusy, setSchedulerPauseBusy] = useState(false);
  const [schedulerPauseRefreshing, setSchedulerPauseRefreshing] = useState(true);
  const [schedulerPauseReadFailed, setSchedulerPauseReadFailed] = useState(false);
  const schedulerPauseRefreshRef = useRef<(() => void) | null>(null);
  // Delete failures live next to the dialog, not in the page banner -- see
  // handleConfirmDelete for why the banner cannot hold them.
  const [deleteError, setDeleteError] = useState('');

  const activeRunsByWorkspace = useFleetActivity() as Record<string, number>;
  const pendingPermissionCounts = usePermissionAttention() as Record<string, number>;
  // Needs attention is the Fleet's "needs you": approvals and grants, plus open questions.
  const fleetCards = useFleetStore((s) => s.fleet.cards);
  const attentionCounts = useMemo(() => {
    const counts = { ...pendingPermissionCounts };
    for (const card of Object.values(fleetCards)) {
      const { asks } = cardAttention(card);
      if (asks > 0) counts[card.workspaceId] = (counts[card.workspaceId] || 0) + asks;
    }
    return counts;
  }, [pendingPermissionCounts, fleetCards]);

  // The 5s list refresh clears this once the database opens again.
  const unavailable = workspaces.find((w) => w.id === selectedId)?.unavailable;
  // The button that brings a hidden rail back is in the workspace view,
  // which an unavailable workspace does not show.
  useEffect(() => {
    if (unavailable) showRail();
  }, [unavailable, showRail]);

  const [refreshWorkspaces] = useState(createSingleFlight);
  const loadWorkspaces = useCallback((source: RefreshSource = 'explicit') => refreshWorkspaces('rail', async () => {
    try {
      const all = await listWorkspaces();
      setWorkspaces(all || []);
      setWorkspacesError('');
      setError('');
    } catch (err) {
      const message = errText(err, 'Failed to load workspaces.');
      setWorkspacesError(message);
      setError(message);
    }
  }, source), [refreshWorkspaces]);

  useEffect(() => {
    loadWorkspaces();
    const interval = window.setInterval(() => loadWorkspaces('interval'), REFRESH_INTERVAL_MS);
    return () => window.clearInterval(interval);
  }, [loadWorkspaces]);

  // Publish the rail's current width so the globally-fixed terminal card (in
  // MainLayout, a sibling of our Outlet) can center over the detail pane rather
  // than the whole viewport. Values mirror `.rail` / `.railCollapsed` in
  // WorkspaceRail.module.css. Cleared on unmount so non-Fleet routes fall back
  // to viewport-centered.
  useEffect(() => {
    const railWidth = railHidden ? '0px' : railCollapsed ? '52px' : '248px';
    document.documentElement.style.setProperty('--fleet-rail-width', railWidth);
    return () => {
      document.documentElement.style.removeProperty('--fleet-rail-width');
    };
  }, [railCollapsed, railHidden]);

  // Publish where the fullscreen terminal starts: below the banners while any
  // show, else at the content area's top. The rail and page header stay put;
  // the conversation hidden behind the terminal follows its height. Must stay
  // after the --fleet-rail-width effect: that width decides how the measured
  // banners wrap.
  const bodyRef = useRef<HTMLDivElement>(null);
  const bannerStackRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const publish = () => {
      const top = bannerStackRef.current?.getBoundingClientRect().bottom
        ?? bodyRef.current?.getBoundingClientRect().top
        ?? 0;
      document.documentElement.style.setProperty('--fleet-content-top', `${top}px`);
    };
    publish();
    window.addEventListener('resize', publish);
    return () => {
      window.removeEventListener('resize', publish);
      document.documentElement.style.removeProperty('--fleet-content-top');
    };
  }, [error, launcherWarning, flash, railCollapsed, railHidden]);

  const toggleCollapsed = useCallback(() => {
    if (narrow) {
      setExpandedWhileNarrow((prev) => !prev);
      return;
    }
    setCollapsed((prev) => {
      const next = !prev;
      try {
        localStorage.setItem(COLLAPSED_KEY, next ? '1' : '0');
      } catch {
        /* ignore persistence failure */
      }
      return next;
    });
  }, [narrow]);


  // Choosing a workspace readies the terminal for it, as a Fleet card does.
  const handleSelect = useCallback(
    (id: string) => {
      navigate(`/workspace/${id}`);
      dispatchFocusTerminal();
    },
    [navigate],
  );

  // Ctrl/Cmd+Shift+M and the rail's Fleet button: to the Fleet, with this
  // workspace selected there.
  const openFleet = useCallback(() => leaveWorkspace(() => {
    if (selectedId) useFleetStore.getState().select(selectedId);
    navigate('/fleet');
  }), [selectedId, navigate]);
  useFleetToggle(openFleet);

  const handleCreate = useCallback(async () => {
    try {
      const id = await createWorkspace();
      await loadWorkspaces();
      navigate(`/workspace/${id}`);
    } catch (err) {
      setError(errText(err, 'Failed to create workspace.'));
    }
  }, [navigate, loadWorkspaces]);

  const handleOpenSettings = useCallback(async (id: string) => {
    if (!id) return;
    try {
      const details = await getWorkspaceDetails(id, SETTINGS_DETAILS_OPTIONS);
      // One may have opened while this read ran, the workspace page's own included.
      if (isModalOpen()) return;
      // Not `id`: it can be the `default` alias, which each call resolves anew.
      // At once, so that no click can open another between the check and this.
      flushSync(() => setSettingsState({ open: true, workspaceId: details.workspaceId, details }));
    } catch (err) {
      setError(errText(err, 'Failed to open workspace settings.'));
    }
  }, []);

  const handleSettingsClose = useCallback(() => {
    setSettingsState({ open: false, workspaceId: null, details: null });
  }, []);

  const handleSettingsChanged = useCallback(async () => {
    const id = settingsState.workspaceId;
    if (!id) return;
    try {
      const details = await getWorkspaceDetails(id, SETTINGS_DETAILS_OPTIONS);
      setSettingsState((s) => (s.workspaceId === id ? { ...s, details } : s));
    } catch {
      /* non-fatal — modal stays open with the previously loaded details */
    }
    loadWorkspaces();
  }, [settingsState.workspaceId, loadWorkspaces]);

  const handleFork = useCallback(
    async (id: string, prompt?: string | null) => {
      if (!id || forkBusyId) return;
      setForkBusyId(id);
      try {
        const cleanPrompt = prompt?.trim() || '';
        const newId = await forkWorkspace(id, cleanPrompt || null);
        if (cleanPrompt) {
          setPendingForkPrompt(newId, cleanPrompt);
        }
        setError('');
        await loadWorkspaces();
        navigate(`/workspace/${newId}`);
      } catch (err) {
        setError(errText(err, 'Failed to fork workspace.'));
      } finally {
        setForkBusyId(null);
      }
    },
    [forkBusyId, loadWorkspaces, navigate],
  );

  // Slash commands from the floating terminal (/settings, /fork) arrive as
  // window events — the terminal lives in MainLayout, outside this subtree,
  // so it can't call these handlers directly.
  useEffect(() => onWorkspaceUiCommand(({ action, workspaceId, prompt }) => {
    if (action === 'settings') {
      handleOpenSettings(workspaceId);
    } else if (action === 'fork') {
      handleFork(workspaceId, prompt);
    }
  }), [handleOpenSettings, handleFork]);

  const handleRequestDelete = useCallback((id: string, title?: string) => {
    if (!id) return;
    setDeleteError('');
    setPendingDelete({ id, title: title || 'this workspace' });
  }, []);

  const handleCancelDelete = useCallback(() => {
    if (deleting) return;
    setPendingDelete(null);
  }, [deleting]);

  const handleConfirmDelete = useCallback(async () => {
    if (!pendingDelete) return;
    const { id } = pendingDelete;
    setDeleting(true);
    setDeleteError('');
    try {
      await deleteWorkspace(id);
    } catch (err) {
      // Keep the dialog open and report inline. The page-level error banner
      // is not a usable channel here: it sits under the modal overlay, and
      // `loadWorkspaces` clears it on every successful 5s poll, so the
      // message would be gone within seconds of the user reading it. Some
      // failures are also retryable on the spot -- deleting a workspace with
      // an active run -- and leaving the dialog up makes the retry one click.
      setDeleteError(errText(err, 'Failed to delete workspace.'));
      return;
    } finally {
      // Scoped to the delete call alone. `busy` disables both buttons and
      // gates Escape and overlay-click, so a dialog left busy has no way
      // out at all -- it must never outlive the request it describes.
      setDeleting(false);
    }
    // Close on the delete itself. Waiting for the refresh below left the
    // modal sitting over a workspace that was already gone, which is what
    // read as a hung dialog.
    setPendingDelete(null);
    // If we just deleted the open workspace, fall back to /workspace so the index
    // can re-pick a most-recent target (or show the empty state). Before the
    // refresh, so the route stops pointing at a dead id immediately rather
    // than one `listWorkspaces` round trip later.
    if (selectedId === id) {
      navigate('/workspace', { replace: true });
    }
    await loadWorkspaces();
  }, [pendingDelete, loadWorkspaces, selectedId, navigate]);

  const handleRunNow = useCallback(
    async (id: string) => {
      if (!id || runNowBusyId) return;
      useFleetActivityStore.getState().dismissRunNowSkipped(id);
      setRunNowBusyId(id);
      try {
        await runWorkspaceNow(id);
        setError('');
        const fleet = useFleetActivityStore.getState();
        const optimisticId = optimisticRunNowId(id);
        fleet.markRunStarted(id, optimisticId);
        setTimeout(() => fleet.markRunEnded(id, optimisticId), OPTIMISTIC_RUN_TTL_MS);
      } catch (err) {
        setError(errText(err, 'Failed to start run.'));
      } finally {
        setRunNowBusyId(null);
      }
    },
    [runNowBusyId],
  );

  const handleTogglePause = useCallback(
    async (id: string, currentlyPaused: boolean) => {
      if (!id || pauseBusyId) return;
      setPauseBusyId(id);
      const nextPaused = !currentlyPaused;
      setWorkspaces((prev) =>
        prev.map((w) => (w.id === id ? { ...w, schedulePaused: nextPaused } : w)),
      );
      try {
        await setWorkspaceSchedulePaused(id, nextPaused);
        setError('');
        await loadWorkspaces();
      } catch (err) {
        setError(errText(err, 'Failed to update pause state.'));
        setWorkspaces((prev) =>
          prev.map((w) => (w.id === id ? { ...w, schedulePaused: currentlyPaused } : w)),
        );
      } finally {
        setPauseBusyId(null);
      }
    },
    [pauseBusyId, loadWorkspaces],
  );

  // Optimistic star toggle. No busy-lock: toggles are idempotent writes,
  // so the last click wins; on failure the flip is reverted.
  const handleToggleStar = useCallback(
    async (id: string, currentlyStarred: boolean) => {
      if (!id) return;
      const nextStarred = !currentlyStarred;
      setWorkspaces((prev) =>
        prev.map((w) => (w.id === id ? { ...w, starred: nextStarred } : w)),
      );
      try {
        const launcherWarning = await setWorkspaceStarred(id, nextStarred);
        await loadWorkspaces();
        setLauncherWarning(launcherWarning || '');
      } catch (err) {
        setLauncherWarning('');
        setError(errText(err, 'Failed to update star.'));
        setWorkspaces((prev) =>
          prev.map((w) => (w.id === id ? { ...w, starred: currentlyStarred } : w)),
        );
      }
    },
    [loadWorkspaces],
  );

  useEffect(() => {
    let active = true;
    let revision = 0;
    const refresh = () => {
      const requestedAt = ++revision;
      setSchedulerPauseRefreshing(true);
      getSchedulerPaused().then((paused) => {
        if (active && requestedAt === revision) {
          setSchedulerPausedState(paused);
          setSchedulerPauseReadFailed(false);
          setSchedulerPauseRefreshing(false);
        }
      }).catch(() => {
        if (active && requestedAt === revision) {
          setSchedulerPauseReadFailed(true);
          setSchedulerPauseRefreshing(false);
        }
      });
    };
    schedulerPauseRefreshRef.current = refresh;
    refresh();
    window.addEventListener('focus', refresh);
    let unlisten: (() => void) | undefined;
    void listen<boolean>('scheduler://paused', (event) => {
      ++revision;
      if (active) {
        setSchedulerPausedState(event.payload);
        setSchedulerPauseReadFailed(false);
        setSchedulerPauseRefreshing(false);
      }
    }).then((stop) => {
      if (active) unlisten = stop;
      else stop();
    }).catch(() => {});
    return () => {
      active = false;
      schedulerPauseRefreshRef.current = null;
      window.removeEventListener('focus', refresh);
      unlisten?.();
    };
  }, []);

  const handleToggleSchedulerPaused = useCallback(async () => {
    if (schedulerPauseBusy || schedulerPauseRefreshing) return;
    if (schedulerPauseReadFailed) {
      schedulerPauseRefreshRef.current?.();
      return;
    }
    const next = !schedulerPaused;
    setSchedulerPauseBusy(true);
    setSchedulerPausedState(next); // optimistic
    try {
      await setSchedulerPaused(next);
    } catch (err) {
      setSchedulerPausedState(!next); // revert on failure
      setError(errText(err, 'Failed to update global pause state.'));
    } finally {
      setSchedulerPauseBusy(false);
    }
  }, [schedulerPaused, schedulerPauseBusy, schedulerPauseRefreshing, schedulerPauseReadFailed]);

  // Transient flash toast with a single, cleared timer (no stacked timers).
  const showFlash = useCallback((message: string) => {
    if (flashTimerRef.current !== null) window.clearTimeout(flashTimerRef.current);
    setFlash(message);
    flashTimerRef.current = window.setTimeout(() => {
      setFlash('');
      flashTimerRef.current = null;
    }, 3000);
  }, []);
  useEffect(
    () => () => {
      if (flashTimerRef.current !== null) window.clearTimeout(flashTimerRef.current);
    },
    []
  );

  const handleArtifactDrop = useCallback(
    async (
      destWorkspaceId: string,
      drag: { workspaceId: string; path: string; kind: string; name: string }
    ) => {
      if (destWorkspaceId === drag.workspaceId) {
        showFlash('That artifact is already in this workspace.');
        return;
      }
      try {
        await copyWorkspacePath(drag.workspaceId, drag.path, destWorkspaceId);
        const destTitle =
          workspaces.find((w) => w.id === destWorkspaceId)?.title || 'workspace';
        setError('');
        showFlash(`Copied “${drag.name}” to ${destTitle}.`);
      } catch (err) {
        setError(errText(err, `Failed to copy “${drag.name}”.`));
      }
    },
    [workspaces, showFlash]
  );

  return (
    <div className={styles.layout}>

      <div className={styles.body} ref={bodyRef}>
        {(error || launcherWarning || flash) && (
          <div className={styles.bannerStack} ref={bannerStackRef}>
            {error && <div className={styles.errorBanner}>{error}</div>}
            {launcherWarning && <div className={styles.errorBanner}>{launcherWarning}</div>}
            {flash && <div className={styles.flashBanner}>{flash}</div>}
          </div>
        )}
        {!railHidden && <WorkspaceRail
          id="workspace-rail"
          onOpenFleet={openFleet}
          onOpenWindow={(id) => { void openWorkspaceWindow(id).catch((err) => setError(errText(err, 'Failed to open a new window.'))); }}
          onOpenGlobalSettings={openGlobalSettings}
          updateNotice={railCollapsed ? <CompactUpdateAccess /> : <AppUpdateBadge />}
          workspaces={workspaces}
          selectedId={selectedId}
          attentionCounts={attentionCounts}
          attentionRequest={attentionRequest}
          activeRuns={activeRunsByWorkspace}
          collapsed={railCollapsed}
          onToggleCollapsed={toggleCollapsed}
          onSelect={handleSelect}
          onCreate={handleCreate}
          onRunNow={handleRunNow}
          onTogglePause={handleTogglePause}
          onToggleStar={handleToggleStar}
          onSettings={handleOpenSettings}
          onFork={handleFork}
          onDelete={handleRequestDelete}
          runNowBusyId={runNowBusyId}
          forkBusyId={forkBusyId}
          pauseBusyId={pauseBusyId}
          schedulerPaused={schedulerPaused}
          schedulerPauseReadFailed={schedulerPauseReadFailed}
          schedulerPauseBusy={schedulerPauseBusy || schedulerPauseRefreshing}
          onToggleSchedulerPaused={handleToggleSchedulerPaused}
          onArtifactDrop={handleArtifactDrop}
        />}
        <div className={styles.detail}>
          {unavailable ? (
            <div className={styles.unavailable} role="alert">
              <p>This workspace&apos;s database could not be opened.</p>
              <p className={styles.unavailableError}>{unavailable}</p>
            </div>
          ) : (
            <Outlet context={{ workspaces, workspacesError, loadWorkspaces, attentionCounts, showAttention }} />
          )}
        </div>
      </div>

      <WorkspaceSettingsModal
        isOpen={settingsState.open}
        onClose={handleSettingsClose}
        workspaceId={settingsState.workspaceId || ''}
        details={settingsState.details}
        workspaceList={{ workspaces, workspacesError, loadWorkspaces }}
        onChanged={handleSettingsChanged}
        onLauncherWarning={(warning) => setLauncherWarning(warning || '')}
      />

      <ProgressDialog
        isOpen={!!forkBusyId}
        title="Forking workspace…"
        body="Copying agents, settings, and artifacts into the new workspace."
      />

      <ConfirmDialog
        isOpen={!!pendingDelete}
        title="Delete workspace?"
        body={(
          <>
            <strong>{pendingDelete?.title}</strong> will be permanently deleted, along
            with its agents, chat history, schedules, and artifacts. This cannot be
            undone.
          </>
        )}
        confirmLabel="Delete workspace"
        cancelLabel="Cancel"
        confirmTone="danger"
        error={deleteError}
        busy={deleting}
        onCancel={handleCancelDelete}
        onConfirm={handleConfirmDelete}
      />
    </div>
  );
};

export default FleetLayout;
