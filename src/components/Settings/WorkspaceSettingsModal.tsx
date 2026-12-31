/**
 * WorkspaceSettingsModal
 *
 * A settings window: a sidebar that always lists every page (General,
 * Schedule, Team; the Main and each crew member; Add to crew) and the
 * chosen page filling the rest. Pages are laid out for the window rather
 * than grown past it. Each page is a draft saved through the save bar in
 * its header, which takes no room while there is nothing to save;
 * leaving a page with unsaved changes asks first, whichever way you leave.
 */

import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import ReactDOM from 'react-dom';
import { getMcpServers, getSkills, workspaceAgentDefaultExecution } from '../../api/client';
import { assistantClient } from '../../assistant';
import { AssignmentSection, TeamPolicySection } from './WorkspaceTeamSettings';
import { AgentBehaviorForm, type AgentFormDeps } from './AgentBehaviorForm';
import { GeneralPage, SchedulePage } from './WorkspacePages';
import type { SectionHandle } from './sectionHandle';
import type { WorkspaceAgentResponse, WorkspaceDetails } from '../../generated/bindings';
import type { WorkspaceList } from '../../layouts/FleetLayout';
import { useOverlayLayer } from '../../hooks/useOverlayLayer';
import AgentAvatar from '../Agents/AgentAvatar';
import { identityFor } from '../Agents/agentIdentity';
import { formatScheduleCadence } from '../../utils/scheduleFormat';
import form from './SettingsForm.module.css';
import shell from './SettingsShell.module.css';
import styles from './WorkspaceSettingsModal.module.css';

type PageKind = 'general' | 'schedule' | 'team' | 'agent' | 'new-main' | 'new-agent';
interface Selection {
  kind: PageKind;
  agentId?: string | null;
}

const GENERAL: Selection = { kind: 'general' };

// Identifies a sidebar item, so focus can find it again.
const pageKey = (sel: Selection): string => (
  sel.kind === 'agent' ? `agent:${sel.agentId}` : sel.kind
);

const agentLabel = (agent: WorkspaceAgentResponse): string => (
  agent.isDefault ? 'Main' : (agent.displayName || agent.agentName || 'Untitled')
);

const scheduleSummary = (details: WorkspaceDetails | null): string => {
  if (!details?.scheduleEnabled) return 'Off';
  if (details.scheduleError) return 'Invalid';
  const cadence = formatScheduleCadence(details.scheduleKind);
  const when = cadence ? cadence.charAt(0).toUpperCase() + cadence.slice(1) : 'On';
  return details.schedulePaused ? `${when} · paused` : when;
};

// Keep in sync with WorkspaceContextBar: the self-loading context bar
// listens for this to refetch its workspace details after a settings save.
import { notifySettingsChanged } from '../../utils/settingsEvents';
import { onLeaveWorkspace } from '../../utils/workspaceUiEvents';

const WORKSPACE_SETTINGS_CHANGED_EVENT = 'workspace-settings-changed';

interface WorkspaceSettingsModalProps {
  isOpen: boolean;
  onClose: () => void;
  workspaceId: string;
  details: WorkspaceDetails | null;
  workspaceList: WorkspaceList;
  /** Page to open on; General when omitted. */
  initialSelection?: Selection | null;
  onChanged?: () => void;
  onLauncherWarning?: (warning: string | null) => void;
}

type FocusTarget = 'heading' | 'nav';

// Mounted only while open, and afresh for each workspace, so that no draft
// reaches another one, and for each page a caller asks for, so the window's
// first frame is already the requested page. Keeping it mounted and resetting
// the page in an effect painted the last page for a frame.
// The key compares structurally: callers pass inline literals.
const WorkspaceSettingsModal = ({ isOpen, ...props }: WorkspaceSettingsModalProps) => (
  isOpen ? <SettingsWindow key={JSON.stringify([props.workspaceId, props.initialSelection ?? null])} {...props} /> : null
);

const SettingsWindow = ({
  onClose,
  workspaceId,
  details,
  workspaceList,
  initialSelection,
  onChanged,
  onLauncherWarning,
}: Omit<WorkspaceSettingsModalProps, 'isOpen'>) => {
  const [page, setPage] = useState<Selection>(initialSelection ?? GENERAL);
  // Bumped to remount the page: that is how Discard drops its draft.
  const [pageVersion, setPageVersion] = useState(0);
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  // Set while the unsaved-changes question is up: where to go once answered.
  const [pendingLeave, setPendingLeave] = useState<(() => void) | null>(null);
  const [deps, setDeps] = useState<AgentFormDeps>({
    mcpServers: [],
    skills: [],
    providerConnections: [],
    // `undefined` while loading, `null` if the fetch failed. The create form
    // waits for either, so the default grants show before Save, not after.
    defaultExecution: undefined,
  });

  const pageRef = useRef<SectionHandle>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const navRef = useRef<HTMLElement>(null);
  // Where focus goes once the next page has rendered; the nav on opening.
  const focusNext = useRef<FocusTarget | null>('nav');
  // What had focus when the leave question opened; Stay hands it back.
  const leaveFocus = useRef<HTMLElement | null>(null);

  const showPage = useCallback((next: Selection, focus: FocusTarget | null) => {
    focusNext.current = focus;
    setPage(next);
    setDirty(false);
    setSaveError(null);
    setPendingLeave(null);
  }, []);

  const focusNav = useCallback((key: string) => {
    const nav = navRef.current;
    (nav?.querySelector<HTMLElement>(`[data-nav="${key}"]`) ?? nav?.querySelector<HTMLElement>('[data-nav]'))?.focus();
  }, []);

  // The app behind the window takes no focus and no input. This window and all
  // it opens are portaled outside the root.
  useEffect(() => {
    const app = document.getElementById('root');
    app?.setAttribute('inert', '');
    return () => app?.removeAttribute('inert');
  }, []);

  useEffect(() => {
    if (!focusNext.current) return;
    const target = focusNext.current;
    focusNext.current = null;
    if (target === 'heading') headingRef.current?.focus();
    else focusNav(pageKey(page));
  }, [page, pageVersion, focusNav]);

  useEffect(() => {
    let active = true;
    let revision = 0;
    const refreshDeps = async () => {
      const requestedAt = ++revision;
      const [servers, skills, connections, defaults] = await Promise.allSettled([
        getMcpServers(),
        getSkills(),
        assistantClient.listProviderConnections(),
        workspaceAgentDefaultExecution(),
      ]);
      if (!active || requestedAt !== revision) return;
      setDeps({
        mcpServers: servers.status === 'fulfilled' ? (servers.value || []) : [],
        skills: skills.status === 'fulfilled' ? (skills.value || []) : [],
        providerConnections: connections.status === 'fulfilled' ? (connections.value || []) : [],
        defaultExecution: defaults.status === 'fulfilled' ? (defaults.value || null) : null,
      });
    };
    const onChanged = () => { void refreshDeps(); };
    window.addEventListener('mcp-servers-changed', onChanged);
    window.addEventListener('assistant-provider-connections-changed', onChanged);
    void refreshDeps();
    return () => {
      active = false;
      window.removeEventListener('mcp-servers-changed', onChanged);
      window.removeEventListener('assistant-provider-connections-changed', onChanged);
    };
  }, []);

  // Saves the visible page and stays on it. Resolves true on success. The page
  // stays locked until it is read again: that read would drop newer edits.
  const savePage = useCallback(async () => {
    const handle = pageRef.current;
    if (!handle || saving) return false;
    const checked = handle.validate();
    if (!checked.ok) {
      setSaveError(checked.error ?? 'Validation failed.');
      return false;
    }
    setSaveError(null);
    setSaving(true);
    try {
      const result = await handle.submit();
      if (!result.ok) {
        setSaveError(result.error || 'Save failed.');
        return false;
      }
      if (result.warning !== undefined) onLauncherWarning?.(result.warning);
      // A create continues on the new record's own page before the refetch,
      // so a second Save updates it instead of creating another. Otherwise the
      // save bar is about to unmount with focus in it: hand focus to the title.
      if (result.createdId) {
        showPage({ kind: 'agent', agentId: result.createdId }, 'heading');
      } else {
        headingRef.current?.focus();
      }
      notifySettingsChanged(WORKSPACE_SETTINGS_CHANGED_EVENT);
      await onChanged?.();
      return true;
    } catch (err) {
      setSaveError(err instanceof Error ? err.message : String(err));
      return false;
    } finally {
      setSaving(false);
    }
  }, [saving, onChanged, onLauncherWarning, showPage]);

  const discardPage = useCallback(() => {
    focusNext.current = 'heading';
    setPageVersion((v) => v + 1);
    setDirty(false);
    setSaveError(null);
  }, []);

  const leave = useCallback((go: () => void) => {
    if (saving) return;
    if (!dirty) {
      go();
      return;
    }
    // Asked again while the question is up, focus is on its own buttons.
    if (!pendingLeave) leaveFocus.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setPendingLeave(() => go);
  }, [saving, dirty, pendingLeave]);

  const stay = useCallback(() => {
    setPendingLeave(null);
    const back = leaveFocus.current;
    (back?.isConnected && back !== document.body ? back : headingRef.current)?.focus();
  }, []);

  const navigate = useCallback((next: Selection) => {
    if (pageKey(next) === pageKey(page)) return;
    leave(() => showPage(next, 'nav'));
  }, [leave, page, showPage]);

  const handleClose = useCallback(() => leave(onClose), [leave, onClose]);

  // Leaving this workspace: close, so that what comes next is seen.
  useEffect(() => onLeaveWorkspace((go) => leave(() => { onClose(); go(); })), [leave, onClose]);

  const answerLeave = useCallback(async (answer: 'stay' | 'discard' | 'save') => {
    const go = pendingLeave;
    if (!go || answer === 'stay') {
      stay();
      return;
    }
    setPendingLeave(null);
    if (answer === 'save' && !(await savePage())) {
      stay();
      return;
    }
    go();
  }, [pendingLeave, savePage, stay]);

  // Escape, innermost first: answer Stay to an open question, let a search
  // field with text clear itself, leave a drill-in view, then close. It
  // only reaches this window while nothing is stacked over it (the global
  // Settings modal and popovers take it first through the overlay stack).
  const handleEscape = useCallback(() => {
    if (pendingLeave) {
      stay();
      return;
    }
    const focused = document.activeElement;
    if (focused instanceof HTMLInputElement && focused.type === 'search' && focused.value) return;
    if (!saving && pageRef.current?.back?.()) return;
    handleClose();
  }, [pendingLeave, saving, handleClose, stay]);

  useOverlayLayer(true, handleEscape);

  const handleOverlay = useCallback((e: React.MouseEvent) => {
    if (e.target === e.currentTarget) handleClose();
  }, [handleClose]);

  const agents = useMemo(() => details?.assignedAgents || [], [details?.assignedAgents]);
  const sortedAgents = useMemo(() => (
    [...agents].sort((a, b) => (a.isDefault === b.isDefault ? 0 : a.isDefault ? -1 : 1))
  ), [agents]);

  // The page's record is gone, so there is nothing to keep or ask about.
  const handleAgentRemoved = useCallback(() => {
    showPage(GENERAL, 'nav');
    notifySettingsChanged(WORKSPACE_SETTINGS_CHANGED_EVENT);
    onChanged?.();
  }, [showPage, onChanged]);

  const modelName = (agent: WorkspaceAgentResponse): string => {
    const connection = deps.providerConnections.find((c) => c.id === agent.providerConnectionIds[0]);
    if (!connection) return agent.enabled ? '' : 'Disabled';
    return agent.enabled ? connection.name : `${connection.name} · disabled`;
  };

  const pageTitle = (sel: Selection): string => {
    switch (sel.kind) {
      case 'general': return 'General';
      case 'schedule': return 'Schedule';
      case 'team': return 'Team';
      case 'new-main': return 'Set up the main agent';
      case 'new-agent': return 'Add to crew';
      case 'agent': {
        const agent = agents.find((a) => a.id === sel.agentId);
        return agent ? agentLabel(agent) : 'Main';
      }
    }
  };

  const pageSubtitle = (sel: Selection): string | null => {
    switch (sel.kind) {
      case 'general': return 'What this workspace is called, where it lives and who can send it work.';
      case 'schedule': return 'Run the main agent on its own, on a timer or a cron schedule.';
      case 'team': return 'What every agent in this workspace shares.';
      case 'new-main': return 'This workspace has no main agent yet. It answers your messages and runs on the schedule.';
      case 'new-agent': return 'Crew members come from the shared agent library. The main agent delegates work to them.';
      case 'agent': {
        const agent = agents.find((a) => a.id === sel.agentId);
        if (agent && !agent.isDefault) return 'Crew member. What it can do comes from its shared definition; what it knows about this workspace is set here.';
        return 'Answers your messages and runs on the schedule. Changes apply from its next turn.';
      }
    }
  };

  const renderPage = (sel: Selection) => {
    const pageProps = { ref: pageRef, workspaceId, saving, onDirtyChange: setDirty };
    switch (sel.kind) {
      case 'general':
        return <GeneralPage {...pageProps} details={details} workspaceList={workspaceList} />;
      case 'schedule':
        return <SchedulePage {...pageProps} details={details} onDetailsRefresh={onChanged} />;
      case 'team':
        return <TeamPolicySection {...pageProps} />;
      case 'new-agent':
        return <AssignmentSection workspaceId={workspaceId} onChanged={onChanged} />;
      case 'new-main':
      case 'agent': {
        // Only the Main is edited here. A crew member's behaviour belongs to
        // its shared definition, so its page is the local-overlay editor. An
        // id missing from the roster is a Main just created whose refetch has
        // not landed: crew members are only opened from their own item.
        const isCrew = sel.kind === 'agent' && agents.find((a) => a.id === sel.agentId)?.isDefault === false;
        if (isCrew) {
          return (
            <AssignmentSection
              {...pageProps}
              agentId={sel.agentId ?? undefined}
              onChanged={onChanged}
              onUnassigned={handleAgentRemoved}
            />
          );
        }
        return (
          <AgentBehaviorForm
            {...pageProps}
            agentId={sel.kind === 'agent' ? (sel.agentId ?? null) : null}
            deps={deps}
            onDeleted={handleAgentRemoved}
          />
        );
      }
    }
  };

  const currentKey = pageKey(page);
  const crewCount = agents.filter((a) => !a.isDefault).length;
  const workspaceTitle = details?.title || 'Workspace';
  const subtitle = pageSubtitle(page);

  const navItem = (sel: Selection, label: string, summary: string, icon?: React.ReactNode) => {
    const key = pageKey(sel);
    return (
      <li key={key}>
        <button
          type="button"
          data-nav={key}
          className={shell.navItem}
          aria-current={key === currentKey ? 'page' : undefined}
          onClick={() => navigate(sel)}
        >
          {icon && <span className={shell.navIcon}>{icon}</span>}
          <span className={shell.navText}>
            <span className={shell.navLabel}>{label}</span>
            {summary && <span className={shell.navSummary}>{summary}</span>}
          </span>
        </button>
      </li>
    );
  };

  return ReactDOM.createPortal(
    <div className={shell.overlay} onClick={handleOverlay}>
      <div
        className={shell.window}
        role="dialog"
        aria-modal="true"
        aria-label={`${workspaceTitle} settings`}
        onClick={(e) => e.stopPropagation()}
      >
        <nav className={shell.sidebar} aria-label="Settings pages" ref={navRef} onKeyDown={moveNavFocus}>
          <div className={shell.sidebarTitle}>
            <span className={shell.sidebarHeading} title={workspaceTitle}>{workspaceTitle}</span>
            <span className={shell.sidebarCaption}>Workspace settings</span>
          </div>

          <div className={shell.navGroup} id="nav-workspace">Workspace</div>
          <ul className={shell.navList} aria-labelledby="nav-workspace">
            {navItem(GENERAL, 'General', '')}
            {navItem({ kind: 'schedule' }, 'Schedule', scheduleSummary(details))}
            {navItem({ kind: 'team' }, 'Team', crewCount ? `${crewCount} crew` : 'No crew yet')}
          </ul>

          <div className={shell.navGroup} id="nav-agents">Agents</div>
          <ul className={shell.navList} aria-labelledby="nav-agents">
            {!details?.defaultWorkspaceAgentId
              && navItem({ kind: 'new-main' }, 'Main', 'Not set up yet', <span className={styles.navPlaceholder} aria-hidden="true" />)}
            {sortedAgents.map((agent) => navItem(
              { kind: 'agent', agentId: agent.id },
              agentLabel(agent),
              // A blank line until the connections load, so the row does not grow then.
              modelName(agent) || '\u00a0',
              <AgentAvatar identity={identityFor(agent)} size={22} activity={agent.enabled ? 'none' : 'disabled'} />,
            ))}
            {navItem({ kind: 'new-agent' }, 'Add to crew', '', <span className={styles.navAdd} aria-hidden="true">+</span>)}
          </ul>
        </nav>

        <div className={shell.main}>
          <header className={shell.header}>
            <div className={shell.headerText}>
              <h2 className={shell.title} ref={headingRef} tabIndex={-1}>{pageTitle(page)}</h2>
              {subtitle && <p className={shell.subtitle} title={subtitle}>{subtitle}</p>}
            </div>
            {(dirty || pendingLeave || saveError) && (
              <SaveBar
                saving={saving}
                error={saveError}
                leaving={!!pendingLeave}
                onAnswer={answerLeave}
                onDiscard={discardPage}
                onSave={savePage}
              />
            )}
            <button type="button" className={shell.closeButton} onClick={handleClose} aria-label="Close settings">
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <line x1="18" y1="6" x2="6" y2="18" />
                <line x1="6" y1="6" x2="18" y2="18" />
              </svg>
            </button>
          </header>

          <div className={shell.body} key={`${currentKey}:${pageVersion}`}>
            {renderPage(page)}
          </div>
        </div>
      </div>
    </div>,
    document.body
  );
};

// ↑/↓ between sidebar items; Tab still works as usual.
const moveNavFocus = (e: React.KeyboardEvent<HTMLElement>) => {
  if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
  const items = Array.from(e.currentTarget.querySelectorAll<HTMLElement>('[data-nav]'));
  const at = items.indexOf(document.activeElement as HTMLElement);
  if (at < 0) return;
  e.preventDefault();
  const step = e.key === 'ArrowDown' ? 1 : items.length - 1;
  items[(at + step) % items.length]?.focus();
};

// Shown only while there is something to say: unsaved changes, a failed
// save, or the question asked when leaving a page with unsaved changes.
const SaveBar = ({ saving, error, leaving, onAnswer, onDiscard, onSave }: {
  saving: boolean;
  error: string | null;
  leaving: boolean;
  onAnswer: (answer: 'stay' | 'discard' | 'save') => void;
  onDiscard: () => void;
  onSave: () => void;
}) => (
  <div className={`${styles.saveBar} ${leaving ? styles.saveBarAsking : ''}`} role="region" aria-label="Unsaved changes">
    {error ? (
      <span className={styles.saveBarError} role="alert" title={error}>{error}</span>
    ) : (
      <span className={styles.saveBarText} role={leaving ? 'alert' : undefined}>
        <span className={styles.saveBarDot} aria-hidden="true" />
        <span className={styles.saveBarLabel}>{leaving ? 'Save your changes before leaving?' : 'Unsaved changes'}</span>
      </span>
    )}
    {/* Keyed so the question's buttons are new elements: reusing the
        Discard button's node for Stay would skip its autoFocus. */}
    {leaving ? (
      <React.Fragment key="ask">
        {/* Focused so Enter is the harmless answer. */}
        <button type="button" className={form.secondaryButton} onClick={() => onAnswer('stay')} autoFocus>
          Stay
        </button>
        <button type="button" className={form.secondaryButton} onClick={() => onAnswer('discard')}>
          Discard
        </button>
        <button type="button" className={form.primaryButton} onClick={() => onAnswer('save')} disabled={saving}>
          {saving ? 'Saving…' : 'Save'}
        </button>
      </React.Fragment>
    ) : (
      <React.Fragment key="edit">
        <button type="button" className={form.secondaryButton} onClick={onDiscard} disabled={saving}>
          Discard
        </button>
        <button type="button" className={form.primaryButton} onClick={onSave} disabled={saving}>
          {saving ? 'Saving…' : 'Save'}
        </button>
      </React.Fragment>
    )}
  </div>
);

export default WorkspaceSettingsModal;
